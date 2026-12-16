use super::output::Output;
use super::{ProcessSession, ProcessState, ProcessStatus, ProcessTools, reminder_notices};
use crate::wake::WakeCoordinator;
use anyhow::Result;
use serde_json::json;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
};

/// Serializes spool sweeps with spool creation; kept by every sweep.
pub(super) const SWEEP_LOCK: &str = ".sweep.lock";

impl ProcessTools {
    pub(super) fn outputs(
        &self,
        owner: &str,
        id: &str,
        max_output_bytes: usize,
    ) -> Result<(Output, Output, Vec<PathBuf>)> {
        let Some(root) = &self.spool_root else {
            return Ok((Output::default(), Output::default(), Vec::new()));
        };
        let directory = spool_directory(root, owner);
        fs::create_dir_all(&directory)?;
        let budget = Arc::new(Mutex::new(max_output_bytes));
        let paths = vec![
            directory.join(format!("{id}.out")),
            directory.join(format!("{id}.err")),
        ];
        let open = |path: &Path| {
            fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(path)
        };
        let stdout = open(&paths[0])?;
        let stderr = match open(&paths[1]) {
            Ok(file) => file,
            Err(error) => {
                drop(stdout);
                let _ = fs::remove_file(&paths[0]);
                return Err(error.into());
            }
        };
        Ok((
            Output {
                spool: Some(stdout),
                spool_budget: Some(budget.clone()),
                ..Output::default()
            },
            Output {
                spool: Some(stderr),
                spool_budget: Some(budget),
                ..Output::default()
            },
            paths,
        ))
    }
}

/// Best-effort startup sweep: removes spool directories whose host is gone
/// (their lock can be taken) and stray files from older layouts.
pub(super) fn sweep_spools(jobs: &Path) {
    let Ok(entries) = fs::read_dir(jobs) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == SWEEP_LOCK {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || kind.is_symlink() {
            let _ = fs::remove_file(&path);
            continue;
        }
        let stale = match File::options().write(true).open(path.join(".lock")) {
            Ok(lock) => {
                let free = fs2::FileExt::try_lock_exclusive(&lock).is_ok();
                drop(lock);
                free
            }
            Err(_) => true,
        };
        if stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

pub(super) fn prepare_notice(state: &mut ProcessState) -> Option<ProcessStatus> {
    if !state.backgrounded || state.notice_queued {
        return None;
    }
    let status = state.status.clone()?;
    state.notice_queued = true;
    Some(status)
}

// Never acquire the inbox or Store while holding a process-state lock.
// Explicit wait release takes process state, while idle wake admission takes
// the inbox before Harness admission. Publish after releasing process state.
pub(super) fn publish_notice(
    session: &ProcessSession,
    handle: &str,
    status: &ProcessStatus,
    notices: &WakeCoordinator,
) {
    let stdout = session
        .stdout
        .lock()
        .map(|output| output.total)
        .unwrap_or(0);
    let stderr = session
        .stderr
        .lock()
        .map(|output| output.total)
        .unwrap_or(0);
    let text = format!(
        "Job {handle} {} (exit code {}); stdout {stdout} bytes, stderr {stderr} bytes.",
        status.name(),
        status
            .exit_code
            .map_or_else(|| "none".into(), |code| code.to_string())
    );
    if let Some(store) = &session.store {
        let metadata = json!({"handle": handle, "notice": text}).to_string();
        if let Err(error) = store.store_attachment(
            &session.owner,
            &format!("bubblepaw-process-notice-v1:{handle}"),
            &metadata,
            b"",
        ) {
            // A retired session is being deleted or shut down. Deleting its
            // conversation first makes the insert fail on the owner key, and
            // nobody is left to read the notice. Every other failure is real.
            // The write is still attempted first so a live session never loses it.
            if !session.retired.load(Ordering::Acquire) {
                let _ = session.diagnostics.stderr(format!(
                    "Could not persist known process completion notice: {error}\n"
                ));
            }
        }
    }
    notices.publish_reminder_if(
        &session.owner,
        handle,
        reminder_notices::process_completion(handle, text),
        || !session.retired.load(Ordering::Acquire),
    );
}

pub(super) fn remove_spool(session: &ProcessSession) {
    if let Ok(mut output) = session.stdout.lock() {
        output.remove_spool();
    }
    if let Ok(mut output) = session.stderr.lock() {
        output.remove_spool();
    }
    for path in &session.spool_paths {
        let _ = fs::remove_file(path);
    }
    if let Some(directory) = session.spool_paths.first().and_then(|path| path.parent()) {
        let _ = fs::remove_dir(directory);
    }
}

/// Each conversation's spool directory. The owner id is kept when it is plain,
/// otherwise hex-encoded.
pub(super) fn spool_directory(root: &Path, owner: &str) -> PathBuf {
    let owner = if !owner.is_empty()
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        owner.to_owned()
    } else {
        format!(
            "encoded-{}",
            owner
                .bytes()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    };
    root.join(owner)
}
