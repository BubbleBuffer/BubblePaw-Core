use anyhow::{Context, Result};
use bubblepaw_core::{ContextStrategy, Store};
use rusqlite::{Connection, params};

#[test]
fn root_workspaces_are_atomic_distinct_inherited_and_never_restore_archived() -> Result<()> {
    let data = tempfile::tempdir()?;
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let store = Store::open_data_dir(data.path())?;
    store.bind_workspace(a.path())?;
    let root_a = store.create_session_with_workspace("a", a.path())?;
    let root_b = store.create_session_with_strategy_and_workspace(
        "b",
        ContextStrategy::default(),
        b.path(),
    )?;
    let child =
        store.create_session_with_parent("child", ContextStrategy::default(), Some(&root_b.id))?;
    let grandchild = store.create_session_with_parent(
        "grandchild",
        ContextStrategy::default(),
        Some(&child.id),
    )?;
    assert_eq!(
        store.session_workspace(&root_a.id)?,
        Some(a.path().canonicalize()?)
    );
    for session in [&root_b.id, &child.id, &grandchild.id] {
        assert_eq!(
            store.session_workspace(session)?,
            Some(b.path().canonicalize()?)
        );
    }
    assert!(
        store
            .create_session_with_workspace("missing", data.path().join("missing"))
            .is_err()
    );
    let file = data.path().join("not-a-directory");
    std::fs::write(&file, "fixture")?;
    assert!(store.create_session_with_workspace("file", &file).is_err());

    let archive_path = store.chat_path(&root_a.id)?.unwrap();
    assert!(store.archive_chat(&root_a.id)?);
    assert!(!archive_path.exists());
    let stats = store.storage_stats()?;
    assert_eq!(store.session_root_id(&root_a.id)?, root_a.id);
    assert_eq!(
        store.session_workspace(&root_a.id)?,
        Some(a.path().canonicalize()?)
    );
    assert!(!archive_path.exists());
    assert_eq!(
        store.storage_stats()?.chat_transaction_count,
        stats.chat_transaction_count
    );

    store.catalog_rebuild()?;
    assert_eq!(store.bound_workspace()?, Some(a.path().canonicalize()?));
    drop(store);
    // A disposable catalog loss must not select one chat's root for another.
    std::fs::remove_file(data.path().join("catalog.db"))?;
    let reopened = Store::open_data_dir(data.path())?;
    assert_eq!(reopened.bound_workspace()?, None);
    assert_eq!(
        reopened.session_workspace(&root_b.id)?,
        Some(b.path().canonicalize()?)
    );
    assert_eq!(
        reopened.session_workspace(&grandchild.id)?,
        Some(b.path().canonicalize()?)
    );
    assert_eq!(reopened.storage_stats()?.chat_transaction_count, 0);
    Ok(())
}

#[test]
fn malformed_workspace_bindings_are_isolated_and_cross_platform_roots_remain_readable() -> Result<()>
{
    for key_kind in ["root", "legacy", "foreign-root"] {
        let data = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let store = Store::open_data_dir(data.path())?;
        let root = store.create_session_with_workspace("malformed", workspace.path())?;
        let healthy = store.create_session_with_workspace("healthy", workspace.path())?;
        let path = store.chat_path(&root.id)?.unwrap();
        drop(store);
        let connection = Connection::open(&path)?;
        let key = match key_kind {
            "root" => format!("root_workspace:{}", root.id),
            "legacy" => "workspace".to_owned(),
            _ => "root_workspace:unrelated-root".to_owned(),
        };
        connection.execute(
            "INSERT OR REPLACE INTO metadata VALUES(?1,?2)",
            params![key, "relative/workspace"],
        )?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(connection);
        let before = std::fs::read(&path)?;
        let reopened = Store::open_data_dir(data.path())
            .with_context(|| format!("malformed {key_kind} binding blocked the store"))?;
        let listed: Vec<String> = reopened
            .list_sessions()?
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(listed, vec![healthy.id.clone()], "{key_kind}");
        assert!(reopened.session(&root.id).is_err(), "{key_kind}");
        drop(reopened);
        assert_eq!(std::fs::read(&path)?, before, "{key_kind} rewritten");
    }

    for workspace in [
        r"C:\work\repo",
        r"\\server\share\repo",
        r"\\?\C:\work\repo",
        "/old/unix/repo",
    ] {
        let data = tempfile::tempdir()?;
        let store = Store::open_data_dir(data.path())?;
        let root = store.create_session("portable old record")?;
        let path = store.chat_path(&root.id)?.unwrap();
        drop(store);
        let connection = Connection::open(&path)?;
        connection.execute("INSERT INTO metadata VALUES('workspace',?1)", [workspace])?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(connection);
        let before = std::fs::read(&path)?;
        let reopened = Store::open_data_dir(data.path())?;
        assert_eq!(
            reopened.session_workspace(&root.id)?,
            Some(workspace.into())
        );
        reopened.catalog_rebuild()?;
        drop(reopened);
        assert_eq!(std::fs::read(path)?, before);
    }
    Ok(())
}
