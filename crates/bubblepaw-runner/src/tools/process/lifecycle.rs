use super::foreground::set_background;
use super::spool::remove_spool;
use super::{ProcessStatus, ProcessTools, cancel};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

impl ProcessTools {
    pub fn jobs(&self, owner: &str) -> Result<Value> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow!("process registry poisoned"))?;
        let mut jobs = Vec::new();
        for (id, session) in sessions
            .iter()
            .filter(|(_, session)| session.owner == owner)
        {
            let state = session
                .state
                .lock()
                .map_err(|_| anyhow!("process status poisoned"))?;
            let stdout = session
                .stdout
                .lock()
                .map_err(|_| anyhow!("stdout poisoned"))?;
            let stderr = session
                .stderr
                .lock()
                .map_err(|_| anyhow!("stderr poisoned"))?;
            jobs.push(json!({
                "handle": format!("process:{id}"),
                "invocationId": session.invocation_id,
                "command": session.command,
                "status": state.status.as_ref().map_or("running", ProcessStatus::name),
                "exitCode": state.status.as_ref().and_then(|status| status.exit_code),
                "stdoutBytes": stdout.total,
                "stderrBytes": stderr.total,
                "outputBytes": stdout.total.saturating_add(stderr.total),
                "spooledBytes": stdout.spool_bytes.saturating_add(stderr.spool_bytes),
                "ageMs": session.created.elapsed().as_millis().min(u64::MAX as u128) as u64,
                "backgrounded": state.backgrounded,
                "foreground": state.sync_waiting
            }));
        }
        jobs.sort_by(|left, right| left["handle"].as_str().cmp(&right["handle"].as_str()));
        Ok(json!({"jobs": jobs}))
    }

    pub fn background(&self, owner: &str, handle: &str) -> Result<Value> {
        let session = self.session(handle, owner)?;
        set_background(&session, Some("user"), &self.wake_coordinator())?;
        self.snapshot(handle, &session, 0, 0, Some("user"), false)
    }

    pub fn interrupt_waits(&self, owner: &str) -> usize {
        let Ok(sessions) = self.sessions.lock() else {
            return 0;
        };
        let mut count = 0;
        for session in sessions.values().filter(|session| session.owner == owner) {
            let Ok(mut state) = session.state.lock() else {
                continue;
            };
            if state.sync_waiting && state.status.is_none() && state.background_reason.is_none() {
                state.backgrounded = true;
                state.background_reason = Some("steer");
                count += 1;
                session.foreground_changed.notify_waiters();
            }
        }
        count
    }

    /// Bounded, owner-only facts for transient continuation context. Never reads output.
    pub fn continuation_status(&self, owner: &str) -> Value {
        let Ok(sessions) = self.sessions.lock() else {
            return json!({"available": false});
        };
        // Listed while running or backgrounded, or after an exit whose terminal
        // status no tool result has returned yet. Delivered exits are omitted.
        let mut entries = sessions
            .iter()
            .filter(|(_, session)| session.owner == owner)
            .filter_map(|(id, session)| {
                let (active, status, exit_code, unread) = match session.state.lock() {
                    Ok(state) => (
                        state.status.is_none(),
                        state.status.as_ref().map_or("running", ProcessStatus::name),
                        state.status.as_ref().and_then(|status| status.exit_code),
                        state.status.is_some() && !state.delivered,
                    ),
                    Err(_) => (true, "unavailable", None, false),
                };
                (active || unread).then(|| {
                    (
                        active,
                        session.created,
                        json!({
                            "handle": format!("process:{id}"),
                            "status": status,
                            "exitCode": exit_code,
                            "unread": unread
                        }),
                    )
                })
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| right.0.cmp(&left.0).then(right.1.cmp(&left.1)));
        let omitted = entries.len().saturating_sub(8);
        let entries = entries
            .into_iter()
            .take(8)
            .map(|(_, _, value)| value)
            .collect::<Vec<_>>();
        json!({"available": true, "entries": entries, "omitted": omitted})
    }

    pub async fn cancel_owner(&self, owner: &str) {
        let sessions = self
            .sessions
            .lock()
            .map(|v| {
                v.values()
                    .filter(|s| s.owner == owner)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for session in &sessions {
            session.retired.store(true, Ordering::Release);
        }
        futures_util::future::join_all(sessions.iter().map(|s| cancel(s))).await;
        for session in &sessions {
            remove_spool(session);
        }
        if let Ok(mut registry) = self.sessions.lock() {
            registry.retain(|_, session| session.owner != owner);
        }
        self.wake_coordinator().discard(owner, "process:");
    }

    pub async fn shutdown(&self) {
        // Views only own a workspace binding. Their caller cancels its session
        // through cancel_owner; the root host owns global shutdown.
        if self._owner.is_some() {
            return;
        }
        let sessions = self
            .sessions
            .lock()
            .map(|v| v.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for session in &sessions {
            session.retired.store(true, Ordering::Release);
        }
        futures_util::future::join_all(sessions.iter().map(|s| cancel(s))).await;
        for session in &sessions {
            remove_spool(session);
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
    }
}
