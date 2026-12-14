//! Archive retention timestamp and catalog rebuild tests split from `session_lifecycle`.
use super::session_lifecycle::age_catalog;
use bubblepaw_core::Store;

#[test]
fn archive_time_survives_catalog_rebuild_and_rearchive_resets_age() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let store = Store::open_data_dir(&data).unwrap();
    let session = store.create_session("archive fixture").unwrap();
    let before = store.storage_stats().unwrap();
    assert!(store.archive_chat(&session.id).unwrap());
    let after = store.storage_stats().unwrap();
    eprintln!(
        "archive metadata fixture: before={} bytes/{} wal/{} tx; after={} bytes/{} wal/{} tx",
        before.database_bytes,
        before.wal_bytes,
        before.transaction_count,
        after.database_bytes,
        after.wal_bytes,
        after.transaction_count
    );
    let archived_at: String = rusqlite::Connection::open(data.join("catalog.db"))
        .unwrap()
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [format!("archived_at:{}", session.id)],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        store
            .archived_roots_before(&archived_at)
            .unwrap()
            .is_empty(),
        "the exact boundary is retained"
    );
    let cutoff = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::seconds(1))
        .unwrap()
        .to_rfc3339();
    assert_eq!(
        store.archived_roots_before(&cutoff).unwrap(),
        vec![session.id.clone()]
    );
    store.catalog_rebuild().unwrap();
    assert_eq!(
        store.archived_roots_before(&cutoff).unwrap(),
        vec![session.id.clone()]
    );
    store.session(&session.id).unwrap();
    assert!(store.archived_roots_before(&cutoff).unwrap().is_empty());
    drop(store);
    age_catalog(&data, &session.id, "2000-01-01T00:00:00Z");
    let store = Store::open_data_dir(&data).unwrap();
    assert!(store.archive_chat(&session.id).unwrap());
    assert!(
        store
            .archived_roots_before("2020-01-01T00:00:00Z")
            .unwrap()
            .is_empty()
    );
}
