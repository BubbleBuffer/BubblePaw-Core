//! Synthetic cold-storage acceptance. No model or private transcript input.
use crate::support::legacy_checkpoint::insert_context_checkpoint;
use anyhow::Result;
use bubblepaw_core::{
    ContextCheckpoint, ContextStrategy, ContextView, Message, ModelRequest, Role, Store,
    StoreOptions,
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::path::Path;

#[test]
fn dictionary_pins_survive_open_readers_and_expire_with_the_reader() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_with_options(dir.path(), options())?;
    let mut first = None;
    for file in 0..3 {
        let root = store.create_session_with_strategy(
            format!("pinned dictionary {file}"),
            ContextStrategy::Classical,
        )?;
        let messages: Vec<_> = (0..24)
            .map(|index| {
                let mut m = message(&root.id, index);
                m.set_text(format!("file-specific-pattern-{file}: {}", m.text()));
                m
            })
            .collect();
        store.append_batch(&messages)?;
        let conn = Connection::open(store.chat_path(&root.id)?.unwrap())?;
        insert_context_checkpoint(
            &conn,
            &ContextCheckpoint {
                id: format!("pin-summary-{file}"),
                session_id: root.id.clone(),
                through_message_id: messages[23].id.clone(),
                model: "synthetic".into(),
                summary: "Synthetic summary".into(),
                files_touched: vec![],
                created_at: "2026-10-12T00:00:00Z".into(),
                usage: None,
            },
        )?;
        drop(conn);
        assert!(store.compress_cold_messages(&root.id)? > 0);
        assert_eq!(store.messages(&root.id)?, messages);
        if file == 0 {
            let path = store.chat_path(&root.id)?.unwrap();
            let conn = Connection::open(&path)?;
            let (hash, bytes): (String, Vec<u8>) =
                conn.query_row("SELECT hash,data FROM message_dictionaries", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            let mut before = Vec::new();
            Store::export_data_dir_jsonl(dir.path(), &root.id, &mut before)?;
            conn.execute(
                "UPDATE message_dictionaries SET data=?1 WHERE hash=?2",
                params![b"corrupt synthetic dictionary".as_slice(), hash],
            )?;
            first = Some((root.id, path, hash, bytes, messages, before));
        }
    }
    let (session, path, hash, bytes, messages, before) = first.unwrap();
    assert_eq!(store.messages(&session)?, messages);
    let mut after = Vec::new();
    Store::export_data_dir_jsonl(dir.path(), &session, &mut after)?;
    assert_eq!(before, after);
    store.idle_checkpoint()?;
    drop(store);
    assert!(Store::export_data_dir_jsonl(dir.path(), &session, Vec::new()).is_err());
    Connection::open(&path)?.execute(
        "UPDATE message_dictionaries SET data=?1 WHERE hash=?2",
        params![bytes, hash],
    )?;
    let reopened = Store::open_with_options(dir.path(), options())?;
    assert_eq!(reopened.messages(&session)?, messages);
    Ok(())
}

fn options() -> StoreOptions {
    StoreOptions {
        archive_after_days: 0,
        cold_min_messages: 16,
        cold_min_bytes: 1024,
        cold_tail_messages: 8,
        ..StoreOptions::default()
    }
}
fn message(session: &str, index: usize) -> Message {
    Message {
        id: format!("message-{index}"),
        session_id: session.into(),
        role: if index.is_multiple_of(2) {
            Role::User
        } else {
            Role::Assistant
        },
        origin: None,
        content: bubblepaw_core::text_blocks(format!(
            "synthetic canonical sample {index}: {}",
            "A repeated sentence with unicode 猫 and spelling. ".repeat(24)
        )),
        tool_calls: vec![],
        tool_call_id: None,
        provider_state: if !index.is_multiple_of(2) {
            Some(
                json!({"opaque":"signature spelling unchanged", "reasoning":"signed synthetic bytes", "number":-0.0}),
            )
        } else {
            None
        },
        created_at: "2026-10-12T00:00:00Z".into(),
        ..Default::default()
    }
}
fn state(dir: &Path, id: &str) -> Result<String> {
    Ok(Connection::open(dir.join("catalog.db"))?.query_row(
        "SELECT storage_state FROM sessions WHERE id=?1",
        [id],
        |row| row.get(0),
    )?)
}
fn request(messages: Vec<Message>) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&ModelRequest {
        model: "synthetic".into(),
        system_prompt: "signed roundtrip".into(),
        messages,
        ..ModelRequest::default()
    })?)
}

#[test]
fn dictionary_rows_preserve_requests_view_references_and_hot_tail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_with_options(dir.path(), options())?;
    let session = store.create_session_with_strategy("cold rows", ContextStrategy::Classical)?;
    let messages: Vec<_> = (0..80).map(|index| message(&session.id, index)).collect();
    store.append_batch(&messages)?;
    let checkpoint = ContextCheckpoint {
        id: "summary".into(),
        session_id: session.id.clone(),
        through_message_id: messages[69].id.clone(),
        model: "synthetic".into(),
        summary: "Synthetic summary".into(),
        files_touched: vec![],
        created_at: "2026-10-12T00:00:00Z".into(),
        usage: None,
    };
    let conn = Connection::open(store.chat_path(&session.id)?.unwrap())?;
    insert_context_checkpoint(&conn, &checkpoint)?;
    drop(conn);
    let frontier = store.message_seq(&session.id, &messages[69].id)?;
    let mut summary = message(&session.id, 100);
    summary.role = Role::System;
    summary.content = bubblepaw_core::text_blocks(checkpoint.summary.clone());
    let view = ContextView {
        session_id: session.id.clone(),
        frontier: Some(frontier),
        system_prompt: "frozen".into(),
        prefix: vec![summary, messages[2].clone()],
        masked_tool_output_ids: vec![],
        clipped_tool_call_ids: vec![],
        created_at: "2026-10-12T00:00:00Z".into(),
        threshold: 100,
        budget: 100,
        tokens: 80,
        blocks: Vec::new(),
        blocks_estimated: true,
    };
    store.save_context_view(&view)?;
    let before = request(store.messages(&session.id)?)?;
    let before_view = serde_json::to_vec(&store.context_view(&session.id)?)?;
    assert!(store.compress_cold_messages(&session.id)? > 40);
    assert_eq!(before, request(store.messages(&session.id)?)?);
    assert_eq!(
        before_view,
        serde_json::to_vec(&store.context_view(&session.id)?)?
    );
    let path = store.chat_path(&session.id)?.unwrap();
    let conn = Connection::open(path)?;
    let dictionaries: i64 =
        conn.query_row("SELECT COUNT(*) FROM message_dictionaries", [], |row| {
            row.get(0)
        })?;
    assert_eq!(dictionaries, 1);
    for index in [2, 70, 79] {
        let body: String = conn.query_row(
            "SELECT data FROM messages WHERE message_id=?1",
            [&messages[index].id],
            |row| row.get(0),
        )?;
        assert!(!body.contains("_row_codec"));
    }
    drop(conn);
    store.idle_checkpoint()?;
    drop(store);
    let reopened = Store::open_with_options(dir.path(), options())?;
    assert_eq!(before, request(reopened.messages(&session.id)?)?);
    let mut seen = 0;
    assert_eq!(
        reopened.for_each_message_range_while(&session.id, i64::MIN, i64::MAX, |_, _| {
            seen += 1;
            Ok(seen < 3)
        })?,
        3
    );
    let mut ids = Vec::new();
    reopened.for_each_message_index(&session.id, |seq, id| {
        ids.push((seq, id.to_owned()));
        Ok(())
    })?;
    assert_eq!(ids.len(), 80);
    assert_eq!(
        reopened
            .messages_range(&session.id, ids[9].0, ids[19].0, 3)?
            .len(),
        3
    );
    assert_eq!(reopened.message_bounds(&session.id)?.2, 80);
    reopened.idle_checkpoint()?;
    Ok(())
}

#[test]
fn whole_chat_archive_exports_rebuilds_and_restores_tree() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_with_options(dir.path(), options())?;
    let root = store.create_session("root")?;
    let child = store.create_session_with_parent("child", ContextStrategy::Lcm, Some(&root.id))?;
    store.append_batch(&[message(&root.id, 0), message(&child.id, 1)])?;
    let path = store.chat_path(&root.id)?.unwrap();
    let mut before = Vec::new();
    store.export_jsonl(&root.id, &mut before)?;
    assert!(store.archive_chat(&root.id)?);
    assert!(!path.exists());
    assert!(path.with_extension("db.zst").exists());
    assert_eq!(state(dir.path(), &root.id)?, "archived");
    assert_eq!(state(dir.path(), &child.id)?, "archived");
    let mut exported = Vec::new();
    Store::export_data_dir_jsonl(dir.path(), &root.id, &mut exported)?;
    assert_eq!(before, exported);
    assert!(!path.exists());
    assert_eq!(store.catalog_rebuild()?, 2);
    assert!(!path.exists());
    let stats = store.storage_stats()?;
    assert_eq!(stats.message_count, 2);
    assert!(stats.chat_bytes > 0);
    assert!(!path.exists());
    store.idle_checkpoint()?;
    drop(store);
    std::fs::remove_file(dir.path().join("catalog.db"))?;
    let reopened = Store::open_with_options(dir.path(), options())?;
    assert_eq!(state(dir.path(), &root.id)?, "archived");
    assert!(!path.exists());
    assert_eq!(reopened.messages(&child.id)?, vec![message(&child.id, 1)]);
    assert!(path.exists());
    assert!(!path.with_extension("db.zst").exists());
    assert_eq!(state(dir.path(), &root.id)?, "active");
    Ok(())
}

#[test]
fn interrupted_archive_steps_preserve_original_or_verified_archive() -> Result<()> {
    for step in 0..4 {
        let dir = tempfile::tempdir()?;
        let store = Store::open_with_options(dir.path(), options())?;
        let root = store.create_session("crash fixture")?;
        store.append_batch(&[message(&root.id, 0)])?;
        let path = store.chat_path(&root.id)?.unwrap();
        store.idle_checkpoint()?;
        drop(store);
        let archive = path.with_extension("db.zst");
        if step >= 1 {
            let bytes = std::fs::read(&path)?;
            std::fs::write(&archive, zstd::stream::encode_all(bytes.as_slice(), 3)?)?;
        } else {
            std::fs::write(
                format!("{}.part", archive.display()),
                b"interrupted partial zstd",
            )?;
        }
        if step == 2 {
            std::fs::remove_file(&path)?;
        }
        if step == 3 {
            std::fs::write(&archive, b"corrupt archive")?;
        }
        Connection::open(dir.path().join("catalog.db"))?.execute(
            "UPDATE sessions SET storage_state='archiving' WHERE root_id=?1",
            [&root.id],
        )?;
        let reopened = Store::open_with_options(dir.path(), options())?;
        assert_eq!(reopened.messages(&root.id)?, vec![message(&root.id, 0)]);
    }
    Ok(())
}

#[test]
fn completed_cold_pass_skips_covered_rows_and_invalidates_only_on_eligibility_changes() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let store = Store::open_with_options(dir.path(), options())?;
    let root = store.create_session_with_strategy("pass watermark", ContextStrategy::Classical)?;
    let messages: Vec<_> = (0..80).map(|index| message(&root.id, index)).collect();
    store.append_batch(&messages)?;
    let mut checkpoint = ContextCheckpoint {
        id: "first-pass-summary".into(),
        session_id: root.id.clone(),
        through_message_id: messages[79].id.clone(),
        model: "synthetic".into(),
        summary: "Synthetic summary".into(),
        files_touched: vec![],
        created_at: "2026-10-12T00:00:00Z".into(),
        usage: None,
    };
    let conn = Connection::open(store.chat_path(&root.id)?.unwrap())?;
    insert_context_checkpoint(&conn, &checkpoint)?;
    drop(conn);
    let mut view = ContextView {
        session_id: root.id.clone(),
        frontier: Some(store.message_seq(&root.id, &messages[79].id)?),
        system_prompt: "frozen".into(),
        prefix: vec![messages[0].clone()],
        masked_tool_output_ids: vec![],
        clipped_tool_call_ids: vec![],
        created_at: "2026-10-12T00:00:00Z".into(),
        threshold: 100,
        budget: 100,
        tokens: 80,
        blocks: Vec::new(),
        blocks_estimated: true,
    };
    store.save_context_view(&view)?;
    assert!(store.compress_cold_messages(&root.id)? > 40);
    let path = store.chat_path(&root.id)?.unwrap();
    let conn = Connection::open(&path)?;
    let encoded: String = conn.query_row(
        "SELECT data FROM messages WHERE message_id=?1",
        [&messages[3].id],
        |row| row.get(0),
    )?;
    assert!(encoded.contains("_row_codec"));
    let commits = store.storage_stats()?.chat_transaction_count;
    conn.execute(
        "UPDATE messages SET data='covered poison: invalid JSON' WHERE message_id=?1",
        [&messages[3].id],
    )?;
    assert_eq!(store.compress_cold_messages(&root.id)?, 0);
    store.idle_checkpoint()?;
    assert_eq!(commits, store.storage_stats()?.chat_transaction_count);
    conn.execute(
        "UPDATE messages SET data=?1 WHERE message_id=?2",
        params![encoded, messages[3].id],
    )?;
    assert_eq!(
        encoded,
        conn.query_row(
            "SELECT data FROM messages WHERE message_id=?1",
            [&messages[3].id],
            |row| row.get::<_, String>(0)
        )?
    );
    drop(conn);
    // A different protected prefix invalidates the receipt and releases row 0.
    view.prefix = vec![messages[1].clone()];
    store.save_context_view(&view)?;
    let commits = store.storage_stats()?.chat_transaction_count;
    assert!(store.compress_cold_messages(&root.id)? > 0);
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    let changed = StoreOptions {
        cold_row_min_bytes: 257,
        ..options()
    };
    let commits = store.storage_stats()?.chat_transaction_count;
    assert_eq!(
        store.compress_cold_messages_with_options(&root.id, changed)?,
        0
    );
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    assert_eq!(
        store.compress_cold_messages_with_options(&root.id, changed)?,
        0
    );
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    checkpoint.id = "replacement-summary-same-boundary".into();
    checkpoint.summary = "Replacement synthetic summary".into();
    let conn = Connection::open(store.chat_path(&root.id)?.unwrap())?;
    insert_context_checkpoint(&conn, &checkpoint)?;
    drop(conn);
    let commits = store.storage_stats()?.chat_transaction_count;
    store.compress_cold_messages_with_options(&root.id, changed)?;
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    store.append_batch(&[message(&root.id, 80)])?;
    let commits = store.storage_stats()?.chat_transaction_count;
    assert!(store.compress_cold_messages_with_options(&root.id, changed)? > 0);
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    assert_eq!(
        store.compress_cold_messages_with_options(&root.id, changed)?,
        0
    );
    assert_eq!(commits + 1, store.storage_stats()?.chat_transaction_count);
    Ok(())
}

#[path = "storage_cold/hot_tail.rs"]
mod hot_tail;
