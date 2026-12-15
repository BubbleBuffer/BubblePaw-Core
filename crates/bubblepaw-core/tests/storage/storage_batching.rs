use crate::support::{ScriptProvider, call, calls_reply, reply, stored_text};
use anyhow::Result;
use bubblepaw_core::{
    Approval, Harness, HarnessConfig, ModelResponse, RunOptions, Store, Tool, ToolContext,
    ToolDefinition, ToolRegistry, ToolResult,
};
use rusqlite::Connection;
use serde_json::json;
use std::sync::Arc;

struct VerifyMarker(std::path::PathBuf);
#[async_trait::async_trait]
impl Tool for VerifyMarker {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "verify_marker".into(),
            description: "Synthetic boundary check".into(),
            input_schema: json!({"type":"object"}),
            read_only: false,
            approval: Approval::None,
        }
    }
    async fn invoke(&self, context: ToolContext, _: serde_json::Value) -> Result<ToolResult> {
        let conn =
            Connection::open_with_flags(&self.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let state: String = conn.query_row(
            "SELECT state FROM effects WHERE id=?1",
            [&context.invocation_id],
            |row| row.get(0),
        )?;
        assert_eq!(state, "dispatched");
        let calls: i64 = conn.query_row(
            "SELECT COUNT(*) FROM message_tool_calls WHERE session_id=?1 AND call_id='native-effect'",
            [&context.session_id],
            |row| row.get(0),
        )?;
        assert_eq!(calls, 1);
        let usage: i64 = conn.query_row(
            "SELECT COUNT(*) FROM request_usage WHERE session_id=?1 AND run_id=?2",
            [&context.session_id, &context.run_id],
            |row| row.get(0),
        )?;
        assert_eq!(usage, 1, "model request must be durable before dispatch");
        Ok(ToolResult::text("marker verified"))
    }
}

#[tokio::test]
async fn single_allow_turn_commits_five_times_and_dispatches_after_record_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("native boundary")?;
    let chat = store.chat_path(&session.id)?.unwrap();
    let provider = ScriptProvider::new([
        calls_reply(vec![call("native-effect", "verify_marker", json!({}))]),
        reply("finished"),
    ]);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(VerifyMarker(chat)))?;
    let harness = Harness::new(store.clone(), provider, tools, HarnessConfig::default());
    let before = store.storage_stats()?;
    let run = harness
        .prompt(&session.id, "check the marker", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed");
    let after = store.storage_stats()?;
    assert_eq!(
        after.chat_transaction_count - before.chat_transaction_count,
        4
    );
    assert_eq!(
        after.serving_transaction_count - before.serving_transaction_count,
        1
    );
    assert_eq!(
        after.catalog_transaction_count - before.catalog_transaction_count,
        0
    );
    assert_eq!(after.transaction_count - before.transaction_count, 5);
    assert_eq!(store.messages(&session.id)?.len(), 4);
    let usage = store.request_usage()?;
    assert_eq!(usage.len(), 2);
    assert!(
        usage
            .iter()
            .all(|row| row.run_id.as_deref() == Some(run.id.as_str()))
    );
    Ok(())
}

#[tokio::test]
async fn routine_idle_bounds_wal_and_explicit_checkpoint_truncates_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("bounded WAL")?;
    let body = "Synthetic retained reply. ".repeat(1000);
    let provider = ScriptProvider::new((0..10).map(|_| reply(&body)).collect::<Vec<_>>());
    let harness = Harness::new(
        store.clone(),
        provider,
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let paths = [
        store.chat_path(&session.id)?.unwrap(),
        dir.path().join("serving.db"),
        dir.path().join("catalog.db"),
    ];
    let wal_size = |path: &std::path::Path| {
        std::fs::metadata(format!("{}-wal", path.display())).map_or(0, |m| m.len())
    };
    for index in 0..10 {
        assert_eq!(
            harness
                .prompt(
                    &session.id,
                    format!("Synthetic input {index}"),
                    RunOptions::default()
                )
                .await?
                .status,
            "completed"
        );
        for path in &paths {
            assert!(
                wal_size(path) < 1_048_576,
                "WAL unbounded: {}",
                path.display()
            );
        }
    }
    assert_eq!(store.messages(&session.id)?.len(), 20);
    store.idle_checkpoint()?;
    assert!(paths.iter().all(|path| wal_size(path) == 0));
    Ok(())
}

#[tokio::test]
async fn rejected_operational_copy_marks_journal_gap_without_losing_messages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("projection failure")?;
    let serving = Connection::open(dir.path().join("serving.db"))?;
    serving.execute_batch("CREATE TRIGGER reject_resolved_input BEFORE INSERT ON inputs BEGIN SELECT RAISE(ABORT,'synthetic metadata failure'); END;")?;
    let harness = Harness::new(
        store.clone(),
        ScriptProvider::new([reply("ok")]),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let mut events = harness.subscribe();
    let run = harness
        .prompt(
            &session.id,
            "accepted despite failure",
            RunOptions::default(),
        )
        .await?;
    assert_eq!(run.status, "completed");
    assert_eq!(
        store.messages(&session.id)?[0].text(),
        "accepted despite failure"
    );
    assert!(!harness.can_resume_from(0));
    let first = events.try_recv()?;
    assert!(!first.durable);
    assert!(harness.pruned_through() >= first.sequence);
    Ok(())
}

struct PendingModel;
#[async_trait::async_trait]
impl bubblepaw_core::Provider for PendingModel {
    async fn generate(
        &self,
        _: bubblepaw_core::ModelRequest,
        _: bubblepaw_core::StreamCallback,
        _: bubblepaw_core::CancellationToken,
    ) -> Result<ModelResponse> {
        std::future::pending().await
    }
}

#[tokio::test]
#[ignore = "subprocess crash fixture; invoked only by its parent test"]
async fn abrupt_journal_child() -> Result<()> {
    let directory = std::env::var("BUBBLEPAW_BATCH_CRASH_DIR")?;
    let store = Store::open_data_dir(&directory)?;
    let session = store.create_session("crash fixture")?;
    let harness = Harness::new(
        store,
        Arc::new(PendingModel),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    harness.start(&session.id, "durably accepted input", RunOptions::default())?;
    let pending = std::path::Path::new(&directory).join("ready.part");
    std::fs::write(
        &pending,
        serde_json::to_vec(&json!({"session":session.id,"sequence":harness.last_sequence()}))?,
    )?;
    std::fs::rename(pending, std::path::Path::new(&directory).join("ready.json"))?;
    std::future::pending::<()>().await;
    Ok(())
}

#[tokio::test]
async fn abrupt_loss_of_buffered_events_never_reuses_a_client_sequence() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "storage_batching::abrupt_journal_child",
            "--ignored",
        ])
        .env("BUBBLEPAW_BATCH_CRASH_DIR", dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let ready = dir.path().join("ready.json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.is_file() && std::time::Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            anyhow::bail!("Crash child exited before admission");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    if !ready.is_file() {
        child.kill()?;
        child.wait()?;
        anyhow::bail!("Crash child admission timed out");
    }
    child.kill()?;
    child.wait()?;
    let admitted: serde_json::Value = serde_json::from_slice(&std::fs::read(ready)?)?;
    let session = admitted["session"].as_str().unwrap();
    let cursor = admitted["sequence"].as_u64().unwrap();
    let store = Store::open_data_dir(dir.path())?;
    assert_eq!(store.messages(session)?[0].text(), "durably accepted input");
    let provider = ScriptProvider::new((0..4).map(|_| reply("ok")));
    let harness = Harness::new(
        store,
        provider,
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    assert!(harness.last_sequence() > cursor);
    for _ in 0..4 {
        assert_eq!(
            harness
                .prompt(session, "new turn", RunOptions::default())
                .await?
                .status,
            "completed"
        );
        assert!(!harness.can_resume_from(cursor));
    }
    assert!(
        harness
            .events_after(cursor, Some(session), 1000)?
            .iter()
            .all(|event| event.sequence > cursor)
    );
    Ok(())
}

#[tokio::test]
async fn missing_both_projections_uses_exact_js_safe_sequences() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let session;
    {
        let store = Store::open_data_dir(dir.path())?;
        session = store.create_session("lost projections")?.id;
        store.append_batch(&[stored_text(&session, "history", "surviving history")])?;
    }
    std::fs::remove_file(dir.path().join("catalog.db"))?;
    std::fs::remove_file(dir.path().join("serving.db"))?;
    let store = Store::open_data_dir(dir.path())?;
    let harness = Harness::new(
        store,
        ScriptProvider::new([reply("ok")]),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    let floor = harness.last_sequence();
    assert!(floor > 1 << 32 && floor < 1 << 53);
    assert_eq!(
        harness
            .prompt(&session, "continue", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    for event in harness.events_after(floor, Some(&session), 10)? {
        assert_eq!((event.sequence as f64) as u64, event.sequence);
    }
    Ok(())
}
