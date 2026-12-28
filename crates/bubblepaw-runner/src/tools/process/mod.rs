use super::workspace::WorkspaceTools;
use crate::config::ExecConfig;
use crate::wake::WakeCoordinator;
use anyhow::{Result, anyhow, ensure};
use bubblepaw_core::{CancellationToken, Refusal, Store, ToolContext, ToolRegistry};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::sync::Notify;

pub(super) const RETAIN_BYTES: usize = 32 * 1024;
pub(super) const MAX_YIELD_MS: u64 = 30_000;
pub(super) const REPLY_BYTES: usize = 16 * 1024;
/// Stdout of an exec the model calls itself. With stderr at `REPLY_BYTES` the
/// text stays under the 64 KiB cap on a whole tool result.
pub(super) const TEXT_STDOUT_BYTES: usize = 32 * 1024;
pub(super) const DEFAULT_WAIT_MS: u64 = 600_000;

#[path = "../process_scratch.rs"]
mod scratch;

#[path = "../process_diagnostic.rs"]
mod diagnostic;
use diagnostic::{failed_exit, finished_text, process_diagnostic, with_process_diagnostic};

#[path = "../process_reminders.rs"]
mod reminder_notices;

#[path = "../process_shell.rs"]
mod shell;
use shell::{cwd_note, shell_command};

mod execute;
mod foreground;
mod lifecycle;
mod output;
mod spool;
mod start;
mod tool;

#[cfg(test)]
mod tests;

use foreground::cancel;
use output::Output;
use spool::{SWEEP_LOCK, remove_spool, sweep_spools};
#[cfg(test)]
use start::{exec_yield_ms, process_wait_ms};
use tool::ProcessTool;

pub(super) type SharedEnvironment = Arc<RwLock<Option<Vec<(String, String)>>>>;

/// Host-owned pipe processes. Pipe output is transient, with bounded previews
/// and an optional bounded disk spool; no output chunks enter the chat store.
pub struct ProcessTools {
    pub(super) workspace: WorkspaceTools,
    pub(super) config: Arc<crate::exec_feed::ExecFeed>,
    /// Client environment for native commands; `None` inherits the host's.
    pub(super) inherited_env: SharedEnvironment,
    pub(super) diagnostics: Arc<OnceLock<crate::cli_output::Output>>,
    pub(super) spills: Option<crate::spill::SpillStore>,
    pub(super) spool_root: Option<PathBuf>,
    /// Held for the host's lifetime; other hosts sweep only unlocked spools.
    pub(super) _spool_lock: Option<File>,
    pub(super) sessions: Arc<Mutex<HashMap<String, Arc<ProcessSession>>>>,
    pub(super) notices: Arc<WakeCoordinator>,
    pub(super) wake: Arc<OnceLock<Arc<WakeCoordinator>>>,
    pub(super) store: Arc<OnceLock<Store>>,
    pub(super) recovered: Arc<Mutex<std::collections::HashSet<String>>>,
    /// A workspace view keeps the host spool lock and job lifetime alive.
    pub(super) _owner: Option<Arc<ProcessTools>>,
}

pub(super) struct ProcessSession {
    pub(super) store: Option<Store>,
    pub(super) diagnostics: crate::cli_output::Output,
    pub(super) retired: AtomicBool,
    pub(super) finalized: AtomicBool,
    pub(super) owner: String,
    pub(super) handle: String,
    pub(super) invocation_id: String,
    pub(super) command: String,
    pub(super) created: Instant,
    pub(super) stop: CancellationToken,
    stdout: Arc<Mutex<Output>>,
    stderr: Arc<Mutex<Output>>,
    pub(super) read_cursor: Mutex<(u64, u64)>,
    pub(super) state: Mutex<ProcessState>,
    pub(super) changed: Notify,
    pub(super) foreground_changed: Notify,
    pub(super) spool_paths: Vec<PathBuf>,
    pub(super) full_output: Mutex<Option<Value>>,
    pub(super) tree: bubblepaw_process::ProcessTree,
}

#[derive(Default)]
pub(super) struct ProcessState {
    pub(super) status: Option<ProcessStatus>,
    /// Set once a tool result returned the terminal status to the model. Runtime
    /// notes list a finished command only while this is false.
    pub(super) delivered: bool,
    pub(super) backgrounded: bool,
    pub(super) sync_waiting: bool,
    pub(super) background_reason: Option<&'static str>,
    pub(super) notice_queued: bool,
}

#[derive(Clone)]
pub(super) struct ProcessStatus {
    pub(super) exit_code: Option<i32>,
    pub(super) cancelled: bool,
    pub(super) timed_out: bool,
    /// Set only when the shell's exit handler reported a directory change.
    pub(super) note: Option<String>,
}

impl ProcessStatus {
    pub(super) fn name(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.timed_out {
            "timed_out"
        } else {
            "exited"
        }
    }
}

impl ProcessTools {
    pub fn new(workspace: WorkspaceTools) -> Self {
        Self {
            workspace,
            config: Arc::default(),
            inherited_env: Arc::default(),
            diagnostics: Arc::default(),
            spills: None,
            spool_root: None,
            _spool_lock: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            notices: Arc::default(),
            wake: Arc::default(),
            store: Arc::default(),
            recovered: Arc::default(),
            _owner: None,
        }
    }

    /// Rebind file tools while retaining session read grants and spill access.
    pub(crate) fn workspace_for(&self, root: &Path) -> Result<WorkspaceTools> {
        self.workspace.for_workspace(root)
    }

    /// Bind command paths to another workspace while retaining host-wide job
    /// admission, configuration, output storage and completion ownership.
    pub fn for_workspace(self: &Arc<Self>, mut workspace: WorkspaceTools) -> Self {
        workspace.inherit_host_scratch(&self.workspace);
        Self {
            workspace,
            config: self.config.clone(),
            inherited_env: self.inherited_env.clone(),
            diagnostics: self.diagnostics.clone(),
            spills: self.spills.clone(),
            spool_root: self.spool_root.clone(),
            _spool_lock: None,
            sessions: self.sessions.clone(),
            notices: self.notices.clone(),
            wake: self.wake.clone(),
            store: self.store.clone(),
            recovered: self.recovered.clone(),
            _owner: Some(self.clone()),
        }
    }

    /// This constructor is a host startup boundary: old process handles cannot
    /// survive restart, so their disposable spool is swept before registration.
    pub fn with_config(
        workspace: WorkspaceTools,
        config: ExecConfig,
        data_dir: impl AsRef<Path>,
    ) -> Result<Self> {
        fs::create_dir_all(data_dir.as_ref())?;
        let data_dir = fs::canonicalize(data_dir.as_ref())?;
        let scratchpads = workspace.prepare_scratchpads(&data_dir)?;
        scratchpads.sweep_workspace()?;
        let jobs = data_dir.join("jobs");
        if let Ok(metadata) = fs::symlink_metadata(&jobs) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "jobs spool must not be a symlink"
            );
            ensure!(metadata.is_dir(), "jobs spool must be a directory");
        }
        fs::create_dir_all(&jobs)?;
        // Each host owns one locked spool directory, so several hosts can share
        // a data directory without deleting each other's live output. A new
        // spool has no lock until it is created, so sweeping and creating hold
        // the spool-wide lock; otherwise a concurrent sweep removes it first.
        let sweep = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(jobs.join(SWEEP_LOCK))?;
        fs2::FileExt::lock_exclusive(&sweep)
            .map_err(|error| anyhow!("Locking jobs spool sweep: {error}"))?;
        sweep_spools(&jobs);
        let spool_root = jobs.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&spool_root)?;
        let lock = File::create(spool_root.join(".lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|error| anyhow!("Locking jobs spool: {error}"))?;
        drop(sweep);
        let mut processes = Self::new(workspace);
        processes.apply_config(config);
        processes.spills = Some(crate::spill::SpillStore::new(&data_dir)?);
        processes.spool_root = Some(spool_root);
        processes._spool_lock = Some(lock);
        Ok(processes)
    }

    /// Apply settings to future exec calls. Admitted jobs retain their own
    /// foreground deadline, hard timeout and output spool budget.
    pub fn apply_config(&self, config: ExecConfig) {
        self.config.set(config);
    }

    /// Read the host's published exec section from now on; workspace views share it.
    pub fn follow(&self, section: tokio::sync::watch::Receiver<Arc<ExecConfig>>) {
        self.config.follow(section);
    }

    /// Start native commands launched from now on with exactly this environment,
    /// as a standalone run from the invoking client would see it. `None` restores
    /// inheritance from the host process. Workspace views share the setting.
    pub fn set_inherited_env(&self, env: Option<Vec<(String, String)>>) {
        *self.inherited_env.write().expect("inherited env lock") = env;
    }

    pub fn set_diagnostics(&self, output: crate::cli_output::Output) {
        let _ = self.diagnostics.set(output);
    }

    pub fn set_skill_read_roots(&self, session: &str, roots: Vec<PathBuf>) -> Result<()> {
        self.workspace.set_skill_read_roots(session, roots)
    }

    /// Attach the host's shared completion inbox before admitting jobs.
    pub fn set_wake(&self, wake: Arc<WakeCoordinator>) {
        self.try_set_wake(wake)
            .expect("process host uses another wake coordinator");
    }

    pub fn try_set_wake(&self, wake: Arc<WakeCoordinator>) -> Result<()> {
        let existing = self.wake.get_or_init(|| wake.clone());
        ensure!(
            Arc::ptr_eq(existing, &wake),
            "process host uses another wake coordinator"
        );
        Ok(())
    }

    /// Preserve known terminal completion metadata for next-turn recovery.
    /// Restoration never executes a command or proactively wakes a session.
    pub fn set_store(&self, store: Store) {
        let _ = self.store.set(store);
    }

    pub fn wake_coordinator(&self) -> Arc<WakeCoordinator> {
        self.wake.get().unwrap_or(&self.notices).clone()
    }

    pub fn register(self: &Arc<Self>, registry: &mut ToolRegistry, store: &Store) -> Result<()> {
        self.set_store(store.clone());
        self.register_without_store(registry)
    }

    pub fn register_wait(self: &Arc<Self>, registry: &mut ToolRegistry) -> Result<()> {
        registry.register_host(Arc::new(ProcessTool {
            processes: self.clone(),
            name: "wait",
        }))?;
        Ok(())
    }

    pub(super) fn session(&self, handle: &str, owner: &str) -> Result<Arc<ProcessSession>> {
        let id = uuid::Uuid::parse_str(handle.strip_prefix("process:").unwrap_or(handle))
            .map_err(|_| {
                Refusal::invalid("unsupported handle; expected process:<uuid> or a bare uuid")
            })?
            .to_string();
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow!("process registry poisoned"))?;
        let session = sessions
            .get(&id)
            .ok_or_else(|| Refusal::not_found("unknown or expired process"))?;
        ensure!(
            session.owner == owner,
            Refusal::not_found("process belongs to another conversation")
        );
        Ok(session.clone())
    }
}

impl Drop for ProcessTools {
    fn drop(&mut self) {
        if self._owner.is_some() {
            return;
        }
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                session.retired.store(true, Ordering::Release);
                session.tree.kill();
                session.stop.cancel();
                remove_spool(session);
            }
        }
    }
}
