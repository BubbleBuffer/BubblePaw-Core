use anyhow::Result;
use bubblepaw_core::{ContextStrategy, RootStoragePolicy, Store, StoreOptions};
use rusqlite::{Connection, params};
use serde_json::json;

fn policy(hours: u32, days: u32) -> RootStoragePolicy {
    RootStoragePolicy {
        store: StoreOptions {
            finished_event_retention_hours: hours,
            telemetry_retention_days: days,
            archive_after_days: 0,
            ..Default::default()
        },
        archived_retention_days: None,
    }
}

#[test]
fn root_policy_inherits_prunes_serving_and_archives_without_restoring() -> Result<()> {
    let data = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let mut archived_policy = policy(1, 1);
    archived_policy.store.archive_after_days = 1;
    let saved = policy(24 * 30, 30);
    let store = Store::open_with_options(
        data.path(),
        StoreOptions {
            archive_after_days: 1,
            ..Default::default()
        },
    )?;
    let short = store.create_session_with_policy(
        "short",
        ContextStrategy::default(),
        workspace.path(),
        archived_policy,
    )?;
    let long = store.create_session_with_policy(
        "long",
        ContextStrategy::default(),
        workspace.path(),
        saved,
    )?;
    let child =
        store.create_session_with_parent("child", ContextStrategy::default(), Some(&long.id))?;
    assert_eq!(store.session_storage_policy(&child.id)?, Some(saved));
    assert!(
        store
            .create_session_with_policy(
                "invalid",
                ContextStrategy::default(),
                workspace.path(),
                RootStoragePolicy {
                    archived_retention_days: Some(u32::MAX),
                    ..saved
                },
            )
            .is_err()
    );

    let old = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
    let expired_host = (chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339();
    let serving = Connection::open(data.path().join("serving.db"))?;
    for (index, session) in [&short.id, &long.id, &child.id].into_iter().enumerate() {
        let run = format!("fixture-{index}");
        serving.execute(
            "INSERT INTO runs(id,session_id,status,data) VALUES(?1,?2,'completed',?3)",
            params![run, session, json!({"ended_at":old}).to_string()],
        )?;
        serving.execute("INSERT INTO events(seq,session_id,run_id,created_at,kind,data) VALUES(?1,?2,?3,?4,'run_finished','{}')", params![index as i64 + 1, session, run, old])?;
        serving.execute(
            "INSERT INTO telemetry(session_id,created_at,kind,data) VALUES(?1,?2,'fixture','{}')",
            params![session, old],
        )?;
        serving.execute("INSERT INTO approvals(id,session_id,run_id,call_id,tool,arguments,state,created_at,decided_at) VALUES(?1,?2,?1,'call','fixture','{}','allowed',?3,?3)", params![run, session, old])?;
        serving.execute("INSERT INTO inputs(id,session_id,kind,text,state,resolved_at,source_seq) VALUES(?1,?2,'followup','','consumed',?3,0)", params![run, session, old])?;
    }
    serving.execute(
        "INSERT INTO telemetry(session_id,created_at,kind,data) VALUES(NULL,?1,'host','{}')",
        [&expired_host],
    )?;
    drop(serving);

    let before = store.storage_stats()?;
    store.housekeeping()?;
    let after = store.storage_stats()?;
    assert_eq!(
        after.serving_transaction_count - before.serving_transaction_count,
        1
    );
    assert_eq!(after.chat_transaction_count, before.chat_transaction_count);
    let serving = Connection::open(data.path().join("serving.db"))?;
    for table in ["events", "runs", "approvals", "inputs", "telemetry"] {
        for (session, expected) in [(&short.id, 0), (&long.id, 1), (&child.id, 1)] {
            let count: i64 = serving.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE session_id=?1"),
                [session],
                |row| row.get(0),
            )?;
            assert_eq!(count, expected, "{table} for {session}");
        }
    }
    drop(serving);

    let short_path = store.chat_path(&short.id)?.unwrap();
    let long_path = store.chat_path(&long.id)?.unwrap();
    let catalog = Connection::open(data.path().join("catalog.db"))?;
    catalog.execute("UPDATE sessions SET last_activity=?1", [&old])?;
    drop(catalog);
    assert_eq!(store.archive_idle_chats()?, 1);
    assert!(!short_path.exists());
    assert!(long_path.exists());
    assert_eq!(
        store.session_storage_policy(&short.id)?,
        Some(archived_policy)
    );
    assert!(!short_path.exists());

    drop(store);
    let long_bytes = std::fs::read(&long_path)?;
    std::fs::remove_file(data.path().join("catalog.db"))?;
    let reopened = Store::open_data_dir(data.path())?;
    assert_eq!(
        reopened.session_storage_policy(&short.id)?,
        Some(archived_policy)
    );
    assert_eq!(reopened.session_storage_policy(&child.id)?, Some(saved));
    assert!(!short_path.exists());
    reopened.catalog_rebuild()?;
    assert_eq!(reopened.storage_stats()?.chat_transaction_count, 0);
    drop(reopened);
    assert_eq!(std::fs::read(long_path)?, long_bytes);
    Ok(())
}

#[test]
fn malformed_canonical_storage_policy_is_rejected() -> Result<()> {
    let data = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let store = Store::open_data_dir(data.path())?;
    let root = store.create_session_with_policy(
        "bad",
        ContextStrategy::default(),
        workspace.path(),
        policy(24, 30),
    )?;
    let path = store.chat_path(&root.id)?.unwrap();
    drop(store);
    let conn = Connection::open(path)?;
    conn.execute(
        "UPDATE metadata SET value='{}' WHERE key=?1",
        [format!("root_storage:{}", root.id)],
    )?;
    drop(conn);
    assert!(Store::open_data_dir(data.path()).is_err());
    Ok(())
}
