use super::ProcessSession;
use super::spool::{prepare_notice, publish_notice};
use crate::wake::WakeCoordinator;
use anyhow::{Result, anyhow, bail};
use bubblepaw_core::CancellationToken;
use std::{sync::atomic::Ordering, time::Duration};

/// Enroll before checking completion so a concurrent exit cannot lose its wakeup.
pub(super) async fn await_session(
    session: &ProcessSession,
    timeout: Option<u64>,
    cancellation: &CancellationToken,
) -> Result<bool> {
    let changed = session.changed.notified();
    tokio::pin!(changed);
    changed.as_mut().enable();
    if session
        .state
        .lock()
        .map_err(|_| anyhow!("process status poisoned"))?
        .status
        .is_some()
        && session.finalized.load(Ordering::Acquire)
    {
        return Ok(true);
    }
    let deadline = async {
        match timeout {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("cancelled"),
        _ = &mut changed => Ok(true),
        _ = deadline => Ok(false),
    }
}

pub(super) enum ForegroundOutcome {
    Finished,
    Background(&'static str),
    Timeout,
}

struct ForegroundGuard<'a> {
    session: &'a ProcessSession,
    notices: &'a WakeCoordinator,
}

impl Drop for ForegroundGuard<'_> {
    fn drop(&mut self) {
        let notice = if let Ok(mut state) = self.session.state.lock() {
            state.sync_waiting = false;
            if state.status.is_none() {
                state.backgrounded = true;
            }
            prepare_notice(&mut state)
        } else {
            None
        };
        if let Some(status) = notice {
            publish_notice(self.session, &self.session.handle, &status, self.notices);
        }
    }
}

/// Register both notifications before looking at state, so neither a user
/// background request nor a process exit can be lost during waiter setup.
pub(super) async fn await_foreground(
    session: &ProcessSession,
    ms: u64,
    cancellation: &CancellationToken,
    notices: &WakeCoordinator,
) -> Result<ForegroundOutcome> {
    let _foreground = ForegroundGuard { session, notices };
    let changed = session.changed.notified();
    let background = session.foreground_changed.notified();
    tokio::pin!(changed, background);
    changed.as_mut().enable();
    background.as_mut().enable();
    {
        let mut state = session
            .state
            .lock()
            .map_err(|_| anyhow!("process status poisoned"))?;
        if state.status.is_some() && session.finalized.load(Ordering::Acquire) {
            return Ok(ForegroundOutcome::Finished);
        }
        if let Some(reason) = state.background_reason {
            return Ok(ForegroundOutcome::Background(reason));
        }
        state.sync_waiting = true;
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(anyhow!("cancelled")),
        _ = &mut changed => Ok(ForegroundOutcome::Finished),
        _ = &mut background => {
            let state = session.state.lock().map_err(|_| anyhow!("process status poisoned"))?;
            Ok(if state.status.is_some() {
                ForegroundOutcome::Finished
            } else {
                ForegroundOutcome::Background(state.background_reason.unwrap_or("user"))
            })
        },
        _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(ForegroundOutcome::Timeout),
    }
}

pub(super) fn set_background(
    session: &ProcessSession,
    reason: Option<&'static str>,
    notices: &WakeCoordinator,
) -> Result<()> {
    let mut state = session
        .state
        .lock()
        .map_err(|_| anyhow!("process status poisoned"))?;
    state.backgrounded = true;
    if state.status.is_none() && state.background_reason.is_none() {
        state.background_reason = reason;
    }
    // If exit raced with detachment, it still gets exactly one completion notice.
    let notice = prepare_notice(&mut state);
    drop(state);
    if let Some(status) = notice {
        publish_notice(session, &session.handle, &status, notices);
    }
    session.foreground_changed.notify_waiters();
    Ok(())
}

pub(super) async fn cancel(session: &ProcessSession) {
    session.stop.cancel();
    let _ = await_session(session, Some(8_000), &CancellationToken::new()).await;
}
