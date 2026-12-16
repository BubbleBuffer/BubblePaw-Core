use super::{
    QuotaStop, SHORT_WAIT,
    attribution::normalize_error,
    classify::{LimitAction, classify_limit},
    parsed_time,
};
use crate::{
    config::Settings,
    opencode_console::{ConsoleClient, OpenCodeUsagePoller, credential_path},
    quota_sources::{ClaudeUsagePoller, UsagePollOutcome},
};
use anyhow::{Result, anyhow};
use bubblepaw_core::{
    CancellationToken, ModelResponse, ProviderError, ProviderErrorKind, QuotaReading, QuotaSource,
    RequestUsage, Store,
};
use chrono::{DateTime, Utc};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

const SHORT_ATTEMPTS: usize = 4;

/// On-demand usage sources, one per account.
enum UsagePoller {
    Claude(ClaudeUsagePoller),
    OpenCode(OpenCodeUsagePoller),
}

impl UsagePoller {
    async fn poll_if_stale(
        &self,
        now: DateTime<Utc>,
        latest_observed_at: Option<&str>,
        force: bool,
    ) -> UsagePollOutcome {
        match self {
            Self::Claude(poller) => poller.poll_if_stale(now, latest_observed_at, force).await,
            Self::OpenCode(poller) => poller.poll_if_stale(now, latest_observed_at, force).await,
        }
    }
}

/// The freshest balance observed for one account. Change rows carry it; it
/// never causes a write by itself.
#[derive(Clone, Debug)]
struct AccountBalance {
    balance: String,
    observed_at: String,
}

pub struct QuotaHost {
    store: Store,
    max_wait: Duration,
    latest: Mutex<BTreeMap<(String, String), QuotaReading>>,
    balances: Mutex<BTreeMap<String, AccountBalance>>,
    pollers: BTreeMap<String, Arc<UsagePoller>>,
}

impl QuotaHost {
    pub fn from_settings(store: Store, settings: &Settings) -> Result<Self> {
        Self::from_settings_with_env(store, settings, &|name| std::env::var(name).ok())
    }

    pub fn from_settings_with_env(
        store: Store,
        settings: &Settings,
        environment: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let mut host = Self::new(store, Duration::from_secs(settings.quota.max_wait_seconds))?;
        for extension in &settings.extensions {
            let claude = extension.env.contains_key("CLAUDE_CONFIG_DIR")
                || extension.id.starts_with("claude-code")
                || extension
                    .cwd
                    .as_ref()
                    .is_some_and(|path| path.to_string_lossy().contains("claude-code"))
                || extension.args.iter().any(|arg| arg.contains("claude-code"));
            if !claude
                || extension.env.contains_key("ANTHROPIC_API_KEY")
                || extension.env.contains_key("ANTHROPIC_AUTH_TOKEN")
                || extension.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN")
                || environment("CLAUDE_CODE_OAUTH_TOKEN").is_some()
            {
                continue;
            }
            let account = extension.account.as_ref().unwrap_or(&extension.id).clone();
            if host.pollers.contains_key(&account) {
                continue;
            }
            let directory = extension
                .env
                .get("CLAUDE_CONFIG_DIR")
                .map(std::path::PathBuf::from)
                .or_else(|| environment("CLAUDE_CONFIG_DIR").map(std::path::PathBuf::from))
                .or_else(|| {
                    environment("HOME")
                        .or_else(|| environment("USERPROFILE"))
                        .map(|home| std::path::PathBuf::from(home).join(".claude"))
                });
            if let Some(mut directory) = directory {
                if directory.is_relative() {
                    directory = extension
                        .cwd
                        .clone()
                        .unwrap_or(std::env::current_dir()?)
                        .join(directory);
                }
                host.pollers.insert(
                    account.clone(),
                    Arc::new(UsagePoller::Claude(ClaudeUsagePoller::new(
                        extension.id.clone(),
                        account,
                        directory.join(".credentials.json"),
                    )?)),
                );
            }
        }
        // OpenCode routes read a BubblePaw-owned console login from the data
        // directory. The route is implicit when no `[providers.opencode]` exists.
        if let Some(data_dir) = host.store.data_dir().map(std::path::Path::to_path_buf) {
            let implicit = (!settings.providers.contains_key("opencode"))
                .then(|| ("opencode".to_owned(), "opencode".to_owned()));
            let routes = settings
                .providers
                .iter()
                .filter(|(name, _)| crate::config::is_opencode_route(name))
                .map(|(name, provider)| {
                    (
                        name.clone(),
                        provider.account.as_ref().unwrap_or(name).clone(),
                    )
                })
                .chain(implicit);
            for (name, account) in routes {
                if host.pollers.contains_key(&account) {
                    continue;
                }
                let Ok(path) = credential_path(&data_dir, &account) else {
                    continue;
                };
                let poller = OpenCodeUsagePoller::new(name, account, path, ConsoleClient::new()?)?;
                host = host.with_opencode_poller(poller);
            }
        }
        Ok(host)
    }

    pub fn new(store: Store, max_wait: Duration) -> Result<Self> {
        let latest = store
            .latest_quota()?
            .into_iter()
            .map(|row| ((row.account.clone(), row.window.clone()), row))
            .collect();
        // Resume from the newest stored balance so a reopened host keeps it.
        let balances = store
            .latest_quota_balances()?
            .into_iter()
            .filter_map(|row| {
                let balance = row.balance?;
                Some((
                    row.account,
                    AccountBalance {
                        balance,
                        observed_at: row.observed_at,
                    },
                ))
            })
            .collect();
        Ok(Self {
            store,
            max_wait,
            latest: Mutex::new(latest),
            balances: Mutex::new(balances),
            pollers: BTreeMap::new(),
        })
    }

    /// Adds an OpenCode Console source unless the account already has one.
    pub fn with_opencode_poller(mut self, poller: OpenCodeUsagePoller) -> Self {
        let account = poller.account().to_owned();
        self.pollers
            .entry(account)
            .or_insert_with(|| Arc::new(UsagePoller::OpenCode(poller)));
        self
    }

    /// Latest reading per window, each with the balance it actually carried.
    /// Use `latest_balance` for the account's freshest balance and its time.
    pub fn latest(&self, account: &str) -> Vec<QuotaReading> {
        self.latest
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.account == account)
            .cloned()
            .collect()
    }

    /// The freshest known account balance and its observation time, in memory
    /// or restored from the last stored change row.
    pub fn latest_balance(&self, account: &str) -> Option<(String, String)> {
        self.balances
            .lock()
            .unwrap()
            .get(account)
            .map(|known| (known.balance.clone(), known.observed_at.clone()))
    }

    pub fn observe(&self, provider: &str, account: &str, readings: &[QuotaReading]) -> Result<()> {
        let mut latest = self.latest.lock().unwrap();
        let mut balances = self.balances.lock().unwrap();
        // Transports append earlier attempts after the current request's quota.
        // Apply each batch in observation order before rejecting late arrivals.
        let mut ordered: Vec<QuotaReading> = readings
            .iter()
            .map(|reading| {
                let mut reading = reading.clone();
                reading.provider = provider.to_owned();
                reading.account = account.to_owned();
                reading
            })
            .collect();
        for reading in &ordered {
            reading.validate()?;
        }
        ordered.sort_by_key(|reading| parsed_time(&reading.observed_at));
        // Transport batches can mix attempts with different times. Each observed
        // time is one group, applied oldest first, so a later group's balance
        // never reaches an earlier row. Balances are never written on their own:
        // an unchanged meter adds no transaction.
        for group in
            ordered.chunk_by(|a, b| parsed_time(&a.observed_at) == parsed_time(&b.observed_at))
        {
            // Adopt the group's newest balance before its meters, so a secondary
            // listed before credits at the same time still carries it.
            for reading in group {
                let Some(balance) = &reading.balance else {
                    continue;
                };
                let fresher = balances.get(account).is_none_or(|known| {
                    parsed_time(&known.observed_at) <= parsed_time(&reading.observed_at)
                });
                if fresher {
                    balances.insert(
                        account.to_owned(),
                        AccountBalance {
                            balance: balance.clone(),
                            observed_at: reading.observed_at.clone(),
                        },
                    );
                }
            }
            for reading in group {
                let key = (account.to_owned(), reading.window.clone());
                // Late completions must not replace a more recent account reading.
                if latest.get(&key).is_some_and(|old| {
                    parsed_time(&old.observed_at) > parsed_time(&reading.observed_at)
                }) {
                    continue;
                }
                // Piggyback the latest known account balance on this change.
                let mut row = reading.clone();
                row.balance = balances.get(account).map(|known| known.balance.clone());
                self.store.record_quota(&row)?;
                latest.insert(key, reading.clone());
            }
        }
        Ok(())
    }

    async fn poll(&self, provider: &str, account: &str, force: bool) -> Result<()> {
        let Some(poller) = self.pollers.get(account) else {
            return Ok(());
        };
        let last = newest_poll_observation(&self.latest(account));
        let outcome = poller
            .poll_if_stale(Utc::now(), last.as_deref(), force)
            .await;
        if let Some(message) = &outcome.message {
            tracing::warn!(%account, "{message}");
            eprintln!("{message}");
        }
        self.observe(provider, account, &outcome.readings)
    }

    /// Every invocation is a physical rejected request or completed response.
    /// A parked future retains all caller state, including run budgets.
    pub async fn execute<F, Fut>(
        &self,
        provider: &str,
        account: &str,
        model: &str,
        cancellation: CancellationToken,
        mut call: F,
    ) -> Result<ModelResponse>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<ModelResponse>>,
    {
        if cancellation.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        tokio::select! { biased;
            _ = cancellation.cancelled() => return Err(anyhow!("cancelled")),
            result = self.poll(provider, account, false) => result?,
        }
        let mut short_attempt = 0;
        loop {
            if cancellation.is_cancelled() {
                return Err(anyhow!("cancelled"));
            }
            let mut record = RequestUsage::new(provider, model);
            let before = bubblepaw_core::request_usage_count();
            let result = call().await;
            if before == bubblepaw_core::request_usage_count() {
                record.failed = result.is_err();
                record.account = account.to_owned();
                record.usage = result
                    .as_ref()
                    .ok()
                    .and_then(|r| r.usage.clone())
                    .or_else(|| {
                        result
                            .as_ref()
                            .err()
                            .and_then(ProviderError::of)
                            .and_then(|e| e.usage.clone())
                    })
                    .unwrap_or_default();
                bubblepaw_core::record_request_usage(record);
            }
            match result {
                Ok(mut response) => {
                    self.observe(provider, account, &response.quota)?;
                    for reading in &mut response.quota {
                        reading.provider = provider.into();
                        reading.account = account.into();
                    }
                    return Ok(response);
                }
                Err(error) => {
                    let error = normalize_error(error, provider, account);
                    let Some(typed) = ProviderError::of(&error) else {
                        return Err(error);
                    };
                    self.observe(provider, account, &typed.quota)?;
                    if crate::provider::is_terminal_quota_error(typed) {
                        return Err(QuotaStop(typed.clone()).into());
                    }
                    if !matches!(typed.kind, ProviderErrorKind::RateLimit { .. }) {
                        return Err(error);
                    }
                    if typed.published {
                        return Err(error);
                    }
                    tokio::select! { biased;
                        _ = cancellation.cancelled() => return Err(anyhow!("cancelled")),
                        result = self.poll(provider, account, true) => result?,
                    }
                    match classify_limit(
                        account,
                        model,
                        &error,
                        &self.latest(account),
                        Utc::now(),
                        self.max_wait,
                    ) {
                        LimitAction::Fail(message) => {
                            let mut stop = typed.clone();
                            stop.kind = ProviderErrorKind::Fatal;
                            stop.message = message;
                            return Err(QuotaStop(stop).into());
                        }
                        LimitAction::Short(hint) => {
                            short_attempt += 1;
                            if short_attempt >= SHORT_ATTEMPTS {
                                return Err(error);
                            }
                            let delay = hint
                                .max(Duration::from_millis(500 * (1 << (short_attempt - 1))))
                                .min(SHORT_WAIT);
                            tokio::select! { biased; _ = cancellation.cancelled() => return Err(anyhow!("cancelled")), _ = tokio::time::sleep(delay) => {} }
                        }
                        LimitAction::Park { resume_at, window } => {
                            let reason = format!(
                                "quota exhausted until {} for account {account}, window {window}",
                                resume_at.to_rfc3339()
                            );
                            bubblepaw_core::set_quota_wait(
                                account,
                                &window,
                                &resume_at.to_rfc3339(),
                                &reason,
                            )?;
                            let delay = resume_at
                                .signed_duration_since(Utc::now())
                                .to_std()
                                .unwrap_or_default();
                            let cancelled = tokio::select! { biased; _ = cancellation.cancelled() => true, _ = tokio::time::sleep(delay) => false };
                            if cancelled {
                                return Err(anyhow!("cancelled"));
                            }
                            bubblepaw_core::clear_current_quota_wait()?;
                        }
                    }
                }
            }
        }
    }
}

/// When a usage poller last refreshed the account. Only usage-API readings
/// count: response-header readings land on every request and use other window
/// names, so they must not make the poller look fresh. A window the poller no
/// longer reports stays old forever, so the newest reading is the one that tells.
fn newest_poll_observation(readings: &[QuotaReading]) -> Option<String> {
    readings
        .iter()
        .filter(|r| r.source == QuotaSource::UsageApi)
        .max_by_key(|r| parsed_time(&r.observed_at))
        .map(|r| r.observed_at.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(window: &str, observed_at: &str, source: QuotaSource) -> QuotaReading {
        QuotaReading {
            provider: "p".into(),
            account: "a".into(),
            window: window.into(),
            used_percent: 1.0,
            resets_at: None,
            observed_at: observed_at.into(),
            source,
            balance: None,
        }
    }

    #[test]
    fn poll_freshness_is_the_newest_usage_api_reading() {
        let readings = [
            reading("old-dropped", "2026-01-01T00:00:00Z", QuotaSource::UsageApi),
            reading("five_hour", "2026-01-01T10:00:00Z", QuotaSource::UsageApi),
            reading(
                "requests",
                "2026-01-01T11:00:00Z",
                QuotaSource::ResponseHeaders,
            ),
        ];
        assert_eq!(
            newest_poll_observation(&readings).as_deref(),
            Some("2026-01-01T10:00:00Z")
        );
        assert_eq!(newest_poll_observation(&readings[2..]), None);
    }
}
