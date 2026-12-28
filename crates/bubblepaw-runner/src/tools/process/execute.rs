use super::super::workspace::{string, unsigned, validate_fields};
use super::foreground::{ForegroundOutcome, await_foreground, await_session, set_background};
use super::spool::remove_spool;
use super::start::{exec_yield_ms, process_wait_ms};
use super::{
    MAX_YIELD_MS, ProcessSession, ProcessStatus, ProcessTools, REPLY_BYTES, TEXT_STDOUT_BYTES,
    cancel, process_diagnostic, with_process_diagnostic,
};
use anyhow::{Result, anyhow, bail, ensure};
use bubblepaw_core::ToolContext;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};

impl ProcessTools {
    /// `as_text`: the model called this itself and reads the result as text. It
    /// sees more of stdout than a script, and the full output of a finished
    /// command is kept whenever part is omitted, since it gets no handle to poll.
    pub(super) async fn execute(
        &self,
        name: &str,
        context: ToolContext,
        input: Value,
        as_text: bool,
    ) -> Result<Value> {
        if name == "wait" {
            return self.wait(context, input).await;
        }
        if name == "jobs" {
            validate_fields(&input, &[])?;
            return self.jobs(&context.session_id);
        }
        // One snapshot controls admission, foreground wait and output capture.
        let config = self.config.get();
        let starting = name == "exec";
        let cancelling = name == "cancel";
        let fields: &[&str] = match name {
            "exec" => &[
                "command",
                "cwd",
                "workdir",
                "yieldMs",
                "timeoutMs",
                "background",
            ],
            "poll" => &["handle", "cursor", "yieldMs"],
            "cancel" => &["handle"],
            _ => bail!("unknown process tool"),
        };
        validate_fields(&input, fields)?;
        let background = match input.get("background") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| anyhow!("background must be a boolean"))?,
        };
        let sync_ms = config.sync_timeout_secs.saturating_mul(1000);
        let yield_ms = if starting {
            exec_yield_ms(&input, sync_ms)?
        } else {
            unsigned(&input, "yieldMs", Some(0))?
                .unwrap()
                .min(MAX_YIELD_MS)
        };
        let (stdout_cursor, stderr_cursor) = match input.get("cursor") {
            None => (0, 0),
            Some(cursor) => {
                validate_fields(cursor, &["stdout", "stderr"])?;
                (
                    unsigned(cursor, "stdout", Some(0))?.unwrap(),
                    unsigned(cursor, "stderr", Some(0))?.unwrap(),
                )
            }
        };
        let (handle, session) = if starting {
            self.start(&context, &input, &config)?
        } else {
            let session = self.session(string(&input, "handle")?, &context.session_id)?;
            (session.handle.clone(), session)
        };
        if cancelling {
            cancel(&session).await;
        }
        let mut reason = None;
        if starting {
            if background || yield_ms == 0 {
                set_background(&session, None, &self.wake_coordinator())?;
                if !background && input.get("yieldMs").is_none() {
                    reason = Some("sync_timeout");
                }
            } else {
                match await_foreground(
                    &session,
                    yield_ms,
                    &context.cancellation,
                    &self.wake_coordinator(),
                )
                .await?
                {
                    ForegroundOutcome::Finished => {}
                    ForegroundOutcome::Background(value) => reason = Some(value),
                    ForegroundOutcome::Timeout => {
                        reason = if yield_ms == sync_ms {
                            Some("sync_timeout")
                        } else {
                            None
                        };
                        set_background(&session, reason, &self.wake_coordinator())?;
                    }
                }
            }
        } else if yield_ms > 0 && !cancelling {
            await_session(&session, Some(yield_ms), &context.cancellation).await?;
        }
        let value = if name == "poll" && input.get("cursor").is_none() {
            let mut cursors = session
                .read_cursor
                .lock()
                .map_err(|_| anyhow!("process cursor poisoned"))?;
            let (stdout_cursor, stderr_cursor) = *cursors;
            let value = self.snapshot(
                &handle,
                &session,
                stdout_cursor,
                stderr_cursor,
                reason,
                as_text,
            )?;
            *cursors = (
                value["cursor"]["stdout"].as_u64().unwrap_or(stdout_cursor),
                value["cursor"]["stderr"].as_u64().unwrap_or(stderr_cursor),
            );
            value
        } else {
            self.snapshot(
                &handle,
                &session,
                stdout_cursor,
                stderr_cursor,
                reason,
                as_text,
            )?
        };
        if value["status"] != "running" && value["status"] != "backgrounded" {
            // The terminal status is in this tool result, so the model has it.
            if let Ok(mut state) = session.state.lock() {
                state.delivered = true;
            }
            remove_spool(&session);
        }
        Ok(value)
    }

    pub(super) fn snapshot(
        &self,
        handle: &str,
        session: &ProcessSession,
        stdout_cursor: u64,
        stderr_cursor: u64,
        reason: Option<&str>,
        as_text: bool,
    ) -> Result<Value> {
        let status = session
            .state
            .lock()
            .map_err(|_| anyhow!("process status poisoned"))?
            .status
            .clone()
            .filter(|_| session.finalized.load(Ordering::Acquire));
        let mut stdout = session
            .stdout
            .lock()
            .map_err(|_| anyhow!("stdout poisoned"))?;
        let mut stderr = session
            .stderr
            .lock()
            .map_err(|_| anyhow!("stderr poisoned"))?;
        let stdout_limit = if as_text {
            TEXT_STDOUT_BYTES
        } else {
            REPLY_BYTES
        };
        let (out, out_capture) = stdout.since(stdout_cursor, stdout_limit)?;
        let (err, err_capture) = stderr.since(stderr_cursor, REPLY_BYTES)?;
        let mut value = json!({
            "status": status.as_ref().map_or(
                if reason.is_some() { "backgrounded" } else { "running" },
                ProcessStatus::name,
            ),
            "handle": handle,
            "stdout": out,
            "stderr": err,
            "cursor": {"stdout": stdout.total, "stderr": stderr.total},
            "exitCode": status.as_ref().and_then(|s| s.exit_code),
            "capture": {"stdout": out_capture, "stderr": err_capture}
        });
        if let Some(note) = status.as_ref().and_then(|status| status.note.as_deref()) {
            value["note"] = json!(note);
        }
        if status.is_none()
            && let Some(reason) = reason
        {
            value["reason"] = json!(reason);
        }
        let cut = ["stdout", "stderr"].iter().any(|stream| {
            value["capture"][stream]["gaps"]
                .as_array()
                .is_some_and(|gaps| !gaps.is_empty())
        });
        if status.is_some()
            && (stdout.total.saturating_add(stderr.total) > crate::spill::RESULT_LIMIT_BYTES as u64
                || as_text && cut)
            && let Some(spills) = &self.spills
        {
            let mut saved = session
                .full_output
                .lock()
                .map_err(|_| anyhow!("process spill poisoned"))?;
            if saved.is_none() {
                let reference = (|| -> Result<Value> {
                    let out = stdout.full_text()?.ok_or_else(|| {
                        anyhow!(
                            "stdout exceeded its capture limit or had a capture error; complete output is unavailable"
                        )
                    })?;
                    let err = stderr.full_text()?.ok_or_else(|| {
                        anyhow!(
                            "stderr exceeded its capture limit or had a capture error; complete output is unavailable"
                        )
                    })?;
                    let mut full = value.clone();
                    full.as_object_mut().unwrap().remove("stdout");
                    full.as_object_mut().unwrap().remove("stderr");
                    for stream in ["stdout", "stderr"] {
                        full["capture"][stream]["gaps"] = json!([]);
                    }
                    spills.save(
                        &session.owner,
                        &format!("[process result]\n{full}\n[stdout]\n{out}\n[stderr]\n{err}"),
                    )
                })();
                *saved = Some(match reference {
                    Ok(reference) => json!({"fullOutput": reference}),
                    Err(error) => {
                        json!({"fullOutputError": format!("Could not save full output: {error}")})
                    }
                });
            }
            for (key, entry) in saved.as_ref().unwrap().as_object().unwrap() {
                value[key] = entry.clone();
            }
        }
        Ok(with_process_diagnostic(value))
    }

    async fn wait(&self, context: ToolContext, input: Value) -> Result<Value> {
        validate_fields(&input, &["ms", "handle", "timeoutMs"])?;
        if input.get("ms").is_some() {
            ensure!(
                input.get("handle").is_none() && input.get("timeoutMs").is_none(),
                "wait accepts either ms or handle with optional timeoutMs"
            );
            let ms = unsigned(&input, "ms", None)?.unwrap();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(ms)) => {},
                _ = context.cancellation.cancelled() => bail!("cancelled"),
            }
            return Ok(json!({"status": "completed", "ms": ms}));
        }
        let timeout = Some(process_wait_ms(&input)?);
        let session = self.session(string(&input, "handle")?, &context.session_id)?;
        let handle = session.handle.as_str();
        let completed = await_session(&session, timeout, &context.cancellation).await?;
        let status = session
            .state
            .lock()
            .map_err(|_| anyhow!("process status poisoned"))?
            .status
            .clone();
        let note = status.as_ref().and_then(|status| status.note.clone());
        let returns_terminal = completed && status.is_some();
        let mut result = json!({
            "status": if completed { status.as_ref().map_or("running", ProcessStatus::name) } else { "timeout" },
            "handle": handle,
            "exitCode": status.and_then(|s| s.exit_code),
        });
        if returns_terminal {
            // Returned to the model below, so the exit no longer needs a runtime note.
            if let Ok(mut state) = session.state.lock() {
                state.delivered = true;
            }
        }
        if let Some(note) = note {
            result["note"] = json!(note);
        }
        let mut evidence = self.snapshot(handle, &session, 0, 0, None, false)?;
        evidence["status"] = result["status"].clone();
        if let Some(diagnostic) = process_diagnostic(&evidence, true) {
            result["diagnostic"] = json!(diagnostic);
        }
        for key in ["fullOutput", "fullOutputError"] {
            if let Some(value) = evidence.get(key) {
                result[key] = value.clone();
            }
        }
        Ok(result)
    }
}
