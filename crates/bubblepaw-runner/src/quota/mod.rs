//! Account meters and rejection scheduling belong to the host, not the engine.
use chrono::{DateTime, Utc};

mod attribution;
mod classify;
mod host;

pub use bubblepaw_ai::{QuotaStop, SHORT_WAIT, is_quota_stop};
pub use classify::{LimitAction, classify_limit};
pub use host::QuotaHost;

fn parsed_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}
