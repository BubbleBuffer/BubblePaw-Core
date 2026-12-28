use super::super::workspace::string;
use super::foreground::await_session;
use super::spool::remove_spool;
use super::{ProcessTools, REPLY_BYTES, TEXT_STDOUT_BYTES, failed_exit, finished_text};
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use bubblepaw_core::{Tool, ToolContext, ToolDefinition, ToolDispatcher, ToolResult};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct ProcessTool {
    pub(super) processes: Arc<ProcessTools>,
    pub(super) name: &'static str,
}

#[async_trait]
impl Tool for ProcessTool {
    fn take_reminders(&self, session_id: &str) -> Vec<bubblepaw_core::Reminder> {
        if self.name == "exec" {
            self.processes.take_reminders(session_id)
        } else {
            Vec::new()
        }
    }

    fn interrupt_wait(&self, session_id: &str) -> usize {
        if self.name == "exec" {
            self.processes.interrupt_waits(session_id)
        } else {
            0
        }
    }

    fn cancel_session(&self, session_id: &str) -> usize {
        if self.name != "exec" {
            return 0;
        }
        let Ok(sessions) = self.processes.sessions.lock() else {
            return 0;
        };
        let mut stopped = 0;
        for session in sessions.values().filter(|s| s.owner == session_id) {
            if session
                .state
                .lock()
                .is_ok_and(|state| state.status.is_none())
                && !session.stop.is_cancelled()
            {
                session.stop.cancel();
                stopped += 1;
            }
            remove_spool(session);
        }
        stopped
    }

    /// The model is shown `command` as a string only; the argv object form
    /// stays valid for older callers and scripts (`cmd` tagged templates).
    fn validation_schema(&self) -> Option<Value> {
        if self.name != "exec" {
            return None;
        }
        let mut schema = self.definition().input_schema;
        schema["properties"]["command"] = json!({
            "oneOf": [
                {"type": "string"},
                {
                    "type": "object",
                    "properties": {
                        "parts": {"type": "array", "items": {"type": "string"}},
                        "values": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["parts", "values"],
                    "additionalProperties": false
                }
            ]
        });
        Some(schema)
    }

    fn definition(&self) -> ToolDefinition {
        let exec_description = format!(
            "Run a command in the shell and return its output and exit code. command is a plain string, run with stdin closed by {}: write it for that shell; pipes, redirects, && chains and shell builtins work. A finished command returns its output as plain text: stdout, then stderr after a [stderr] line, then a bracketed line for a non-zero exit code, a timeout or cut output; without such a line the exit code is 0. A js script gets an object with stdout, stderr and exitCode instead. A non-zero exit, a timeout or a launch failure is an error result; read stderr and fix the command instead of repeating it. cwd/workdir defaults to workspace and accepts the chat and project scratchpads named in the prompt. Sync by default, up to exec.sync_timeout_secs (default 300); returns status:backgrounded with reason:sync_timeout without killing. User backgrounding returns reason:user; explicit host wait release retains reason:steer. Ordinary steering does not release foreground waits. background:true returns immediately with a running handle. Explicit yieldMs collects foreground output up to the sync timeout. timeoutMs is a hard deadline that kills. Of a long output the head and tail are shown: at most {} KiB of stdout ({} KiB in js) and {} KiB of stderr. When output is cut, the result names the absolute path of a text file with the full output, or says why there is none (js: fullOutput or fullOutputError, over 64 KiB); read that file with read line ranges. Use the file tools to read, search and edit files. The process may access files outside workspace.",
            crate::exec_shell::invocation(&self.processes.config.get().shell),
            TEXT_STDOUT_BYTES / 1024,
            REPLY_BYTES / 1024,
            REPLY_BYTES / 1024
        );
        let poll_description = format!(
            "Poll a conversation-owned process. An omitted cursor reads since the session's previous cursorless poll. The first poll starts at byte zero; exec does not consume it. Pass a cursor for an independent reader. Each stream returns at most {} KiB; retention and reply-budget gaps are reported explicitly. A terminal poll preserves complete output over 64 KiB in fullOutput before reaping the disk spool; later terminal polls reuse the reference. Capture loss produces fullOutputError. Bounded RAM previews remain.",
            REPLY_BYTES / 1024
        );
        let (description, properties, required): (&str, _, _) = match self.name {
            "exec" => (
                exec_description.as_str(),
                json!({
                    "command": {"type": "string"},
                    "cwd": {"type": "string"},
                    "workdir": {"type": "string"},
                    "yieldMs": {"type": "integer", "minimum": 0},
                    "timeoutMs": {"type": "integer", "minimum": 1},
                    "background": {"type": "boolean"}
                }),
                vec!["command"],
            ),
            "poll" => (
                poll_description.as_str(),
                json!({
                    "handle": {"type": "string"},
                    "cursor": {
                        "type": "object",
                        "properties": {
                            "stdout": {"type": "integer", "minimum": 0},
                            "stderr": {"type": "integer", "minimum": 0}
                        },
                        "additionalProperties": false
                    },
                    "yieldMs": {"type": "integer", "minimum": 0}
                }),
                vec!["handle"],
            ),
            "cancel" => (
                "Cancel a conversation-owned process and terminate its tree where the OS permits.",
                json!({"handle": {"type": "string"}}),
                vec!["handle"],
            ),
            "wait" => (
                "Wait asynchronously for ms, or for a process handle. Optional timeoutMs returns timeout without cancelling the process. Cancellation always wakes the wait.",
                json!({
                    "ms": {"type": "integer", "minimum": 0},
                    "handle": {"type": "string"},
                    "timeoutMs": {"type": "integer", "minimum": 0}
                }),
                vec![],
            ),
            "jobs" => (
                "List this session's process handles, status, exit code, output byte counts and age. Jobs belong to this host and cannot be recovered after restart.",
                json!({}),
                vec![],
            ),
            _ => unreachable!("registered process capability"),
        };
        ToolDefinition {
            approval: Default::default(),
            name: self.name.into(),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
            read_only: matches!(self.name, "wait" | "jobs"),
        }
    }

    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        ensure!(!context.cancellation.is_cancelled(), "cancelled");
        Ok(ToolResult::text(serde_json::to_string(
            &self
                .processes
                .execute(self.name, context, input, false)
                .await
                .map_err(|error| anyhow!("{} could not run: {error:#}", self.name))?,
        )?))
    }

    async fn invoke_with_dispatcher(
        &self,
        context: ToolContext,
        input: Value,
        dispatcher: ToolDispatcher,
    ) -> Result<ToolResult> {
        ensure!(!context.cancellation.is_cancelled(), "cancelled");
        let starting = self.name == "exec";
        // The model reads text; a script gets the object.
        let as_text = starting && dispatcher.origin() != "js";
        let mut value = self
            .processes
            .execute(self.name, context.clone(), input, as_text)
            .await
            .map_err(|error| anyhow!("{} could not run: {error:#}", self.name))?;
        let running = value["status"] == "running" || value["status"] == "backgrounded";
        if starting && running {
            let handle = string(&value, "handle")?.to_owned();
            let session = self.processes.session(&handle, &context.session_id)?;
            // Cancellation ends the background wait without leaving an effect boundary open.
            let cancellation = context.cancellation.clone();
            tokio::spawn(async move {
                if await_session(&session, None, &cancellation).await.is_ok()
                    && let Err(error) = dispatcher
                        .complete_effect_for_session(&context.session_id, &context.invocation_id)
                {
                    tracing::warn!(
                        target: "bubblepaw::effects",
                        invocation = %context.invocation_id,
                        %error,
                        "could not complete a finished process effect"
                    );
                }
            });
            Ok(ToolResult::pending(serde_json::to_string(&value)?))
        } else if as_text {
            let text = finished_text(&value);
            // The model, unlike a script, reads is_error as "this call failed".
            let result = if failed_exit(&value) {
                ToolResult::error(text)
            } else {
                ToolResult::text(text)
            };
            // Interfaces and metrics read the typed facts; the output is in the text.
            if let Some(facts) = value.as_object_mut() {
                facts.remove("stdout");
                facts.remove("stderr");
            }
            Ok(result.with_details(value))
        } else {
            Ok(ToolResult::text(serde_json::to_string(&value)?))
        }
    }
}
