use anyhow::{Context, Result, anyhow, ensure};
use bubblepaw_core::Store;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use super::git::canonical;
use super::{BINDINGS_DIR, BRANCH_PREFIX, WorktreeInfo};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MirrorState {
    /// The worktree exists and belongs to this binding.
    Active,
    /// Cleanup removed the worktree; only `restore` may recreate it.
    Removed,
}

/// Out-of-tree copy of a binding. Only `state` changes after it is written.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Mirror {
    pub(super) session_id: String,
    pub(super) path: PathBuf,
    pub(super) branch: String,
    pub(super) parent_workspace: PathBuf,
    pub(super) state: MirrorState,
}

pub(super) fn info_of(mirror: &Mirror) -> WorktreeInfo {
    WorktreeInfo {
        path: mirror.path.clone(),
        branch: mirror.branch.clone(),
        parent_workspace: mirror.parent_workspace.clone(),
    }
}

pub(super) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "session id {id:?} cannot name a worktree"
    );
    Ok(())
}

pub(super) fn branch_name(session: &str) -> String {
    format!("{BRANCH_PREFIX}{session}")
}

/// Rejects a mirror that does not describe this session's managed location.
pub(super) fn validate_mirror(data_dir: &Path, session: &str, mirror: &Mirror) -> Result<()> {
    validate_id(session)?;
    ensure!(
        mirror.session_id == session,
        "binding mirror names session {} instead of {session}",
        mirror.session_id
    );
    ensure!(
        mirror.branch == branch_name(session),
        "binding branch {} does not belong to session {session}",
        mirror.branch
    );
    let root = worktrees_root(data_dir);
    ensure!(
        !is_link(&root) && canonical(&root)? == root,
        "managed worktree directory {} is a symbolic link or resolves elsewhere",
        root.display()
    );
    let expected = root.join(session);
    ensure!(
        mirror.path == expected,
        "binding path {} is not the managed location {}",
        mirror.path.display(),
        expected.display()
    );
    if occupied(&mirror.path) {
        ensure!(
            !is_link(&mirror.path) && canonical(&mirror.path)? == expected,
            "worktree path {} is a symbolic link or resolves outside the managed location; refusing to touch it",
            mirror.path.display()
        );
    }
    Ok(())
}

/// Canonical data directory, so stored paths and the containment checks agree.
pub(super) fn data_dir_of(store: &Store) -> Result<PathBuf> {
    let data_dir = store
        .data_dir()
        .ok_or_else(|| anyhow!("child worktrees need a store with a data directory"))?;
    canonical(data_dir)
}

pub(super) fn worktrees_root(data_dir: &Path) -> PathBuf {
    data_dir.join("worktrees")
}

pub(super) fn bindings_dir(data_dir: &Path) -> PathBuf {
    worktrees_root(data_dir).join(BINDINGS_DIR)
}

pub(super) fn mirror_file(data_dir: &Path, session: &str) -> PathBuf {
    bindings_dir(data_dir).join(format!("{session}.json"))
}

pub(super) fn occupied(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

pub(super) fn is_link(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
}

pub(super) fn read_mirror(data_dir: &Path, session: &str) -> Result<Option<Mirror>> {
    validate_id(session)?;
    let file = mirror_file(data_dir, session);
    if !occupied(&file) {
        return Ok(None);
    }
    ensure!(
        !is_link(&file),
        "binding mirror {} is a symbolic link",
        file.display()
    );
    let bytes = fs::read(&file)
        .with_context(|| format!("could not read binding mirror {}", file.display()))?;
    let mirror = serde_json::from_slice(&bytes)
        .with_context(|| format!("binding mirror {} is unreadable", file.display()))?;
    Ok(Some(mirror))
}

/// Every well-formed mirror file name in the bindings directory, with its parse result.
pub(super) fn read_mirror_files(data_dir: &Path) -> Result<Vec<(String, Result<Mirror>)>> {
    let dir = bindings_dir(data_dir);
    if !occupied(&dir) {
        return Ok(Vec::new());
    }
    ensure!(
        !is_link(&dir),
        "binding directory {} is a symbolic link",
        dir.display()
    );
    let mut found = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let name = entry?.file_name();
        let Some(session) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if validate_id(session).is_err() {
            continue;
        }
        let mirror = read_mirror(data_dir, session)
            .and_then(|found| found.ok_or_else(|| anyhow!("binding mirror {session} disappeared")));
        found.push((session.to_owned(), mirror));
    }
    Ok(found)
}

/// Writes the mirror through a temporary file and a rename, so readers see the
/// old or the new contents, never a partial file.
pub(super) fn write_mirror(
    data_dir: &Path,
    session: &str,
    info: &WorktreeInfo,
    state: MirrorState,
) -> Result<()> {
    validate_id(session)?;
    let dir = bindings_dir(data_dir);
    ensure!(
        !is_link(&dir),
        "binding directory {} is a symbolic link",
        dir.display()
    );
    fs::create_dir_all(&dir)?;
    let mirror = Mirror {
        session_id: session.to_owned(),
        path: info.path.clone(),
        branch: info.branch.clone(),
        parent_workspace: info.parent_workspace.clone(),
        state,
    };
    let bytes = serde_json::to_vec_pretty(&mirror)?;
    let target = mirror_file(data_dir, session);
    let temp = dir.join(format!(".{session}.{}.tmp", uuid::Uuid::new_v4()));
    if let Err(error) = write_atomic(&temp, &target, &bytes) {
        let _ = fs::remove_file(&temp);
        return Err(error)
            .with_context(|| format!("could not write binding mirror {}", target.display()));
    }
    Ok(())
}

fn write_atomic(temp: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().create_new(true).write(true).open(temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, target)
}

pub(super) fn remove_mirror(data_dir: &Path, session: &str) -> Result<()> {
    validate_id(session)?;
    match fs::remove_file(mirror_file(data_dir, session)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
