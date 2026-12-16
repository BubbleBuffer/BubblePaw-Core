use crate::support::stored_text;
use anyhow::Result;
use bubblepaw_core::{ContextStrategy, Store};
use rusqlite::Connection;

#[test]
fn contentless_search_scopes_roots_and_reindexes_in_bounded_pages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let root = store.create_session("one")?;
    let child = store.create_session_with_parent("child", ContextStrategy::Lcm, Some(&root.id))?;
    let other = store.create_session("two")?;
    store.append_batch(&[
        stored_text(&root.id, "r", "cobalt telescope outside"),
        stored_text(&child.id, "c", "cobalt satellite inside"),
        stored_text(&other.id, "o", "cobalt telescope unrelated"),
    ])?;
    let hits = store.search_messages("cobalt", Some(&root.id), 10)?;
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.root_id == root.id));

    store.flush_serving()?;
    let serving = Connection::open(dir.path().join("serving.db"))?;
    let sql: String = serving.query_row(
        "SELECT sql FROM sqlite_master WHERE name='message_search'",
        [],
        |row| row.get(0),
    )?;
    assert!(sql.contains("contentless_delete=1"));
    assert_eq!(
        serving.query_row(
            "SELECT COUNT(*) FROM message_search WHERE body IS NOT NULL",
            [],
            |r| { r.get::<_, i64>(0) }
        )?,
        0
    );
    drop(serving);

    store.serving_wipe()?;
    assert!(store.search_messages("cobalt", None, 100)?.is_empty());
    let before = store.storage_stats()?;
    let first = store.reindex_search(None, 2)?;
    assert_eq!(first.indexed_messages, 2);
    assert!(!first.complete);
    let after = store.storage_stats()?;
    assert_eq!(
        after.serving_transaction_count - before.serving_transaction_count,
        1
    );
    assert!(store.reindex_search(None, 10)?.complete);
    assert_eq!(store.search_messages("cobalt", None, 100)?.len(), 3);

    store.delete_session(&other.id)?;
    assert_eq!(store.search_messages("cobalt", None, 100)?.len(), 2);
    store.flush_serving()?;
    let leftover: i64 = Connection::open(dir.path().join("serving.db"))?.query_row(
        "SELECT COUNT(*) FROM search_rows WHERE session_id=?1",
        [&other.id],
        |r| r.get(0),
    )?;
    assert_eq!(leftover, 0, "delete leaves no search rows behind");
    Ok(())
}

#[test]
fn indexed_query_decodes_only_hits_and_survives_index_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("only hits")?;
    store.append_batch(&[
        stored_text(&session.id, "good", "vermilion nebula"),
        stored_text(&session.id, "bad", "ordinary clouds"),
    ])?;
    let path = store.chat_path(&session.id)?.unwrap();
    Connection::open(path)?.execute(
        "UPDATE messages SET data='invalid body' WHERE message_id='bad'",
        [],
    )?;
    let hits = store.search_messages("vermilion", None, 10)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, "good");

    store.flush_serving()?;
    let serving = Connection::open(dir.path().join("serving.db"))?;
    serving.execute_batch("CREATE TRIGGER reject_search BEFORE INSERT ON search_rows BEGIN SELECT RAISE(ABORT,'synthetic index failure'); END;")?;
    let healthy = store.create_session("index failure")?;
    store.append_batch(&[stored_text(&healthy.id, "accepted", "amber panorama")])?;
    assert_eq!(store.messages(&healthy.id)?.len(), 1);
    assert!(store.search_messages("amber", None, 10)?.is_empty());
    store.flush_serving()?;
    serving.execute_batch("DROP TRIGGER reject_search")?;
    assert!(store.reindex_search(None, 20)?.complete);
    assert_eq!(store.search_messages("amber", None, 10)?.len(), 1);
    Ok(())
}

#[test]
#[ignore = "subprocess crash fixture; invoked by its parent test"]
fn abrupt_search_child() -> Result<()> {
    let directory = std::path::PathBuf::from(std::env::var("BUBBLEPAW_SEARCH_CRASH_DIR")?);
    let store = Store::open_data_dir(&directory)?;
    let session = store.create_session("search crash")?;
    store.append_batch(&[stored_text(&session.id, "old", "quartz old record")])?;
    store.flush_serving()?;
    store.append_batch(&[
        stored_text(&session.id, "new-1", "topaz new record"),
        stored_text(&session.id, "new-2", "topaz second record"),
    ])?;
    std::fs::write(directory.join("ready.part"), session.id)?;
    std::fs::rename(directory.join("ready.part"), directory.join("ready"))?;
    loop {
        std::thread::park();
    }
}

#[test]
fn abrupt_full_append_repairs_old_complete_search_progress_before_later_appends() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "storage_search::abrupt_search_child",
            "--ignored",
        ])
        .env("BUBBLEPAW_SEARCH_CRASH_DIR", dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let ready = dir.path().join("ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.is_file() && std::time::Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            anyhow::bail!("Search crash fixture exited before readiness");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.kill()?;
    child.wait()?;
    anyhow::ensure!(ready.is_file(), "Search crash fixture timed out");
    let session = std::fs::read_to_string(ready)?;
    let store = Store::open_data_dir(dir.path())?;
    assert_eq!(store.messages(&session)?.len(), 3);
    assert!(store.search_messages("topaz", None, 10)?.is_empty());
    store.append_batch(&[stored_text(&session, "new-3", "topaz later record")])?;
    for index in 0..3 {
        let progress = store.reindex_search(None, 1)?;
        assert_eq!(progress.indexed_messages, 1);
        assert_eq!(progress.complete, index == 2);
    }
    assert_eq!(store.search_messages("quartz", None, 10)?.len(), 1);
    assert_eq!(store.search_messages("topaz", None, 10)?.len(), 3);
    assert_eq!(store.reindex_search(None, 1)?.indexed_messages, 0);
    Ok(())
}
