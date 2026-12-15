use super::{MAX_LOG_BYTES, MAX_LOG_LINES, MAX_OUTPUT_BYTES, MAX_OUTPUTS, MAX_RETURN_BYTES};
use anyhow::{Result, ensure};
use bubblepaw_core::{CancellationToken, ToolContext, ToolDispatcher};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::sync::{Notify, oneshot};

#[derive(Default)]
pub(super) struct View {
    pub(super) generation: u64,
    pub(super) execution_id: Option<String>,
    pub(super) status: String,
    pub(super) waiting: usize,
    pub(super) sync_exec_waiting: usize,
    pub(super) queued_other_waiting: usize,
    pub(super) time_waiting: usize,
    pub(super) handles: Vec<String>,
    pub(super) state: Value,
    pub(super) outputs: Vec<Value>,
    pub(super) output_bytes: usize,
    pub(super) logs: Vec<String>,
    pub(super) log_bytes: usize,
    pub(super) logs_omitted: usize,
    pub(super) images: Option<Arc<Mutex<crate::images::ImageBatch>>>,
    pub(super) last_error: Option<String>,
    pub(super) last_process_diagnostic: Option<String>,
    pub(super) last_result: Option<Value>,
    pub(super) result_execution_id: Option<String>,
    pub(super) state_changes: Vec<String>,
    pub(super) pending_reset_notice: Option<String>,
    pub(super) background: bool,
    pub(super) resetting: bool,
}

impl View {
    pub(super) fn background_on_steer(&mut self) -> bool {
        let ordinary_pending = if self.sync_exec_waiting > 0 {
            self.waiting.saturating_sub(self.sync_exec_waiting) + self.queued_other_waiting
        } else {
            self.waiting
        };
        if self.execution_id.is_some() && ordinary_pending > 0 && !self.background {
            self.background = true;
            self.status = "background".into();
            true
        } else {
            false
        }
    }

    pub(super) fn result(&self, name: &str) -> Value {
        let mut result = self.json(name);
        result.as_object_mut().unwrap().remove("state");
        result
    }

    pub(super) fn json(&self, name: &str) -> Value {
        // Output text is kept whole. The whole-output budget below bounds every
        // path that reaches the model (result, inspection, environment listing
        // and environment actions): later outputs are dropped and counted.
        let mut bytes = 0;
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                let mut preview = output.clone();
                if let Some(alt) = preview["alt"].as_str() {
                    let truncated = alt.chars().count() > 160;
                    preview["alt"] = json!(alt.chars().take(160).collect::<String>());
                    if truncated {
                        preview["alt_truncated"] = json!(true);
                    }
                }
                preview
            })
            .take_while(|output| {
                bytes += output.to_string().len();
                bytes <= 24 * 1024
            })
            .collect::<Vec<_>>();
        json!({
            "name": name,
            "generation": self.generation,
            "execution_id": self.execution_id,
            "status": self.status,
            "waiting": self.waiting,
            "time_waiting": self.time_waiting,
            "handles": self.handles,
            "state": self.state,
            "output_count": self.outputs.len(),
            "outputs_omitted": self.outputs.len() - outputs.len(),
            "outputs": outputs,
            "last_error": self.last_error,
            "result_available": self.last_result.is_some(),
            "result_execution_id": self.result_execution_id,
            "state_changes": self.state_changes,
        })
    }

    pub(super) fn inspection(&self, name: &str) -> Value {
        let mut inspection = self.json(name);
        if let Some(result) = &self.last_result {
            inspection["result"] = result.clone();
            // Keep an intact return value within the dispatcher's 64 KiB reply
            // budget; explicitly mark any omitted environment previews.
            let mut omitted = Vec::new();
            for field in ["outputs", "state", "handles"] {
                if inspection.to_string().len() <= MAX_RETURN_BYTES + 2048 {
                    break;
                }
                inspection.as_object_mut().unwrap().remove(field);
                omitted.push(field);
                inspection["inspection_omitted"] = json!(omitted);
            }
        }
        inspection
    }
}

pub(super) struct Environment {
    pub(super) sender: mpsc::Sender<Command>,
    pub(super) view: Arc<Mutex<View>>,
    pub(super) cancellation: Arc<Mutex<Option<CancellationToken>>>,
    pub(super) notify: Arc<Notify>,
    pub(super) wake: Arc<Notify>,
    pub(super) wake_epoch: Arc<AtomicUsize>,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) join: Mutex<Option<thread::JoinHandle<()>>>,
}

pub(super) struct CallerGuard {
    pub(super) environment: Arc<Environment>,
    pub(super) token: CancellationToken,
    pub(super) armed: bool,
}

impl Drop for CallerGuard {
    fn drop(&mut self) {
        if self.armed && !self.environment.view.lock().unwrap().background {
            self.token.cancel();
        }
    }
}

pub(super) enum Command {
    Execute(Box<CellCommand>),
    Reset,
    Close,
}

pub(super) struct CellCommand {
    pub(super) context: ToolContext,
    pub(super) dispatcher: ToolDispatcher,
    pub(super) code: String,
    pub(super) name: String,
    pub(super) handle: tokio::runtime::Handle,
    pub(super) max_output_tokens: usize,
    pub(super) images: Arc<Mutex<crate::images::ImageBatch>>,
    pub(super) done: oneshot::Sender<Result<String>>,
}

pub(super) struct CellResult {
    pub(super) value: Option<Value>,
    pub(super) state_changes: Vec<String>,
}

pub(super) struct HostCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) wait: WaitKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitKind {
    None,
    Operation,
    Time,
    SyncExec,
}

impl WaitKind {
    pub(super) fn for_call(name: &str, input: &Value) -> Self {
        match name {
            "wait" if input.get("ms").is_some() => Self::Time,
            "wait" | "web_search" | "web_fetch" | "question" => Self::Operation,
            "poll"
                if input["yieldMs"]
                    .as_u64()
                    .is_some_and(|yield_ms| yield_ms > 0) =>
            {
                Self::Operation
            }
            "exec"
                if input["background"].as_bool() != Some(true)
                    && input["yieldMs"].as_u64() != Some(0) =>
            {
                Self::SyncExec
            }
            _ => Self::None,
        }
    }

    pub(super) fn is_wait(self) -> bool {
        self != Self::None
    }

    pub(super) fn enqueue(self, view: &mut View) {
        if matches!(self, Self::Operation | Self::Time) {
            view.queued_other_waiting += 1;
        }
    }
}

pub(super) struct Completion {
    pub(super) id: String,
    pub(super) wait: WaitKind,
    pub(super) result: Result<Value>,
}

#[derive(Clone)]
pub(super) struct Owner {
    pub(super) context: ToolContext,
    pub(super) dispatcher: ToolDispatcher,
    pub(super) id: String,
    pub(super) generation: u64,
    pub(super) environment: String,
    pub(super) view: Arc<Mutex<View>>,
    pub(super) wake: Arc<Notify>,
    pub(super) wake_epoch: Arc<AtomicUsize>,
    pub(super) idle_limit: Duration,
    pub(super) images: Arc<Mutex<crate::images::ImageBatch>>,
}

impl Owner {
    pub(super) fn process_diagnostic(&self, diagnostic: Option<String>) {
        let mut view = self.view.lock().unwrap();
        if view.execution_id.as_deref() == Some(self.id.as_str()) {
            view.last_process_diagnostic = diagnostic.map(|text| text.chars().take(2048).collect());
        }
    }

    pub(super) fn output(&self, output: Value) -> Result<()> {
        ensure!(!self.context.cancellation.is_cancelled(), "Cell cancelled");
        let size = output.to_string().len();
        let mut view = self.view.lock().unwrap();
        ensure!(
            view.execution_id.as_deref() == Some(self.id.as_str()),
            "Output belongs to a completed cell"
        );
        if output["type"] == "log" {
            if let Some(line) = output["text"].as_str()
                && view.logs.len() < MAX_LOG_LINES
                && view.log_bytes.saturating_add(line.len()) <= MAX_LOG_BYTES
            {
                view.logs.push(line.to_owned());
                view.log_bytes += line.len();
            } else {
                view.logs_omitted += 1;
            }
            return Ok(());
        }
        ensure!(
            size <= 64 * 1024
                && view.outputs.len() < MAX_OUTPUTS
                && view.output_bytes.saturating_add(size) <= MAX_OUTPUT_BYTES,
            "Cell output limit reached"
        );
        self.dispatcher
            .emit_output(&self.context, &self.id, output.clone())?;
        view.outputs.push(output);
        view.output_bytes += size;
        Ok(())
    }
}
