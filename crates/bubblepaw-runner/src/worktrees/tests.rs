use std::fs;

use anyhow::Context;
use bubblepaw_core::Session;
use tempfile::TempDir;

use super::cleanup::cleanup_subtree;
use super::git::{canonical, git, git_test};
use super::mirror::{Mirror, MirrorState, data_dir_of, mirror_file, read_mirror};
use super::*;

fn store() -> Result<(TempDir, Store)> {
    let data = tempfile::tempdir()?;
    let store = Store::open_data_dir(data.path())?;
    Ok((data, store))
}

fn commit(dir: &Path, message: &str) -> Result<()> {
    git(dir, &["add", "-A"])?;
    git(
        dir,
        &[
            "-c",
            "user.name=BubblePaw Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ],
    )?;
    Ok(())
}

/// A throwaway repository with one commit that ignores `*.log`.
fn repo_with_commit() -> Result<TempDir> {
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init", "-q"])?;
    fs::write(repo.path().join(".gitignore"), "*.log\n")?;
    fs::write(repo.path().join("README.md"), "parent\n")?;
    commit(repo.path(), "initial")?;
    Ok(repo)
}

fn head(dir: &Path) -> Result<String> {
    Ok(git(dir, &["rev-parse", "HEAD"])?.trim().to_owned())
}

fn branch_exists(repo: &Path, branch: &str) -> Result<bool> {
    let full = format!("refs/heads/{branch}");
    git_test(repo, &["rev-parse", "--verify", "--quiet", full.as_str()])
}

fn mirror_of(store: &Store, session: &str) -> Result<Mirror> {
    read_mirror(&data_dir_of(store)?, session)?.context("no binding mirror")
}

fn child_of(store: &Store, parent: &str) -> Result<Session> {
    subchat(store, "child", parent)
}

fn subchat(store: &Store, title: &str, parent: &str) -> Result<Session> {
    store.create_session_with_parent(title, Default::default(), Some(parent))
}

#[test]
fn create_binds_branch_from_parent_head_and_skips_uncommitted_parent_changes() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    fs::write(repo.path().join("draft.txt"), "uncommitted")?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let parent_head = head(repo.path())?;

    let info = create(&store, repo.path(), &child.id)?;

    let data_dir = data_dir_of(&store)?;
    assert_eq!(info.path, data_dir.join("worktrees").join(&child.id));
    assert_eq!(info.branch, format!("bp/{}", child.id));
    assert_eq!(info.parent_workspace, canonical(repo.path())?);
    assert!(info.path.join("README.md").is_file());
    assert!(!info.path.join("draft.txt").exists());
    assert_eq!(head(&info.path)?, parent_head);
    assert_eq!(get(&store, &child.id)?, Some(info.clone()));
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert!(create(&store, repo.path(), &child.id).is_err());
    Ok(())
}

#[test]
fn clean_subtree_removes_clean_worktrees_deepest_first() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let child_info = create(&store, repo.path(), &child.id)?;
    let grand = subchat(&store, "grand", &child.id)?;
    let grand_info = create(&store, &child_info.path, &grand.id)?;

    let reports = cleanup_subtree(&store, &parent.id)?;

    let order: Vec<&str> = reports
        .iter()
        .map(|report| report.session_id.as_str())
        .collect();
    assert_eq!(order, [grand.id.as_str(), child.id.as_str()]);
    assert!(
        reports
            .iter()
            .all(|report| report.status == CleanupStatus::Removed)
    );
    assert!(!grand_info.path.exists());
    assert!(!child_info.path.exists());
    assert!(!branch_exists(repo.path(), &grand_info.branch)?);
    assert!(!branch_exists(repo.path(), &child_info.branch)?);
    let json = serde_json::to_value(&reports[0])?;
    assert_eq!(json["status"], "removed");
    assert!(json.get("sessionId").is_some());
    Ok(())
}

#[test]
fn dirty_untracked_and_ignored_files_are_retained() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;

    fs::write(info.path.join("notes.txt"), "untracked")?;
    let reports = cleanup_subtree(&store, &parent.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Retained);
    assert!(info.path.join("notes.txt").exists());

    fs::remove_file(info.path.join("notes.txt"))?;
    fs::write(info.path.join("build.log"), "ignored")?;
    let reports = cleanup_subtree(&store, &parent.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Retained);
    assert!(info.path.join("build.log").exists());
    assert!(branch_exists(repo.path(), &info.branch)?);

    fs::remove_file(info.path.join("build.log"))?;
    let reports = cleanup_subtree(&store, &parent.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Removed);
    Ok(())
}

#[test]
fn unmerged_commits_are_retained_until_the_parent_contains_them() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    fs::write(info.path.join("child.txt"), "work")?;
    commit(&info.path, "child work")?;

    let reports = cleanup_subtree(&store, &child.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Retained);
    assert!(reports[0].note.contains("parent HEAD"));
    assert!(info.path.join("child.txt").exists());
    assert!(branch_exists(repo.path(), &info.branch)?);

    git(repo.path(), &["merge", "--ff-only", info.branch.as_str()])?;
    let reports = cleanup_subtree(&store, &child.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Removed);
    assert!(!branch_exists(repo.path(), &info.branch)?);
    Ok(())
}

#[test]
fn authoritative_root_workspace_precedes_host_fallback_and_children_use_worktrees() -> Result<()> {
    let (_data, store) = store()?;
    let host = repo_with_commit()?;
    let client = repo_with_commit()?;
    store.bind_workspace(host.path())?;
    let root = store.create_session_with_workspace("client", client.path())?;
    let child = child_of(&store, &root.id)?;
    assert_eq!(
        workspace(&store, &root.id, host.path())?,
        canonical(client.path())?
    );
    assert_eq!(
        workspace(&store, &child.id, host.path())?,
        canonical(client.path())?
    );
    let info = create(&store, client.path(), &child.id)?;
    let grandchild = subchat(&store, "grandchild", &child.id)?;
    assert_eq!(workspace(&store, &child.id, host.path())?, info.path);
    assert_eq!(workspace(&store, &grandchild.id, host.path())?, info.path);
    assert_eq!(
        store.session_workspace(&grandchild.id)?,
        Some(client.path().canonicalize()?)
    );
    Ok(())
}

#[test]
fn grandchild_starts_from_child_head_and_workspace_walks_ancestors() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let child_info = create(&store, repo.path(), &child.id)?;
    fs::write(child_info.path.join("child.txt"), "work")?;
    commit(&child_info.path, "child work")?;
    let child_head = head(&child_info.path)?;

    let grand = subchat(&store, "grand", &child.id)?;
    let grand_info = create(&store, &child_info.path, &grand.id)?;
    assert_eq!(grand_info.parent_workspace, child_info.path);
    assert_eq!(head(&grand_info.path)?, child_head);
    assert!(grand_info.path.join("child.txt").exists());

    assert_eq!(workspace(&store, &grand.id, repo.path())?, grand_info.path);
    let sibling = subchat(&store, "sibling", &child.id)?;
    assert_eq!(
        workspace(&store, &sibling.id, repo.path())?,
        child_info.path
    );
    assert_eq!(workspace(&store, &parent.id, repo.path())?, repo.path());

    // The grandchild's branch is already contained in the child's HEAD, so only
    // the child, whose commit is not in the parent HEAD, is retained.
    let reports = cleanup_subtree(&store, &child.id)?;
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].session_id, grand.id);
    assert_eq!(reports[0].status, CleanupStatus::Removed);
    assert_eq!(reports[1].session_id, child.id);
    assert_eq!(reports[1].status, CleanupStatus::Retained);
    Ok(())
}

#[test]
fn missing_worktree_is_reported_and_its_branch_kept() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    fs::remove_dir_all(&info.path)?;

    let reports = cleanup_subtree(&store, &parent.id)?;

    assert_eq!(reports[0].status, CleanupStatus::Missing);
    assert!(branch_exists(repo.path(), &info.branch)?);
    assert!(workspace(&store, &child.id, repo.path()).is_err());
    Ok(())
}

#[test]
fn non_git_parent_fails_clearly_and_binds_nothing() -> Result<()> {
    let (_data, store) = store()?;
    let plain_dir = tempfile::tempdir()?;
    let child = store.create_session("child")?;

    let error =
        create(&store, plain_dir.path(), &child.id).expect_err("a non-git parent must fail");

    assert!(
        format!("{error:#}").contains("not a git repository"),
        "{error:#}"
    );
    assert!(get(&store, &child.id)?.is_none());
    assert!(read_mirror(&data_dir_of(&store)?, &child.id)?.is_none());
    Ok(())
}

#[test]
fn archive_wrapper_keeps_archive_state_and_restore_recreates_the_worktree() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    let parent_head = head(repo.path())?;

    // Archiving through a child archives the whole root tree.
    let (archived, reports) = archive_chat(&store, &child.id)?;

    assert!(archived);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, CleanupStatus::Removed);
    assert!(!info.path.exists());
    assert!(store.active_session_metadata(&child.id)?.is_none());
    assert!(store.active_session_metadata(&parent.id)?.is_none());
    assert!(
        cleanup_inactive(&store)?.is_empty(),
        "removed records stay quiet"
    );

    restore(&store, &child.id)?;

    assert!(store.active_session_metadata(&child.id)?.is_some());
    assert_eq!(get(&store, &child.id)?, Some(info.clone()));
    assert!(info.path.join("README.md").is_file());
    assert_eq!(head(&info.path)?, parent_head);
    assert_eq!(workspace(&store, &child.id, repo.path())?, info.path);
    assert!(cleanup_inactive(&store)?.is_empty());
    Ok(())
}

#[test]
fn restore_walks_ancestry_and_recreates_the_parent_worktree_first() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let child_info = create(&store, repo.path(), &child.id)?;
    let grand = subchat(&store, "grand", &child.id)?;
    let grand_info = create(&store, &child_info.path, &grand.id)?;

    let (_, reports) = archive_chat(&store, &grand.id)?;
    assert!(
        reports
            .iter()
            .all(|report| report.status == CleanupStatus::Removed)
    );
    assert!(!child_info.path.exists());
    assert!(!grand_info.path.exists());

    restore(&store, &grand.id)?;

    assert!(child_info.path.join("README.md").is_file());
    assert_eq!(workspace(&store, &grand.id, repo.path())?, grand_info.path);
    assert_eq!(head(&grand_info.path)?, head(&child_info.path)?);
    Ok(())
}

#[test]
fn restore_refuses_an_unexpected_missing_worktree() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    fs::remove_dir_all(&info.path)?;

    assert!(restore(&store, &child.id).is_err());

    assert!(!info.path.exists());
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert!(workspace(&store, &child.id, repo.path()).is_err());
    Ok(())
}

#[test]
fn delete_wrapper_leaves_the_worktree_when_deletion_fails() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;

    assert!(delete_session(&store, "unknown-session").is_err());

    assert!(info.path.join("README.md").is_file());
    assert_eq!(get(&store, &child.id)?, Some(info.clone()));
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert!(
        cleanup_inactive(&store)?.is_empty(),
        "an active child is never cleaned"
    );
    assert!(info.path.exists());

    let reports = delete_session(&store, &child.id)?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, CleanupStatus::Removed);
    assert!(!info.path.exists());
    assert!(store.active_session_metadata(&child.id)?.is_none());
    Ok(())
}

#[test]
fn dirty_archived_worktree_is_retained_and_reported_each_time() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    fs::write(info.path.join("notes.txt"), "keep me")?;

    let (_, reports) = archive_chat(&store, &child.id)?;
    assert_eq!(reports[0].status, CleanupStatus::Retained);
    assert!(info.path.join("notes.txt").exists());
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert_eq!(cleanup_inactive(&store)?[0].status, CleanupStatus::Retained);
    Ok(())
}

#[test]
fn tampered_mirror_path_is_rejected_and_nothing_is_removed() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    let file = mirror_file(&data_dir_of(&store)?, &child.id);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file)?)?;
    value["path"] = serde_json::Value::String(repo.path().display().to_string());
    fs::write(&file, serde_json::to_vec(&value)?)?;

    let (_, reports) = archive_chat(&store, &child.id)?;

    assert_eq!(reports[0].status, CleanupStatus::Failed);
    assert!(repo.path().join("README.md").is_file());
    assert!(info.path.join("README.md").is_file());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_worktree_path_is_rejected_and_not_followed() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;
    fs::remove_dir_all(&info.path)?;
    std::os::unix::fs::symlink(repo.path(), &info.path)?;

    let (_, reports) = archive_chat(&store, &child.id)?;

    assert_eq!(reports[0].status, CleanupStatus::Failed);
    assert!(repo.path().join("README.md").is_file());
    assert!(repo.path().join(".git").exists());
    Ok(())
}
