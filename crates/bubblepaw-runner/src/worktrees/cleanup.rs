use anyhow::{Result, bail, ensure};
use bubblepaw_core::Store;
use std::path::{Path, PathBuf};

use super::git::{git, git_test, listed_worktrees, same_path, utf8};
use super::mirror::{
    Mirror, MirrorState, branch_name, data_dir_of, info_of, occupied, read_mirror_files,
    validate_mirror, write_mirror,
};
use super::{CleanupReport, CleanupStatus, WorktreeInfo, admission_guard};

/// Cleans every inactive session with a binding, deepest first. Archived and
/// deleted sessions are judged from their mirrors and the catalog only. Mirrors
/// already marked removed stay quiet, so repeated calls report only live problems.
pub fn cleanup_inactive(store: &Store) -> Result<Vec<CleanupReport>> {
    let _guard = admission_guard()?;
    cleanup_inactive_locked(store)
}

fn cleanup_inactive_locked(store: &Store) -> Result<Vec<CleanupReport>> {
    if store.data_dir().is_none() {
        return Ok(Vec::new());
    }
    let data_dir = data_dir_of(store)?;
    let mut reports = Vec::new();
    let mut mirrors = Vec::new();
    for (session, parsed) in read_mirror_files(&data_dir)? {
        match parsed {
            Ok(mirror) => mirrors.push((session, mirror)),
            Err(error) => reports.push(failed(
                &session,
                PathBuf::new(),
                String::new(),
                format!("binding mirror rejected: {error:#}"),
            )),
        }
    }

    let mut candidates = Vec::new();
    for (session, mirror) in &mirrors {
        if mirror.state == MirrorState::Removed || store.active_session_metadata(session)?.is_some()
        {
            continue;
        }
        candidates.push((session.clone(), mirror.clone()));
    }
    candidates.sort_by_key(|(_, mirror)| std::cmp::Reverse(depth(mirror, &mirrors)));

    for (session, mirror) in &candidates {
        if store.active_session_metadata(session)?.is_some() {
            continue;
        }
        match validate_mirror(&data_dir, session, mirror) {
            Ok(()) => reports.push(cleanup_one(&data_dir, session, &info_of(mirror))),
            Err(error) => reports.push(failed(
                session,
                mirror.path.clone(),
                mirror.branch.clone(),
                format!("binding rejected, nothing removed: {error:#}"),
            )),
        }
    }
    Ok(reports)
}

/// Archives the whole chat tree containing `session` (the store archives the root
/// even when given a child), then cleans inactive worktrees. Cleanup runs only
/// after a successful archive: a busy or already-archived tree may still be live,
/// and the store's catalog is the only proof that a session is inactive.
pub fn archive_chat(store: &Store, session: &str) -> Result<(bool, Vec<CleanupReport>)> {
    let _guard = admission_guard()?;
    let archived = store.archive_chat(session)?;
    let reports = if archived {
        cleanup_inactive_locked(store)?
    } else {
        Vec::new()
    };
    Ok((archived, reports))
}

/// Deletes the session in SQLite first. If that fails, the worktree is untouched.
pub fn delete_session(store: &Store, session: &str) -> Result<Vec<CleanupReport>> {
    let _guard = admission_guard()?;
    store.delete_session(session)?;
    cleanup_inactive_locked(store)
}

// Fixture-only removal exercises git checks against active session attachments.
// Production cleanup uses inactive catalog entries via archive/delete instead.
#[cfg(test)]
pub(super) fn cleanup_subtree(store: &Store, session: &str) -> Result<Vec<CleanupReport>> {
    let _guard = admission_guard()?;
    let data_dir = data_dir_of(store)?;
    let sessions = store.list_sessions()?;
    let mut children: std::collections::HashMap<&str, Vec<&str>> = Default::default();
    for candidate in &sessions {
        if let Some(parent) = &candidate.parent_session_id {
            children
                .entry(parent.as_str())
                .or_default()
                .push(candidate.id.as_str());
        }
    }

    let mut subtree = Vec::new();
    let mut pending = vec![(session.to_owned(), 0_usize)];
    let mut seen = std::collections::HashSet::new();
    while let Some((id, depth)) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        for child in children.get(id.as_str()).into_iter().flatten() {
            pending.push(((*child).to_owned(), depth + 1));
        }
        subtree.push((depth, id));
    }
    subtree.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));

    let mut reports = Vec::new();
    for (_, id) in &subtree {
        match super::get(store, id) {
            Ok(Some(info)) => reports.push(cleanup_one(&data_dir, id, &info)),
            Ok(None) => {}
            Err(error) => reports.push(failed(
                id,
                PathBuf::new(),
                String::new(),
                format!("binding is unreadable: {error:#}"),
            )),
        }
    }
    Ok(reports)
}

fn cleanup_one(data_dir: &Path, session: &str, info: &WorktreeInfo) -> CleanupReport {
    let (status, note) = match remove_checked(data_dir, session, info) {
        Ok(outcome) => outcome,
        Err(error) => (CleanupStatus::Failed, format!("{error:#}")),
    };
    CleanupReport {
        session_id: session.to_owned(),
        path: info.path.clone(),
        branch: info.branch.clone(),
        status,
        note,
    }
}

fn remove_checked(
    data_dir: &Path,
    session: &str,
    info: &WorktreeInfo,
) -> Result<(CleanupStatus, String)> {
    let name = info
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    ensure!(
        info.branch == branch_name(name),
        "binding branch {} does not match worktree path {}; retained",
        info.branch,
        info.path.display()
    );
    let parent = info.parent_workspace.as_path();
    if !parent.is_dir() {
        return Ok((
            CleanupStatus::Missing,
            format!(
                "parent workspace {} is missing or moved; worktree and branch {} retained",
                parent.display(),
                info.branch
            ),
        ));
    }
    if !occupied(&info.path) {
        return Ok((
            CleanupStatus::Missing,
            format!(
                "worktree {} is missing or moved; binding and branch {} retained; check git worktree list before pruning",
                info.path.display(),
                info.branch
            ),
        ));
    }

    let full_branch = format!("refs/heads/{}", info.branch);
    ensure!(
        !same_path(parent, &info.path),
        "refusing to clean the parent workspace itself"
    );
    let listed = listed_worktrees(parent)?;
    let Some(entry) = listed
        .iter()
        .find(|entry| same_path(&entry.path, &info.path))
    else {
        bail!(
            "{} is not a worktree of {}; retained",
            info.path.display(),
            parent.display()
        );
    };
    ensure!(
        entry.branch.as_deref() == Some(full_branch.as_str()),
        "worktree {} is not on branch {}; retained",
        info.path.display(),
        info.branch
    );

    let mut kept = Vec::new();
    if false && !git(
        &info.path,
        &[
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ],
    )?
    .trim()
    .is_empty()
    {
        kept.push("uncommitted, untracked or ignored files");
    }
    if !git_test(
        parent,
        &["merge-base", "--is-ancestor", full_branch.as_str(), "HEAD"],
    )? {
        kept.push("commits that are not in the parent HEAD");
    }
    if !kept.is_empty() {
        return Ok((
            CleanupStatus::Retained,
            format!(
                "kept worktree {} and branch {}: {}",
                info.path.display(),
                info.branch,
                kept.join("; ")
            ),
        ));
    }

    // Keep the source workspace required by any retained or active descendant.
    for (child, mirror) in read_mirror_files(data_dir)? {
        let mirror = mirror?;
        if child != session && mirror.parent_workspace == info.path && occupied(&mirror.path) {
            return Ok((
                CleanupStatus::Retained,
                format!(
                    "kept worktree {} and branch {}: child {child} still depends on this workspace",
                    info.path.display(),
                    info.branch,
                ),
            ));
        }
    }
    git(parent, &["worktree", "remove", utf8(&info.path)?])?;
    // Record the removal before the branch step, so a later failure still leaves
    // the worktree restorable rather than reported as missing.
    let recorded = write_mirror(data_dir, session, info, MirrorState::Removed);
    let branch = git(parent, &["branch", "-d", info.branch.as_str()]);
    let mut problems = Vec::new();
    if let Err(error) = &recorded {
        problems.push(format!("binding mirror not updated: {error:#}"));
    }
    if let Err(error) = &branch {
        problems.push(format!("branch kept: {error:#}"));
    }
    if problems.is_empty() {
        return Ok((
            CleanupStatus::Removed,
            format!(
                "removed worktree {} and branch {}; restore recreates it from the mirror",
                info.path.display(),
                info.branch
            ),
        ));
    }
    Ok((
        CleanupStatus::Retained,
        format!(
            "removed worktree {} but {}",
            info.path.display(),
            problems.join("; ")
        ),
    ))
}

fn failed(session: &str, path: PathBuf, branch: String, note: String) -> CleanupReport {
    CleanupReport {
        session_id: session.to_owned(),
        path,
        branch,
        status: CleanupStatus::Failed,
        note,
    }
}

/// Number of parent-workspace links before a mirror reaches a non-worktree
/// parent. Children always have a larger depth than the worktree they start from.
fn depth(mirror: &Mirror, mirrors: &[(String, Mirror)]) -> usize {
    let mut depth = 0;
    let mut parent = mirror.parent_workspace.as_path();
    while let Some((_, outer)) = mirrors
        .iter()
        .find(|(_, outer)| same_path(&outer.path, parent))
    {
        depth += 1;
        if depth > mirrors.len() {
            break;
        }
        parent = outer.parent_workspace.as_path();
    }
    depth
}
