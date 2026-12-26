//! Boundary validation uses references while canonical bodies remain lazy.
use crate::support::legacy_checkpoint::insert_context_checkpoint;
use anyhow::Result;
use bubblepaw_core::{
    ContextCheckpoint, ContextStrategy, Message, Role, Store, StoreOptions, ToolCall,
};
use serde_json::json;

fn message(session: &str, index: usize, role: Role) -> Message {
    Message {
        id: format!("round-{index}"),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(format!(
            "Synthetic message {index}: {}",
            "Repeated exact text 猫\n".repeat(48)
        )),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "2026-10-12T00:00:00Z".into(),
        ..Default::default()
    }
}
fn call() -> ToolCall {
    ToolCall {
        id: "source-reused-id".into(),
        name: "synthetic".into(),
        arguments: json!({}),
    }
}

#[test]
fn advancing_complete_classical_checkpoint_does_not_decode_covered_bodies() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open_with_options(
        directory.path(),
        StoreOptions {
            archive_after_days: 0,
            cold_min_messages: 16,
            cold_min_bytes: 1024,
            cold_tail_messages: 8,
            ..Default::default()
        },
    )?;
    let session =
        store.create_session_with_strategy("cold boundary", ContextStrategy::Classical)?;
    let mut messages: Vec<_> = (0..80)
        .map(|index| message(&session.id, index, Role::Assistant))
        .collect();
    messages[2].tool_calls.push(call());
    messages[3].role = Role::Tool;
    messages[3].tool_call_id = Some(call().id);
    store.append_batch(&messages)?;
    let checkpoint = |id: &str, through: &Message| ContextCheckpoint {
        id: id.into(),
        session_id: session.id.clone(),
        through_message_id: through.id.clone(),
        model: "synthetic".into(),
        summary: "Already retained summary.".into(),
        files_touched: Vec::new(),
        created_at: "2026-10-12T00:00:00Z".into(),
        usage: None,
    };
    {
        let connection = rusqlite::Connection::open(store.chat_path(&session.id)?.unwrap())?;
        insert_context_checkpoint(&connection, &checkpoint("first", &messages[69]))?;
    }
    assert!(store.compress_cold_messages(&session.id)? > 40);
    let connection = rusqlite::Connection::open(store.chat_path(&session.id)?.unwrap())?;
    connection.execute(
        "UPDATE messages SET data='unreadable covered body' WHERE message_id=?1",
        [&messages[0].id],
    )?;
    drop(connection);
    assert!(store.messages(&session.id).is_err());
    let mut headers = Vec::new();
    store.for_each_message_header(&session.id, |_, message| {
        assert!(message.content.is_empty());
        assert!(message.provider_state.is_none());
        assert!(
            message
                .tool_calls
                .iter()
                .all(|call| call.name.is_empty() && call.arguments.is_null())
        );
        headers.push(message);
        Ok(())
    })?;
    assert_eq!(headers.len(), 80);
    assert_eq!(headers[2].tool_calls[0].id, call().id);
    assert_eq!(headers[3].tool_call_id.as_deref(), Some(call().id.as_str()));
    let connection = rusqlite::Connection::open(store.chat_path(&session.id)?.unwrap())?;
    insert_context_checkpoint(&connection, &checkpoint("next", &messages[79]))?;
    drop(connection);
    assert_eq!(store.context_checkpoint(&session.id)?.unwrap().id, "next");
    Ok(())
}
