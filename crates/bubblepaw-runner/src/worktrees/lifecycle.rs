use anyhow::{Context, Result, bail, ensure};
use bubblepaw_core::Store;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use super::git::{canonical, git, git_test, listed_worktrees, same_path, utf8};
use super::mirror::{
    MirrorState, branch_name, data_dir_of, info_of, occupied, read_mirror, remove_mirror,
    validate_id, validate_mirror, worktrees_root, write_mirror,
};
use super::{ATTACHMENT, WorktreeInfo, admission_guard, get};

/// Creates the child's worktree and binds it to the child session.
pub fn create(
    store: &Store,
    parent_workspace: &Path,
    child_session_id: &str,
) -> Result<WorktreeInfo> {
    let _guard = admission_guard()?;
    create_in_admission(store, parent_workspace, child_session_id)
}

pub(crate) fn create_in_admission(
    store: &Store,
    parent_workspace: &Path,
    child_session_id: &str,
) -> Result<WorktreeInfo> {
    validate_id(child_session_id)?;
    let data_dir = data_dir_of(store)?;
    if let Some(existing) = get(store, child_session_id)? {
        bail!(
            "session {child_session_id} already has a worktree at {}; use get to inspect it",
            existing.path.display()
        );
    }
    ensure!(
        !occupied(&super::mirror::mirror_file(&data_dir, child_session_id)),
        "a binding mirror already exists for session {child_session_id}; inspect it before creating"
    );
    let parent = canonical(parent_workspace).with_context(|| {
        format!(
            "parent workspace {} is not accessible",
            parent_workspace.display()
        )
    })?;
    let repository = git(&parent, &["rev-parse", "--show-toplevel"]).with_context(|| {
        format!(
            "parent workspace {} is not a git repository; child worktrees need git",
            parent.display()
        )
    })?;
    ensure!(
        !data_dir.starts_with(canonical(Path::new(repository.trim()))?),
        "child worktrees require a BubblePaw data directory outside the parent repository"
    );
    ensure!(
        git_test(
            &parent,
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
        )?,
        "parent repository {} has no commits; commit before starting a child worktree",
        parent.display()
    );

    let branch = branch_name(child_session_id);
    let root = worktrees_root(&data_dir);
    let path = root.join(child_session_id);
    ensure!(
        !occupied(&path),
        "worktree path {} already exists; move it aside first",
        path.display()
    );
    let full_branch = format!("refs/heads/{branch}");
    ensure!(
        !git_test(
            &parent,
            &["rev-parse", "--verify", "--quiet", full_branch.as_str()]
        )?,
        "branch {branch} already exists in {}",
        parent.display()
    );
    let info = WorktreeInfo {
        path,
        branch,
        parent_workspace: parent.clone(),
    };
    let metadata = serde_json::to_string(&info)?;
    fs::create_dir_all(&root).with_context(|| format!("could not create {}", root.display()))?;

    git(
        &parent,
        &[
            "worktree",
            "add",
            "-b",
            info.branch.as_str(),
            utf8(&info.path)?,
            "HEAD",
        ],
    )
    .context("git could not create the child worktree")?;

    if let Err(error) = write_mirror(&data_dir, child_session_id, &info, MirrorState::Active) {
        return Err(abandon(&parent, &data_dir, child_session_id, &info, error));
    }
    if let Err(save_error) = store.store_attachment(child_session_id, ATTACHMENT, &metadata, b"") {
        settle_failed_save(
            store,
            &data_dir,
            child_session_id,
            &parent,
            &info,
            save_error,
        )?;
    }
    Ok(info)
}

/// Recreates a worktree that `cleanup` removed, for an explicit send. The session
/// is opened first, which restores an archived chat as any send does. The saved
/// branch is reused when it still exists; otherwise `bp/<session>` is created from
/// the nearest ancestor worktree's HEAD, or from the original parent workspace.
/// Missing paths that cleanup did not remove are refused.
pub fn restore(store: &Store, session: &str) -> Result<()> {
    let _guard = admission_guard()?;
    restore_in_admission(store, session)
}

pub(crate) fn restore_in_admission(store: &Store, session: &str) -> Result<()> {
    validate_id(session)?;
    if store.data_dir().is_none() {
        return Ok(());
    }
    let data_dir = data_dir_of(store)?;
    store.session(session)?;
    ensure!(
        store.active_session_metadata(session)?.is_some(),
        "session {session} is still archived; restore its chat before restoring its worktree"
    );
    let Some(mirror) = read_mirror(&data_dir, session)? else {
        // A child with worktree:false still depends on its nearest isolated
        // ancestor, whose clean worktree may have been removed on archive.
        let mut current = store.session(session)?.parent_session_id;
        let mut seen = HashSet::new();
        while let Some(ancestor) = current {
            ensure!(
                seen.insert(ancestor.clone()),
                "session ancestry contains a cycle"
            );
            if read_mirror(&data_dir, &ancestor)?.is_some() {
                return restore_in_admission(store, &ancestor);
            }
            current = store.session(&ancestor)?.parent_session_id;
        }
        return Ok(());
    };
    validate_mirror(&data_dir, session, &mirror)?;
    let info = info_of(&mirror);
    if let Some(bound) = get(store, session)? {
        ensure!(
            bound == info,
            "attachment and binding mirror disagree for session {session}; refusing to restore"
        );
    }
    if mirror.state == MirrorState::Active {
        ensure!(
            occupied(&info.path),
            "worktree {} is missing but was not removed by cleanup; refusing to recreate it",
            info.path.display()
        );
        return Ok(());
    }
    if occupied(&info.path) {
        // A previous restore created the worktree but did not record it.
        ensure!(
            bound_worktree_listed(&info)?,
            "{} exists but is not the bound worktree; refusing to adopt it",
            info.path.display()
        );
        return write_mirror(&data_dir, session, &info, MirrorState::Active);
    }

    let repo = restore_repo(store, &data_dir, session, &info)?;
    ensure!(
        repo.is_dir(),
        "parent repository {} is missing; cannot recreate {}",
        repo.display(),
        info.path.display()
    );
    let path = utf8(&info.path)?;
    let full_branch = format!("refs/heads/{}", info.branch);
    if git_test(
        &repo,
        &["rev-parse", "--verify", "--quiet", full_branch.as_str()],
    )? {
        git(&repo, &["worktree", "add", path, info.branch.as_str()])?;
    } else {
        git(
            &repo,
            &["worktree", "add", "-b", info.branch.as_str(), path, "HEAD"],
        )?;
    }
    write_mirror(&data_dir, session, &info, MirrorState::Active)
}

/// Decides what a failed attachment save means. Only a provably absent binding
/// rolls the new worktree back; anything uncertain leaves it for manual review.
fn settle_failed_save(
    store: &Store,
    data_dir: &Path,
    session: &str,
    parent: &Path,
    info: &WorktreeInfo,
    save_error: anyhow::Error,
) -> Result<()> {
    match get(store, session) {
        Ok(Some(saved)) if saved == *info => Ok(()),
        Ok(Some(saved)) => Err(save_error.context(format!(
            "session {session} gained another binding at {} meanwhile; the new worktree at {} and branch {} are left in place",
            saved.path.display(),
            info.path.display(),
            info.branch
        ))),
        Ok(None) => Err(abandon(
            parent,
            data_dir,
            session,
            info,
            save_error.context("could not save the worktree binding"),
        )),
        Err(read_error) => Err(save_error.context(format!(
            "could not save the worktree binding and could not confirm it ({read_error:#}); worktree {} and branch {} are left in place",
            info.path.display(),
            info.branch
        ))),
    }
}

/// Undoes a create that never became a usable binding. Both steps are
/// non-forcing, so git still refuses if anything changed in the meantime.
fn abandon(
    parent: &Path,
    data_dir: &Path,
    session: &str,
    info: &WorktreeInfo,
    error: anyhow::Error,
) -> anyhow::Error {
    match rollback(parent, info).and_then(|()| remove_mirror(data_dir, session)) {
        Ok(()) => error.context("the new worktree was removed"),
        Err(undo) => error.context(format!(
            "removing the new worktree failed ({undo:#}); remove {}, branch {} and its binding mirror by hand",
            info.path.display(),
            info.branch
        )),
    }
}

fn rollback(parent: &Path, info: &WorktreeInfo) -> Result<()> {
    git(parent, &["worktree", "remove", utf8(&info.path)?])?;
    git(parent, &["branch", "-d", info.branch.as_str()])?;
    Ok(())
}

/// Ancestor worktree to recreate from: the nearest ancestor with a binding, after
/// that binding has been restored, else the original parent workspace.
fn restore_repo(
    store: &Store,
    data_dir: &Path,
    session: &str,
    info: &WorktreeInfo,
) -> Result<PathBuf> {
    let mut seen = HashSet::new();
    let mut current = store.session(session)?.parent_session_id;
    while let Some(ancestor) = current.take() {
        ensure!(
            seen.insert(ancestor.clone()),
            "session ancestry of {session} contains a cycle"
        );
        match read_mirror(data_dir, &ancestor)? {
            Some(ancestor_mirror) => {
                restore_in_admission(store, &ancestor)?;
                return Ok(ancestor_mirror.path);
            }
            None => current = store.session(&ancestor)?.parent_session_id,
        }
    }
    Ok(info.parent_workspace.clone())
}

fn bound_worktree_listed(info: &WorktreeInfo) -> Result<bool> {
    let full_branch = format!("refs/heads/{}", info.branch);
    Ok(listed_worktrees(&info.parent_workspace)?
        .iter()
        .any(|entry| {
            same_path(&entry.path, &info.path)
                && entry.branch.as_deref() == Some(full_branch.as_str())
        }))
}
