//! Volatile, session-owned QuickJS environments. Every cell has a fresh async
//! function scope; only `state` deliberately survives normal completion. There
//! is no heap checkpoint/replay. Cancellation and resource failures replace the
//! heap and increment its generation, because abandoned continuations cannot
//! safely share an environment with a subsequent cell.
//!
//! Each environment owns one OS thread and one bounded QuickJS runtime. Host
//! calls run on Tokio and return through a channel; the JS thread never blocks
//! on a Rust future. Explicit `wait` calls suspend the idle deadline, but every
//! JS job and the cumulative active JS time remain bounded. Backgrounding keeps
//! the original cell, cancellation token, dispatcher and output owner alive.
use crate::artifacts::ArtifactStore;
use anyhow::{Context as _, Result, ensure};
use bubblepaw_core::{
    CODE_TOOL, CancellationToken, Refusal, Store, ToolContext, ToolDefinition, ToolDispatcher,
    ToolRegistry, tool_definition_summary,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::sync::{Notify, oneshot};

#[path = "../codemode_reference.rs"]
mod reference;
use reference::js_reference;

mod bootstrap;
mod control;
mod execute;
mod host_calls;
mod output;
mod registration;
mod runtime;
mod view;
mod worker;

#[cfg(test)]
#[path = "../codemode_exec_tests/mod.rs"]
mod exec_tests;

use output::{MAX_RETURN_BYTES, OutputBudget, output_tokens};
use registration::JsTool;
use view::{CallerGuard, CellCommand, Command, Environment, View};
use worker::worker;

pub(super) const MAX_ENVS: usize = 16;
pub(super) const MAX_SESSION_ENVS: usize = 4;
pub(super) const MAX_CODE: usize = 128 * 1024;
pub(super) const MAX_OUTPUTS: usize = 64;
pub(super) const MAX_OUTPUT_BYTES: usize = 192 * 1024;
pub(super) const MAX_LOG_LINES: usize = 256;
pub(super) const MAX_LOG_BYTES: usize = 16 * 1024;
pub(super) const MAX_PENDING: usize = 64;
pub(super) const MEMORY_LIMIT: usize = 32 * 1024 * 1024;
pub(super) const JS_BUDGET: Duration = Duration::from_secs(3);
pub(super) const IDLE_LIMIT: Duration = Duration::from_secs(30);

pub struct CodeMode {
    pub(super) artifacts: Arc<ArtifactStore>,
    output_budget: Arc<OutputBudget>,
    environments: Mutex<BTreeMap<(String, String), Arc<Environment>>>,
    pub(super) idle_limit: Duration,
}

impl CodeMode {
    pub fn new(root: PathBuf, artifacts: Arc<ArtifactStore>) -> Result<Self> {
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "CodeMode workspace must be a directory");
        let spills = crate::spill::SpillStore::new(artifacts.data_dir())?;
        Ok(Self {
            artifacts,
            output_budget: Arc::new(OutputBudget::new(spills)?),
            environments: Mutex::new(BTreeMap::new()),
            idle_limit: IDLE_LIMIT,
        })
    }

    /// Replace the 30 s idle limit for JS host calls; tests use a short one.
    pub fn with_idle_limit(mut self, limit: Duration) -> Self {
        self.idle_limit = limit;
        self
    }

    pub fn register(self: &Arc<Self>, registry: &mut ToolRegistry, store: &Store) -> Result<()> {
        crate::environments::register(self, registry, store)?;
        self.register_js(registry)
    }

    /// Register only the JS model entrypoint; see [`crate::environments::register`].
    pub fn register_js(self: &Arc<Self>, registry: &mut ToolRegistry) -> Result<()> {
        registry.register(Arc::new(JsTool { mode: self.clone() }))
    }

    pub(crate) fn spill_store(&self) -> &crate::spill::SpillStore {
        &self.output_budget.spills
    }

    fn environment(&self, session: &str, name: &str, create: bool) -> Result<Arc<Environment>> {
        ensure!(!session.is_empty(), "A session is required");
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "Invalid environment name"
        );
        let key = (session.to_owned(), name.to_owned());
        let mut envs = self.environments.lock().unwrap();
        envs.retain(|_, env| {
            !(env.closed.load(Ordering::Acquire)
                && env
                    .join
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|j| j.is_finished()))
        });
        if let Some(env) = envs.get(&key) {
            ensure!(
                !env.closed.load(Ordering::Acquire),
                "Environment is closing"
            );
            return Ok(env.clone());
        }
        ensure!(
            create,
            "Unknown environment: {name}. Create it with environments first"
        );
        ensure!(
            envs.len() < MAX_ENVS,
            "Environment limit reached ({MAX_ENVS} total)"
        );
        ensure!(
            envs.keys().filter(|(s, _)| s == session).count() < MAX_SESSION_ENVS,
            "Session environment limit reached ({MAX_SESSION_ENVS})"
        );
        let view = Arc::new(Mutex::new(View {
            generation: 1,
            status: "idle".into(),
            state: json!([]),
            ..View::default()
        }));
        let cancellation = Arc::new(Mutex::new(None));
        let notify = Arc::new(Notify::new());
        let wake = Arc::new(Notify::new());
        let wake_epoch = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let artifacts = self.artifacts.clone();
        let output_budget = self.output_budget.clone();
        let idle_limit = self.idle_limit;
        let env = Arc::new(Environment {
            sender,
            view: view.clone(),
            cancellation: cancellation.clone(),
            notify: notify.clone(),
            wake: wake.clone(),
            wake_epoch: wake_epoch.clone(),
            closed: closed.clone(),
            join: Mutex::new(None),
        });
        let worker_env = env.clone();
        let handle = thread::Builder::new()
            .name(format!("codemode-{name}"))
            .spawn(move || {
                worker(receiver, worker_env, artifacts, output_budget, idle_limit);
            })
            .context("Starting QuickJS worker")?;
        *env.join.lock().unwrap() = Some(handle);
        envs.insert(key, env.clone());
        Ok(env)
    }

    pub(super) async fn execute(
        &self,
        mut context: ToolContext,
        dispatcher: ToolDispatcher,
        input: Value,
        images: Arc<Mutex<crate::images::ImageBatch>>,
    ) -> Result<String> {
        let code = input["code"]
            .as_str()
            .with_context(|| format!("{CODE_TOOL} requires code"))?
            .to_owned();
        ensure!(code.len() <= MAX_CODE, "Cell source exceeds 128 KiB");
        let max_output_tokens = output_tokens(&input)?;
        let session = context.session_id.clone();
        let name = input["environment"].as_str().unwrap_or("main");
        let env = self.environment(&context.session_id, name, name == "main")?;
        let id = uuid::Uuid::new_v4().to_string();
        let token = CancellationToken::new();
        // The host explicitly cancels environment work. Caller cancellation/drop
        // must not silently destroy a background continuation.
        context.cancellation = token.clone();
        {
            let mut view = env.view.lock().unwrap();
            ensure!(
                view.execution_id.is_none(),
                Refusal::conflict("Environment already has an active cell")
            );
            ensure!(!view.resetting, "Environment reset is pending");
            ensure!(!env.closed.load(Ordering::Acquire), "Environment closed");
            view.execution_id = Some(id);
            view.status = "running".into();
            view.background = false;
            view.outputs.clear();
            view.output_bytes = 0;
            view.logs.clear();
            view.log_bytes = 0;
            view.logs_omitted = 0;
            view.images = Some(images.clone());
            view.last_error = None;
            view.last_process_diagnostic = None;
            view.last_result = None;
            view.result_execution_id = None;
            view.state_changes.clear();
            view.handles.clear();
            *env.cancellation.lock().unwrap() = Some(token.clone());
        }
        let mut guard = CallerGuard {
            environment: env.clone(),
            token,
            armed: true,
        };
        let (sender, mut receiver) = oneshot::channel();
        env.sender.send(Command::Execute(Box::new(CellCommand {
            context,
            dispatcher,
            code,
            name: name.to_owned(),
            handle: tokio::runtime::Handle::current(),
            max_output_tokens,
            images,
            done: sender,
        })))?;
        loop {
            let notification = env.notify.notified();
            {
                let view = env.view.lock().unwrap();
                if view.background {
                    return Ok(self.output_budget.limit(
                        &session,
                        &view.result(name).to_string(),
                        &[],
                        max_output_tokens,
                    ));
                }
            }
            tokio::select! {
                result = &mut receiver => {
                    guard.armed = false;
                    return result.context("QuickJS worker stopped")?;
                }
                _ = notification => {},
            }
        }
    }
}

impl Drop for CodeMode {
    fn drop(&mut self) {
        for env in self.environments.get_mut().unwrap().values() {
            env.closed.store(true, Ordering::Release);
            if let Some(c) = env.cancellation.lock().unwrap().as_ref() {
                c.cancel();
            }
            let _ = env.sender.send(Command::Close);
        }
    }
}
