//! Opt-in git worktrees for child sessions. A child gets `bp/<child-id>` checked
//! out under the store's data directory, created from the parent workspace's
//! current HEAD. Git runs with argument vectors only; no shell is involved.
//! Uncommitted parent changes are not copied.
//!
//! The session attachment is the authority for active lookups. A small mirror
//! under `worktrees/.bindings/<session>.json` lets cleanup run for archived or
//! deleted sessions without opening their SQLite files, which would restore them.
use anyhow::{Context, Result, anyhow, ensure};
use bubblepaw_core::Store;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

mod cleanup;
mod git;
mod lifecycle;
mod mirror;
#[cfg(test)]
mod tests;

pub use cleanup::{archive_chat, cleanup_inactive, delete_session};
use git::plain;
pub use lifecycle::{create, restore};
pub(crate) use lifecycle::{create_in_admission, restore_in_admission};

const ATTACHMENT: &str = "bubblepaw-worktree-v1";
const BRANCH_PREFIX: &str = "bp/";
const BINDINGS_DIR: &str = ".bindings";

// Filesystem mutations and run admission share this short boundary; child runs
// remain concurrent. Cleanup must not remove a checkout between restore/start.
static ADMISSION: Mutex<()> = Mutex::new(());
pub(crate) fn admission_guard() -> Result<MutexGuard<'static, ()>> {
    ADMISSION
        .lock()
        .map_err(|_| anyhow!("worktree admission lock poisoned"))
}

/// The immutable binding of one child session to its worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub parent_workspace: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Removed,
    Retained,
    Missing,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub session_id: String,
    pub path: PathBuf,
    pub branch: String,
    pub status: CleanupStatus,
    pub note: String,
}

/// Returns this session's own binding, without walking ancestors.
pub fn get(store: &Store, session: &str) -> Result<Option<WorktreeInfo>> {
    match store.attachment(session, ATTACHMENT)? {
        None => Ok(None),
        Some((metadata, _)) => Ok(Some(serde_json::from_str(&metadata).with_context(
            || format!("worktree binding of session {session} is unreadable"),
        )?)),
    }
}

/// The nearest worktree along the catalog parent chain, or `fallback` when no
/// ancestor (including the session itself) has one. A bound path that has gone
/// missing is an error, never a silent fallback to the parent workspace.
/// Reads attachments, so call it only for active sessions.
/// Worktree inheritance follows logical ancestry, including old cross-file
/// forks. The core separately protects the physical root chat's workspace;
/// an inherited explicit worktree is its additional execution workspace.
pub fn workspace(store: &Store, session: &str, fallback: &Path) -> Result<PathBuf> {
    let mut seen = HashSet::new();
    let mut current = session.to_owned();
    loop {
        ensure!(
            seen.insert(current.clone()),
            "session ancestry of {session} contains a cycle"
        );
        if let Some(info) = get(store, &current)? {
            ensure!(
                info.path.join(".git").exists(),
                "worktree of session {current} is missing or moved to {}; restore it before running tools",
                info.path.display()
            );
            return Ok(info.path);
        }
        match store.session(&current)?.parent_session_id {
            Some(parent) => current = parent,
            None => {
                return Ok(store
                    .session_workspace(session)?
                    .map_or_else(|| fallback.to_path_buf(), |path| plain(&path)));
            }
        }
    }
}
