//! How ended remote sessions are logged: failures at warn, rate limited, and
//! ordinary endings at debug.
use super::Inner;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// At most one failure warning per session kind in this window.
const WARN_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionKind {
    Session,
    Egress,
    Pairing,
}

impl SessionKind {
    fn index(self) -> usize {
        match self {
            Self::Session => 0,
            Self::Egress => 1,
            Self::Pairing => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Egress => "egress",
            Self::Pairing => "pairing",
        }
    }
}

pub(super) struct WarningGate {
    state: Mutex<WarningState>,
}

struct WarningState {
    last: [Option<Instant>; 3],
    suppressed: [u64; 3],
}

impl WarningGate {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(WarningState {
                last: [None; 3],
                suppressed: [0; 3],
            }),
        }
    }

    /// Note a warning for `kind` at `now`; `None` when it is suppressed. When
    /// allowed, returns how many were suppressed since the last one.
    fn allow(&self, kind: SessionKind, now: Instant) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        let index = kind.index();
        if let Some(last) = state.last[index]
            && now.saturating_duration_since(last) < WARN_WINDOW
        {
            state.suppressed[index] += 1;
            return None;
        }
        state.last[index] = Some(now);
        Some(std::mem::take(&mut state.suppressed[index]))
    }
}

pub(super) fn log_session_error(inner: &Inner, kind: SessionKind, error: &anyhow::Error) {
    if is_ordinary(error) {
        tracing::debug!(session = kind.name(), "remote session ended: {error:#}");
    } else {
        limited_warn(inner, kind, &format!("remote session failed: {error:#}"));
    }
}

pub(super) fn limited_warn(inner: &Inner, kind: SessionKind, message: &str) {
    let Some(suppressed) = inner.warnings.allow(kind, Instant::now()) else {
        return;
    };
    if suppressed == 0 {
        tracing::warn!(session = kind.name(), "{}", message);
    } else {
        tracing::warn!(
            session = kind.name(),
            "{} ({} similar warnings suppressed)",
            message,
            suppressed
        );
    }
}

/// Whether a session error is an ordinary ending: the peer closed the
/// connection or went idle, or the server stopped (which returns `Ok`).
fn is_ordinary(error: &anyhow::Error) -> bool {
    let remote = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<bubblepaw_remote::Error>());
    match remote {
        Some(bubblepaw_remote::Error::Closed | bubblepaw_remote::Error::IdleTimeout) => true,
        Some(bubblepaw_remote::Error::Io(error)) => is_disconnect(error.kind()),
        Some(bubblepaw_remote::Error::WebSocket(error)) => std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .is_some_and(|error| is_disconnect(error.kind())),
        _ => false,
    }
}

fn is_disconnect(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind};

    #[test]
    fn warning_gate_allows_one_per_kind_and_counts_suppressed() {
        let gate = WarningGate::new();
        let start = Instant::now();
        assert_eq!(gate.allow(SessionKind::Session, start), Some(0));
        assert_eq!(
            gate.allow(SessionKind::Session, start + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            gate.allow(SessionKind::Egress, start + Duration::from_secs(5)),
            Some(0)
        );
        assert_eq!(
            gate.allow(SessionKind::Session, start + Duration::from_secs(10)),
            Some(1)
        );
        assert_eq!(
            gate.allow(SessionKind::Session, start + Duration::from_secs(11)),
            None
        );
        assert_eq!(
            gate.allow(SessionKind::Session, start + Duration::from_secs(20)),
            Some(1)
        );
    }

    #[test]
    fn ordinary_endings_are_classified_by_error_type() {
        let ordinary = |error: bubblepaw_remote::Error| {
            is_ordinary(&anyhow::Error::new(error).context("during a session"))
        };
        assert!(ordinary(bubblepaw_remote::Error::Closed));
        assert!(ordinary(bubblepaw_remote::Error::IdleTimeout));
        assert!(ordinary(bubblepaw_remote::Error::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "eof"
        ))));
        assert!(!ordinary(bubblepaw_remote::Error::UnpairedPeer));
        assert!(!ordinary(bubblepaw_remote::Error::WrongCode));
        assert!(!ordinary(bubblepaw_remote::Error::Protocol("bad frame")));
        assert!(!is_ordinary(&anyhow::anyhow!("internal failure")));
    }
}
