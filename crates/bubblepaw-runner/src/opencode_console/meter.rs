use bubblepaw_core::{QuotaReading, QuotaSource};
use chrono::{DateTime, Utc};
use serde_json::Value;

/// Decimal micro-cent strings (numbers are accepted too).
fn micro(value: &Value) -> Option<i128> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.as_i64().map(i128::from),
        _ => None,
    }
}

/// One micro-cent is 1e-8 dollars. Truncates to whole cents.
fn dollars(micro_cents: i128) -> String {
    let sign = if micro_cents < 0 { "-" } else { "" };
    let amount = micro_cents.unsigned_abs();
    format!(
        "{sign}{}.{:02}",
        amount / 100_000_000,
        (amount % 100_000_000) / 1_000_000
    )
}

fn reset_time(value: &Value) -> Option<String> {
    let at = match value {
        Value::String(text) => DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|at| at.with_timezone(&Utc)),
        Value::Number(number) => {
            let raw = number.as_i64()?;
            if raw > 100_000_000_000 {
                DateTime::from_timestamp_millis(raw)
            } else {
                DateTime::from_timestamp(raw, 0)
            }
        }
        _ => None,
    }?;
    Some(at.to_rfc3339())
}

fn reading(
    provider: &str,
    account: &str,
    window: &str,
    used: f64,
    resets_at: Option<String>,
    now: DateTime<Utc>,
) -> Option<QuotaReading> {
    if !used.is_finite() {
        return None;
    }
    let reading = QuotaReading {
        provider: provider.into(),
        account: account.into(),
        window: window.into(),
        used_percent: used.clamp(0.0, 100.0),
        resets_at,
        observed_at: now.to_rfc3339(),
        source: QuotaSource::UsageApi,
        balance: None,
    };
    reading.validate().ok().map(|()| reading)
}

/// `api/go/status` meters as `five_hour`, `week` and `month`, plus the
/// `credits` window from `api/billing/status` when that answered. Only typed
/// numeric fields survive; a meter without a positive limit is unknown.
pub fn parse_go_status(
    provider: &str,
    account: &str,
    go: &Value,
    billing: Option<&Value>,
    now: DateTime<Utc>,
) -> Vec<QuotaReading> {
    let meters = &go["access"]["meters"];
    let mut readings: Vec<_> = [
        ("fiveHour", "five_hour"),
        ("week", "week"),
        ("month", "month"),
    ]
    .into_iter()
    .filter_map(|(field, window)| {
        let meter = &meters[field];
        let limit = micro(&meter["limitMicroCents"]).filter(|limit| *limit > 0)?;
        let used = micro(&meter["usedMicroCents"]).filter(|used| *used >= 0)?;
        reading(
            provider,
            account,
            window,
            100.0 * used as f64 / limit as f64,
            reset_time(&meter["resetsAt"]),
            now,
        )
    })
    .collect();
    if let Some(billing) = billing
        && let Some(available) = micro(&billing["availableMicroCents"])
    {
        let use_balance = go["useBalance"].as_bool().unwrap_or(false);
        let used = if use_balance && available > 0 {
            0.0
        } else {
            100.0
        };
        let balance = micro(&billing["balanceMicroCents"]).unwrap_or(available);
        if let Some(mut credits) = reading(provider, account, "credits", used, None, now) {
            credits.balance = Some(dollars(balance));
            readings.push(credits);
        }
    }
    readings
}
