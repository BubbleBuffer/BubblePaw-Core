use super::{SHORT_WAIT, parsed_time};
use bubblepaw_core::{ProviderError, ProviderErrorKind, QuotaReading, QuotaSource};
use chrono::{DateTime, Utc};
use std::time::Duration;

#[derive(Debug, PartialEq)]
pub enum LimitAction {
    Short(Duration),
    Park {
        resume_at: DateTime<Utc>,
        window: String,
    },
    Fail(String),
}

/// Classify only rejected, unpublished requests. Old windows whose reset has
/// passed remain useful history, but cannot justify another long wait.
pub fn classify_limit(
    account: &str,
    model: &str,
    error: &anyhow::Error,
    readings: &[QuotaReading],
    now: DateTime<Utc>,
    max_wait: Duration,
) -> LimitAction {
    let Some(typed) = ProviderError::of(error) else {
        return LimitAction::Fail(error.to_string());
    };
    if !typed.retryable() || !matches!(typed.kind, ProviderErrorKind::RateLimit { .. }) {
        return LimitAction::Fail(typed.message.clone());
    }
    // Only this rejection can name the window that rejected the request. A
    // previously observed exhausted week must not override its five-hour reset.
    let applies = |reading: &&QuotaReading| {
        reading.account == account && window_applies(&reading.window, model)
    };
    let current_count = crate::provider::current_rejection_quota_count(error)
        .unwrap_or(typed.quota.len())
        .min(typed.quota.len());
    let current = &typed.quota[..current_count];
    let rejected: Vec<_> = current
        .iter()
        .filter(|reading| {
            reading.account == account
                && reading.window.split(':').next() != Some("credits")
                && reading.source == QuotaSource::Rejection
                // `subscription` is the SDK bridge's placeholder when the
                // event named no window. A supplied reset is still evidence.
                && (reading.window != "subscription" || reading.resets_at.is_some())
        })
        .collect();
    let headers: Vec<_> = current
        .iter()
        .filter(applies)
        .filter(|reading| {
            reading.source == QuotaSource::ResponseHeaders && reading.used_percent >= 100.0
        })
        .collect();
    let named = if !rejected.is_empty() {
        rejected
    } else {
        headers
    };
    if !named.is_empty() {
        return classify_windows(account, &named, now, max_wait)
            .unwrap_or(LimitAction::Short(Duration::ZERO));
    }
    let reset = match &typed.kind {
        ProviderErrorKind::RateLimit { resets_at } => resets_at.as_deref().and_then(parsed_time),
        _ => None,
    };
    let hint = crate::provider::provider_retry_after(error);
    let reset = reset.or_else(|| {
        hint.and_then(|hint| chrono::Duration::from_std(hint).ok())
            .and_then(|delay| now.checked_add_signed(delay))
    });
    // A current Retry-After/reset also outranks historical quota observations.
    if let Some(at) = reset {
        let delay = at.signed_duration_since(now).to_std().unwrap_or_default();
        return if delay > SHORT_WAIT {
            quota_wait(account, "rate_limit", at, now, max_wait)
        } else {
            LimitAction::Short(delay)
        };
    }
    let fallback: Vec<_> = readings
        .iter()
        .filter(applies)
        .filter(|reading| reading.used_percent >= 100.0)
        .collect();
    // Without a named limit, try the first applicable reset. Another real 429
    // can then identify a longer limit, without guessing that it applies now.
    classify_windows(account, &fallback, now, max_wait)
        .unwrap_or(LimitAction::Short(hint.unwrap_or_default().min(SHORT_WAIT)))
}

fn classify_windows(
    account: &str,
    candidates: &[&QuotaReading],
    now: DateTime<Utc>,
    max_wait: Duration,
) -> Option<LimitAction> {
    if let Some((resume_at, reading)) = candidates
        .iter()
        .filter_map(|reading| {
            reading
                .resets_at
                .as_deref()
                .and_then(parsed_time)
                .filter(|at| *at > now)
                .map(|at| (at, *reading))
        })
        .min_by_key(|(at, _)| *at)
    {
        return Some(quota_wait(
            account,
            &reading.window,
            resume_at,
            now,
            max_wait,
        ));
    }
    if let Some(reading) = candidates
        .iter()
        .find(|reading| reading.resets_at.as_deref().and_then(parsed_time).is_none())
    {
        return Some(LimitAction::Fail(format!(
            "quota exhausted for account {account}, window {}; reset time unknown",
            reading.window
        )));
    }
    None
}

fn quota_wait(
    account: &str,
    window: &str,
    resume_at: DateTime<Utc>,
    now: DateTime<Utc>,
    max_wait: Duration,
) -> LimitAction {
    if resume_at
        .signed_duration_since(now)
        .to_std()
        .is_ok_and(|delay| delay > max_wait)
    {
        return LimitAction::Fail(format!(
            "quota exhausted until {} for account {account}, window {window}; maximum wait exceeded",
            resume_at.to_rfc3339()
        ));
    }
    LimitAction::Park {
        resume_at,
        window: window.into(),
    }
}

fn window_applies(window: &str, model: &str) -> bool {
    let (kind, scope) = window
        .split_once(':')
        .map_or((window, None), |(kind, scope)| (kind, Some(scope)));
    if let Some(family) = kind.strip_prefix("seven_day_") {
        return scope.is_none()
            && matches!(family, "sonnet" | "opus" | "haiku" | "fable")
            && model_family(model).as_deref() == Some(family);
    }
    let known = matches!(
        kind,
        "five_hour"
            | "week"
            | "month"
            | "seven_day"
            | "weekly_all"
            | "session"
            | "primary"
            | "secondary"
            | "requests"
            | "tokens"
            | "input_tokens"
            | "output_tokens"
    );
    if !known && kind != "weekly_scoped" {
        return false;
    }
    match scope {
        Some(scope) => model_family(scope)
            .zip(model_family(model))
            .is_some_and(|(scope, model)| scope == model),
        None => known,
    }
}

fn model_family(model: &str) -> Option<String> {
    let model = model.to_ascii_lowercase();
    let mut families = model
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| matches!(*part, "sonnet" | "opus" | "haiku" | "fable"));
    let family = families.next()?;
    families.next().is_none().then(|| family.to_owned())
}
