use super::*;
use crate::test_support::ScriptProvider;
use crate::{Harness, HarnessConfig, ToolRegistry};
use serde_json::json;

fn harness(store: &Store) -> Harness {
    Harness::new(
        store.clone(),
        ScriptProvider::new(vec![]),
        ToolRegistry::new(),
        HarnessConfig::default(),
    )
}

fn assert_flushed_event_count(store: &Store, cursor: u64, expected: u64) -> Result<()> {
    store.flush_serving()?;
    if let Some(dir) = store.data_dir() {
        let conn = rusqlite::Connection::open_with_flags(
            dir.join("serving.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE seq>?1",
            [i64::try_from(cursor)?],
            |r| r.get(0),
        )?;
        assert_eq!(u64::try_from(count)?, expected);
    }
    Ok(())
}

#[test]
fn companion_state_and_events_share_transactions_and_roll_back() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let parent = store.create_session("projection target")?.id;
    let child = store
        .create_session_with_parent("source", Default::default(), Some(&parent))?
        .id;
    assert_eq!(store.chat_path(&child)?, store.chat_path(&parent)?);
    let h = harness(&store);
    let cursor = h.last_sequence();
    let before = store.storage_stats()?;
    store.update_host_state_with_projection(
        &child,
        "run",
        "source",
        (&parent, "projection"),
        |_| {
            Ok((
                json!({"status":"pending"}),
                json!({"source":child,"status":"pending"}),
            ))
        },
    )?;
    assert_eq!(
        store.storage_stats()?.chat_transaction_count - before.chat_transaction_count,
        1
    );
    let (src_ev, dst_ev) = (
        h.events_after(cursor, Some(&child), 10)?,
        h.events_after(cursor, Some(&parent), 10)?,
    );
    assert!(src_ev.len() == 1 && dst_ev.len() == 1 && dst_ev[0].sequence == src_ev[0].sequence + 1);
    assert_flushed_event_count(&store, cursor, 2)?;

    let chat = store.scoped(&child)?.unwrap();
    chat.read(|tx| {
        tx.execute_batch("CREATE TEMP TRIGGER reject_projection BEFORE INSERT ON host_state WHEN NEW.key='projection' BEGIN SELECT RAISE(ABORT,'projection rejected'); END")?;
        Ok(())
    })?;
    let cursor = h.last_sequence();
    let before = store.storage_stats()?;
    assert!(
        store
            .update_host_state_with_projection(
                &child,
                "run",
                "source",
                (&parent, "projection"),
                |_| {
                    Ok((
                        json!({"status":"answered"}),
                        json!({"source":child,"status":"answered"}),
                    ))
                }
            )
            .is_err()
    );
    assert_eq!(
        store.storage_stats()?.chat_transaction_count,
        before.chat_transaction_count
    );
    assert!(h.events_after(cursor, None, 10)?.is_empty());
    assert_eq!(
        store.host_state(&child, "source")?,
        Some(json!({"status":"pending"}))
    );

    chat.read(|tx| {
        tx.execute_batch("DROP TRIGGER reject_projection")?;
        Ok(())
    })?;
    let other_root = store.create_session("different root")?.id;
    assert_ne!(store.chat_path(&other_root)?, store.chat_path(&parent)?);
    let cursor = h.last_sequence();
    let before = store.storage_stats()?;
    store.update_host_state_with_projection(
        &other_root,
        "run",
        "source",
        (&parent, "projection"),
        |_| Ok((json!(1), json!({"source":other_root,"value":1}))),
    )?;
    assert_eq!(
        store.storage_stats()?.chat_transaction_count - before.chat_transaction_count,
        2
    );
    assert_flushed_event_count(&store, cursor, 2)?;
    Ok(())
}
