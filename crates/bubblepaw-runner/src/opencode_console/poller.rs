use super::{
    client::{ConsoleClient, Fetch, RefreshError},
    credentials::{ConsoleCredential, read_credential, write_credential},
    meter::parse_go_status,
};
use crate::quota_sources::{UsagePollOutcome, UsagePollStatus};
use anyhow::{Result, ensure};
use chrono::{DateTime, Duration, Utc};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

#[derive(Default)]
struct PollState {
    fingerprint: Option<[u8; 32]>,
    signed_out: bool,
    unauthorized: bool,
    last_attempt: Option<DateTime<Utc>>,
    next_attempt: Option<DateTime<Utc>>,
    last_success: Option<DateTime<Utc>>,
    failures: u32,
}

/// One shared instance per OpenCode account. Same policy as the Claude usage
/// API: on demand, stale after five minutes, at most one attempt per 60 s,
/// backoff on failure, no background polling. No stored login means no source.
pub struct OpenCodeUsagePoller {
    provider: String,
    account: String,
    path: PathBuf,
    client: ConsoleClient,
    state: Mutex<PollState>,
}

impl OpenCodeUsagePoller {
    pub fn new(
        provider: impl Into<String>,
        account: impl Into<String>,
        credential_path: impl AsRef<Path>,
        client: ConsoleClient,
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
            path: credential_path.as_ref().to_owned(),
            client,
            state: Mutex::default(),
        })
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    fn login_message(&self) -> String {
        format!(
            "OpenCode quota for account {0} is paused: the console login expired or was revoked; run `bubblepaw login opencode --account {0}`",
            self.account
        )
    }

    fn paused(&self, status: UsagePollStatus, message: bool) -> UsagePollOutcome {
        UsagePollOutcome {
            status,
            readings: Vec::new(),
            http_status: None,
            message: message.then(|| self.login_message()),
        }
    }

    fn failed(&self, state: &mut PollState, now: DateTime<Utc>) -> UsagePollOutcome {
        state.failures = state.failures.saturating_add(1).min(32);
        let delay = 300_i64
            .saturating_mul(1_i64 << (state.failures - 1).min(10))
            .min(1800);
        state.next_attempt = now.checked_add_signed(Duration::seconds(delay));
        self.paused(UsagePollStatus::Backoff, false)
    }

    /// Refreshes under a per-account lock file so two BubblePaw processes never
    /// spend the same refresh token. A login rotated meanwhile is adopted.
    async fn refresh(
        &self,
        state: &mut PollState,
        credential: &ConsoleCredential,
        now: DateTime<Utc>,
    ) -> Result<ConsoleCredential, RefreshError> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.path.with_extension("lock"))
            .map_err(|_| RefreshError::Failed)?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| RefreshError::Failed)?;
        if let Some((current, fingerprint)) = read_credential(&self.path)
            && current.refresh_token != credential.refresh_token
            && current.expires_at > now + Duration::seconds(60)
        {
            state.fingerprint = Some(fingerprint);
            return Ok(current);
        }
        let rotated = self.client.refresh(credential, now).await?;
        match write_credential(&self.path, &rotated) {
            Ok(fingerprint) => state.fingerprint = Some(fingerprint),
            Err(error) => {
                tracing::warn!(account = %self.account, %error, "rotated OpenCode login could not be stored")
            }
        }
        drop(lock);
        Ok(rotated)
    }

    /// `force` bypasses freshness only; a 429-triggered poll still respects the
    /// minimum cadence, backoff and the signed-out pause.
    pub async fn poll_if_stale(
        &self,
        now: DateTime<Utc>,
        latest_observed_at: Option<&str>,
        force: bool,
    ) -> UsagePollOutcome {
        let mut state = self.state.lock().await;
        let Some((mut credential, fingerprint)) = read_credential(&self.path) else {
            return self.paused(UsagePollStatus::CredentialsUnavailable, false);
        };
        if state.fingerprint != Some(fingerprint) {
            *state = PollState {
                fingerprint: Some(fingerprint),
                last_attempt: state.last_attempt,
                last_success: state.last_success,
                ..PollState::default()
            };
        }
        if state.signed_out {
            return self.paused(UsagePollStatus::LoginExpired, false);
        }
        if state.unauthorized {
            return self.paused(UsagePollStatus::Unauthorized, false);
        }
        if state
            .last_attempt
            .is_some_and(|last| now < last + Duration::seconds(60))
        {
            return self.paused(UsagePollStatus::Floor, false);
        }
        if state.next_attempt.is_some_and(|next| now < next) {
            return self.paused(UsagePollStatus::Backoff, false);
        }
        let newest = latest_observed_at
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc))
            .into_iter()
            .chain(state.last_success)
            .max();
        if !force && newest.is_some_and(|at| now < at + Duration::minutes(5)) {
            return self.paused(UsagePollStatus::Fresh, false);
        }
        state.last_attempt = Some(now);
        let mut refreshed = false;
        if credential.expires_at <= now + Duration::seconds(60) {
            match self.refresh(&mut state, &credential, now).await {
                Ok(rotated) => {
                    credential = rotated;
                    refreshed = true;
                }
                Err(RefreshError::SignedOut) => {
                    state.signed_out = true;
                    return self.paused(UsagePollStatus::LoginExpired, true);
                }
                Err(RefreshError::Failed) => return self.failed(&mut state, now),
            }
        }
        let mut go = self.client.get("api/go/status", &credential).await;
        if matches!(go, Fetch::Unauthorized) && !refreshed {
            match self.refresh(&mut state, &credential, now).await {
                Ok(rotated) => {
                    credential = rotated;
                    go = self.client.get("api/go/status", &credential).await;
                }
                Err(RefreshError::SignedOut) => {
                    state.signed_out = true;
                    return self.paused(UsagePollStatus::LoginExpired, true);
                }
                Err(RefreshError::Failed) => return self.failed(&mut state, now),
            }
        }
        let go = match go {
            Fetch::Ok(go) => go,
            Fetch::Unauthorized => {
                // A fresh token was refused too: pause until the login changes.
                state.unauthorized = true;
                let mut outcome = self.paused(UsagePollStatus::Unauthorized, true);
                outcome.http_status = Some(401);
                return outcome;
            }
            Fetch::Failed => return self.failed(&mut state, now),
        };
        // Billing is best effort: the meters stand on their own.
        let billing = match self.client.get("api/billing/status", &credential).await {
            Fetch::Ok(billing) => Some(billing),
            _ => None,
        };
        let mut readings =
            parse_go_status(&self.provider, &self.account, &go, billing.as_ref(), now);
        readings.retain(|reading| {
            !reading.window.contains(&credential.access_token)
                && reading
                    .balance
                    .as_deref()
                    .is_none_or(|balance| !balance.contains(&credential.access_token))
        });
        if readings.is_empty() {
            return self.failed(&mut state, now);
        }
        state.last_success = Some(now);
        state.failures = 0;
        state.next_attempt = None;
        UsagePollOutcome {
            status: UsagePollStatus::Ok,
            readings,
            http_status: Some(200),
            message: None,
        }
    }
}
