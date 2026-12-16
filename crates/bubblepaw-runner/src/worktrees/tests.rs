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
fn create_inheritance_and_clean_subtree_removal() -> Result<()> {
    let (_data, store) = store()?;
    let plain_dir = tempfile::tempdir()?;
    let plain_child = store.create_session("plain")?;
    let err =
        create(&store, plain_dir.path(), &plain_child.id).expect_err("a non-git parent must fail");
    assert!(
        format!("{err:#}").contains("not a git repository"),
        "{err:#}"
    );
    assert!(get(&store, &plain_child.id)?.is_none());
    assert!(read_mirror(&data_dir_of(&store)?, &plain_child.id)?.is_none());

    let host = repo_with_commit()?;
    let repo = repo_with_commit()?;
    store.bind_workspace(host.path())?;
    fs::write(repo.path().join("draft.txt"), "uncommitted")?;
    let parent_head = head(repo.path())?;
    let root = store.create_session_with_workspace("client", repo.path())?;
    let child = child_of(&store, &root.id)?;
    assert_eq!(
        workspace(&store, &root.id, host.path())?,
        canonical(repo.path())?
    );
    assert_eq!(
        workspace(&store, &child.id, host.path())?,
        canonical(repo.path())?
    );

    let info = create(&store, repo.path(), &child.id)?;
    let data_dir = data_dir_of(&store)?;
    assert_eq!(info.path, data_dir.join("worktrees").join(&child.id));
    assert_eq!(info.branch, format!("bp/{}", child.id));
    assert_eq!(info.parent_workspace, canonical(repo.path())?);
    assert!(info.path.join("README.md").is_file() && !info.path.join("draft.txt").exists());
    assert!(head(&info.path)? == parent_head && get(&store, &child.id)? == Some(info.clone()));
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert!(create(&store, repo.path(), &child.id).is_err());

    let sibling = subchat(&store, "sibling", &child.id)?;
    assert_eq!(workspace(&store, &sibling.id, host.path())?, info.path);
    assert_eq!(
        store.session_workspace(&sibling.id)?,
        Some(repo.path().canonicalize()?)
    );

    fs::write(info.path.join("child.txt"), "work")?;
    commit(&info.path, "child work")?;
    let child_head = head(&info.path)?;
    let grand = subchat(&store, "grand", &child.id)?;
    let grand_info = create(&store, &info.path, &grand.id)?;
    assert_eq!(grand_info.parent_workspace, info.path);
    assert_eq!(head(&grand_info.path)?, child_head);
    assert!(grand_info.path.join("child.txt").exists());
    assert_eq!(workspace(&store, &grand.id, repo.path())?, grand_info.path);
    assert_eq!(
        workspace(&store, &root.id, repo.path())?,
        canonical(repo.path())?
    );

    let reports = cleanup_subtree(&store, &child.id)?;
    assert_eq!(reports.len(), 2);
    assert_eq!(
        (reports[0].session_id.as_str(), reports[0].status),
        (grand.id.as_str(), CleanupStatus::Removed)
    );
    assert_eq!(
        (reports[1].session_id.as_str(), reports[1].status),
        (child.id.as_str(), CleanupStatus::Retained)
    );

    let clean_parent = store.create_session("clean-parent")?;
    let c2 = child_of(&store, &clean_parent.id)?;
    let c2_info = create(&store, repo.path(), &c2.id)?;
    let g2 = subchat(&store, "g2", &c2.id)?;
    let g2_info = create(&store, &c2_info.path, &g2.id)?;
    let clean_reports = cleanup_subtree(&store, &clean_parent.id)?;
    let order: Vec<&str> = clean_reports
        .iter()
        .map(|r| r.session_id.as_str())
        .collect();
    assert_eq!(order, [g2.id.as_str(), c2.id.as_str()]);
    assert!(
        clean_reports
            .iter()
            .all(|r| r.status == CleanupStatus::Removed)
    );
    assert!(!g2_info.path.exists() && !c2_info.path.exists());
    assert!(
        !branch_exists(repo.path(), &g2_info.branch)?
            && !branch_exists(repo.path(), &c2_info.branch)?
    );
    let json = serde_json::to_value(&clean_reports[0])?;
    assert!(json["status"] == "removed" && json.get("sessionId").is_some());
    Ok(())
}

#[test]
fn dirty_unmerged_and_missing_worktrees_are_retained() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let info = create(&store, repo.path(), &child.id)?;

    fs::write(info.path.join("notes.txt"), "untracked")?;
    let reports = cleanup_subtree(&store, &parent.id)?;
    assert!(reports[0].status == CleanupStatus::Retained && info.path.join("notes.txt").exists());
    let (_, arch_reports) = archive_chat(&store, &child.id)?;
    assert_eq!(arch_reports[0].status, CleanupStatus::Retained);
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert_eq!(cleanup_inactive(&store)?[0].status, CleanupStatus::Retained);

    fs::remove_file(info.path.join("notes.txt"))?;
    fs::write(info.path.join("build.log"), "ignored")?;
    assert!(
        cleanup_subtree(&store, &parent.id)?[0].status == CleanupStatus::Retained
            && info.path.join("build.log").exists()
            && branch_exists(repo.path(), &info.branch)?
    );

    fs::remove_file(info.path.join("build.log"))?;
    fs::write(info.path.join("child.txt"), "work")?;
    commit(&info.path, "child work")?;
    let unmerged = cleanup_subtree(&store, &child.id)?;
    assert!(
        unmerged[0].status == CleanupStatus::Retained
            && unmerged[0].note.contains("parent HEAD")
            && info.path.join("child.txt").exists()
            && branch_exists(repo.path(), &info.branch)?
    );

    git(repo.path(), &["merge", "--ff-only", info.branch.as_str()])?;
    assert_eq!(
        cleanup_subtree(&store, &child.id)?[0].status,
        CleanupStatus::Removed
    );
    assert!(!branch_exists(repo.path(), &info.branch)?);

    let missing_child = child_of(&store, &parent.id)?;
    let missing_info = create(&store, repo.path(), &missing_child.id)?;
    fs::remove_dir_all(&missing_info.path)?;
    assert_eq!(
        cleanup_subtree(&store, &parent.id)?[0].status,
        CleanupStatus::Missing
    );
    assert!(branch_exists(repo.path(), &missing_info.branch)?);
    assert!(workspace(&store, &missing_child.id, repo.path()).is_err());
    Ok(())
}

#[test]
fn archive_restore_and_delete_preserve_ancestry_and_errors() -> Result<()> {
    let (_data, store) = store()?;
    let repo = repo_with_commit()?;
    let parent = store.create_session("parent")?;
    let child = child_of(&store, &parent.id)?;
    let child_info = create(&store, repo.path(), &child.id)?;
    let grand = subchat(&store, "grand", &child.id)?;
    let grand_info = create(&store, &child_info.path, &grand.id)?;
    let parent_head = head(repo.path())?;

    assert!(delete_session(&store, "unknown-session").is_err());
    assert!(child_info.path.join("README.md").is_file() && cleanup_inactive(&store)?.is_empty());

    let (archived, reports) = archive_chat(&store, &grand.id)?;
    assert!(archived && reports.len() == 2);
    assert!(reports.iter().all(|r| r.status == CleanupStatus::Removed));
    assert!(!child_info.path.exists() && !grand_info.path.exists());
    assert!(
        store.active_session_metadata(&grand.id)?.is_none()
            && store.active_session_metadata(&child.id)?.is_none()
            && store.active_session_metadata(&parent.id)?.is_none()
            && cleanup_inactive(&store)?.is_empty()
    );

    restore(&store, &grand.id)?;
    assert!(store.active_session_metadata(&grand.id)?.is_some());
    assert_eq!(get(&store, &child.id)?, Some(child_info.clone()));
    assert!(child_info.path.join("README.md").is_file());
    assert_eq!(workspace(&store, &grand.id, repo.path())?, grand_info.path);
    assert_eq!(head(&child_info.path)?, parent_head);
    assert_eq!(head(&grand_info.path)?, head(&child_info.path)?);
    assert!(cleanup_inactive(&store)?.is_empty());

    let del = delete_session(&store, &grand.id)?;
    assert!(
        del.len() == 1
            && del[0].status == CleanupStatus::Removed
            && !grand_info.path.exists()
            && store.active_session_metadata(&grand.id)?.is_none()
    );

    fs::remove_dir_all(&child_info.path)?;
    assert!(restore(&store, &child.id).is_err());
    assert!(!child_info.path.exists());
    assert_eq!(mirror_of(&store, &child.id)?.state, MirrorState::Active);
    assert!(workspace(&store, &child.id, repo.path()).is_err());
    Ok(())
}

#[test]
fn tampered_mirror_and_unix_symlink_are_rejected_without_touching_repo() -> Result<()> {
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
    assert!(repo.path().join("README.md").is_file() && info.path.join("README.md").is_file());

    #[cfg(unix)]
    {
        let p2 = store.create_session("parent2")?;
        let c2 = child_of(&store, &p2.id)?;
        let info2 = create(&store, repo.path(), &c2.id)?;
        fs::remove_dir_all(&info2.path)?;
        std::os::unix::fs::symlink(repo.path(), &info2.path)?;

        let (_, sym_reports) = archive_chat(&store, &c2.id)?;
        assert_eq!(sym_reports[0].status, CleanupStatus::Failed);
        assert!(repo.path().join("README.md").is_file() && repo.path().join(".git").exists());
    }
    Ok(())
}
