//! Validated provider meters. Tokens, response bodies and credential errors never
//! become quota state; callers persist only the returned readings.
use anyhow::{Result, ensure};
pub use bubblepaw_ai::adapter::quota_events::parse_claude_rate_limit;
use bubblepaw_ai::adapter::quota_events::{reading, safe_label, timestamp};
pub use bubblepaw_ai::adapter::quota_headers::{parse_anthropic_headers, parse_codex_headers};
use bubblepaw_core::{QuotaReading, QuotaSource};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration as StdDuration,
};
use tokio::sync::Mutex;

pub fn parse_claude_usage(
    provider: &str,
    account: &str,
    payload: &Value,
    now: DateTime<Utc>,
) -> Vec<QuotaReading> {
    let Some(object) = payload.as_object() else {
        return Vec::new();
    };
    let mut readings: Vec<_> = object
        .iter()
        .filter_map(|(window, meter)| {
            if !safe_label(window) || !meter.is_object() {
                return None;
            }
            let used = meter["utilization"].as_f64()?;
            let reset = meter["resets_at"].as_str().and_then(timestamp);
            reading(
                provider,
                account,
                window,
                used,
                reset,
                now,
                QuotaSource::UsageApi,
            )
        })
        .collect();
    if let Some(limits) = payload["limits"].as_array() {
        for limit in limits {
            let Some(kind) = limit["kind"].as_str().filter(|kind| safe_label(kind)) else {
                continue;
            };
            let Some(used) = limit["percent"].as_f64() else {
                continue;
            };
            // The endpoint has emitted both a string scope and a model object.
            // Project only the identifying model field, never arbitrary JSON.
            let scope = limit["scope"]
                .as_str()
                .or_else(|| limit["scope"]["model"]["id"].as_str())
                .or_else(|| limit["scope"]["model"]["display_name"].as_str())
                .filter(|scope| {
                    !scope.is_empty()
                        && scope.len() <= 100
                        && scope
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:- +".contains(&byte))
                });
            let window = scope.map_or_else(|| kind.to_owned(), |scope| format!("{kind}:{scope}"));
            let reset = limit["resets_at"].as_str().and_then(timestamp);
            readings.extend(reading(
                provider,
                account,
                &window,
                used,
                reset,
                now,
                QuotaSource::UsageApi,
            ));
        }
    }
    readings
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsagePollStatus {
    Fresh,
    Floor,
    Backoff,
    CredentialsUnavailable,
    LoginExpired,
    Unauthorized,
    Ok,
}

#[derive(Debug, Clone)]
pub struct UsagePollOutcome {
    pub status: UsagePollStatus,
    pub readings: Vec<QuotaReading>,
    pub http_status: Option<u16>,
    /// What the user should do, set once when a source pauses. Never holds
    /// credentials or response text.
    pub message: Option<String>,
}

impl UsagePollOutcome {
    fn status(status: UsagePollStatus) -> Self {
        Self {
            status,
            readings: Vec::new(),
            http_status: None,
            message: None,
        }
    }
}

#[derive(Default)]
struct PollState {
    credentials_fingerprint: Option<[u8; 32]>,
    unauthorized: bool,
    last_attempt: Option<DateTime<Utc>>,
    next_attempt: Option<DateTime<Utc>>,
    last_success: Option<DateTime<Utc>>,
    failures: u32,
}

/// One shared instance per configured account. On-demand only; credential reads
/// happen even while paused, but tokens are not retained between calls.
pub struct ClaudeUsagePoller {
    provider: String,
    account: String,
    credentials_path: PathBuf,
    client: reqwest::Client,
    endpoint: String,
    state: Mutex<PollState>,
}

impl ClaudeUsagePoller {
    pub fn new(
        provider: impl Into<String>,
        account: impl Into<String>,
        credentials_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let provider = provider.into();
        let account = account.into();
        ensure!(
            !provider.trim().is_empty() && !account.trim().is_empty(),
            "quota poller needs provider and account"
        );
        Ok(Self {
            provider,
            account,
            credentials_path: credentials_path.as_ref().to_owned(),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(StdDuration::from_secs(10))
                .build()?,
            endpoint: "https://api.anthropic.com/api/oauth/usage".into(),
            state: Mutex::default(),
        })
    }

    /// `force` bypasses freshness only; a 429-triggered poll still respects the
    /// minimum cadence, backoff and authentication suspension.
    pub async fn poll_if_stale(
        &self,
        now: DateTime<Utc>,
        latest_observed_at: Option<&str>,
        force: bool,
    ) -> UsagePollOutcome {
        let mut state = self.state.lock().await;
        // Read a bounded file every time. No credentials, exception strings or
        // response errors are ever included in the outcome.
        let credentials = read_credentials(&self.credentials_path).await;
        let Some((token, expires_at, fingerprint)) = credentials else {
            return UsagePollOutcome::status(UsagePollStatus::CredentialsUnavailable);
        };
        if state.credentials_fingerprint != Some(fingerprint) {
            state.credentials_fingerprint = Some(fingerprint);
            state.unauthorized = false;
            state.failures = 0;
            state.next_attempt = None;
        }
        if expires_at <= now + Duration::seconds(60) {
            return UsagePollOutcome::status(UsagePollStatus::LoginExpired);
        }
        if state.unauthorized {
            return UsagePollOutcome::status(UsagePollStatus::Unauthorized);
        }
        if state
            .last_attempt
            .is_some_and(|last| now < last + Duration::seconds(60))
        {
            return UsagePollOutcome::status(UsagePollStatus::Floor);
        }
        if state.next_attempt.is_some_and(|next| now < next) {
            return UsagePollOutcome::status(UsagePollStatus::Backoff);
        }
        let newest = latest_observed_at
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc))
            .into_iter()
            .chain(state.last_success)
            .max();
        if !force && newest.is_some_and(|at| now < at + Duration::minutes(5)) {
            return UsagePollOutcome::status(UsagePollStatus::Fresh);
        }
        state.last_attempt = Some(now);
        let result = self
            .client
            .get(&self.endpoint)
            .bearer_auth(&token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", "BubblePaw/quota-1")
            .send()
            .await;
        let mut outcome = UsagePollOutcome::status(UsagePollStatus::Backoff);
        if let Ok(mut response) = result {
            outcome.http_status = Some(response.status().as_u16());
            if matches!(response.status().as_u16(), 401 | 403) {
                state.unauthorized = true;
                state.next_attempt = None;
                outcome.status = UsagePollStatus::Unauthorized;
                return outcome;
            }
            if response.status().is_success() {
                let mut body = Vec::new();
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) if body.len() + chunk.len() <= 1_000_000 => {
                            body.extend_from_slice(&chunk)
                        }
                        Ok(None) => break,
                        _ => {
                            body.clear();
                            break;
                        }
                    }
                }
                if let Ok(payload) = serde_json::from_slice::<Value>(&body) {
                    // Response content is untrusted; only typed meter fields survive.
                    outcome.readings =
                        parse_claude_usage(&self.provider, &self.account, &payload, now);
                    outcome
                        .readings
                        .retain(|reading| !reading.window.contains(&token));
                    if !outcome.readings.is_empty() {
                        state.last_success = Some(now);
                        state.failures = 0;
                        state.next_attempt = None;
                        outcome.status = UsagePollStatus::Ok;
                        return outcome;
                    }
                }
            }
        }
        state.failures = state.failures.saturating_add(1).min(32);
        let delay = 300_i64
            .saturating_mul(1_i64 << (state.failures - 1).min(10))
            .min(1800);
        state.next_attempt = now.checked_add_signed(Duration::seconds(delay));
        outcome
    }
}

async fn read_credentials(path: &Path) -> Option<(String, DateTime<Utc>, [u8; 32])> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(1_000_001).read_to_end(&mut bytes).await.ok()?;
    if bytes.len() > 1_000_000 {
        return None;
    }
    let fingerprint = Sha256::digest(&bytes).into();
    let credentials: Value = serde_json::from_slice(&bytes).ok()?;
    let oauth = &credentials["claudeAiOauth"];
    let token = oauth["accessToken"].as_str()?.to_owned();
    if token.is_empty() || token.contains(['\r', '\n']) {
        return None;
    }
    let expires_at = DateTime::from_timestamp_millis(oauth["expiresAt"].as_i64()?)?;
    Some((token, expires_at, fingerprint))
}

#[cfg(test)]
mod tests;
