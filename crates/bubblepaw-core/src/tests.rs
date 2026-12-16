use super::*;
use std::{sync::Mutex, time::Duration};
use tokio::sync::Notify;

#[path = "tests_context_views.rs"]
mod context_views;
#[path = "tests_harness_reopen.rs"]
mod harness_reopen;
#[path = "tests_harness.rs"]
mod harness_tests;
#[path = "tests_policy.rs"]
mod policy;

fn answer(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        ..Default::default()
    }
}
fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "native".into(),
        arguments: serde_json::json!({"value":"host value"}),
    }
}

#[test]
fn context_view_masks_and_clips_only_canonical_raw_tool_records() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("tools")?;
    let foreign = store.create_session("foreign tools")?;
    let assistant = Message {
        id: id(),
        session_id: session.id.clone(),
        role: Role::Assistant,
        origin: None,
        content: crate::text_blocks(String::new()),
        tool_calls: vec![call("raw-call")],
        tool_call_id: None,
        provider_state: None,
        created_at: now(),
        ..Default::default()
    };
    let output = Message {
        id: id(),
        role: Role::Tool,
        tool_calls: Vec::new(),
        tool_call_id: Some("raw-call".into()),
        content: crate::text_blocks("complete tool output"),
        ..assistant.clone()
    };
    store.append(&assistant)?;
    store.append(&output)?;
    let foreign_assistant = Message {
        id: id(),
        session_id: foreign.id.clone(),
        tool_calls: vec![call("foreign-call")],
        ..assistant.clone()
    };
    let foreign_output = Message {
        id: id(),
        session_id: foreign.id.clone(),
        tool_call_id: Some("foreign-call".into()),
        ..output.clone()
    };
    store.append(&foreign_assistant)?;
    store.append(&foreign_output)?;
    let saved = ContextView {
        session_id: session.id.clone(),
        frontier: None,
        system_prompt: "Frozen instructions".into(),
        prefix: Vec::new(),
        masked_tool_output_ids: vec![output.id.clone()],
        clipped_tool_call_ids: vec!["raw-call".into()],
        created_at: now(),
        threshold: 200_000,
        budget: 100_000,
        tokens: 20,
        blocks: Vec::new(),
        blocks_estimated: true,
    };
    let before = store.storage_stats()?.transaction_count;
    store.save_context_view(&saved)?;
    let baseline = serde_json::to_value(&saved)?;
    let mut initial_shape = baseline.clone();
    initial_shape
        .as_object_mut()
        .unwrap()
        .remove("system_prompt");
    assert!(
        serde_json::from_value::<ContextView>(initial_shape)?
            .system_prompt
            .is_empty()
    );
    assert_eq!(
        serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
        baseline
    );
    for bad in [
        ContextView {
            masked_tool_output_ids: vec![foreign_output.id.clone()],
            ..saved.clone()
        },
        ContextView {
            clipped_tool_call_ids: vec!["foreign-call".into()],
            ..saved.clone()
        },
        ContextView {
            masked_tool_output_ids: vec![assistant.id.clone()],
            ..saved.clone()
        },
    ] {
        assert!(store.save_context_view(&bad).is_err());
        assert_eq!(store.storage_stats()?.transaction_count, before + 1);
        assert_eq!(
            serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
            baseline
        );
    }
    assert!(store.message_seq(&foreign.id, &output.id).is_err());
    assert!(
        store
            .context_view_frontier_message_id(
                &foreign.id,
                Some(store.message_seq(&session.id, &output.id)?)
            )
            .is_err()
    );
    store.save_context_checkpoint(&ContextCheckpoint {
        files_touched: Vec::new(),
        id: id(),
        session_id: session.id.clone(),
        through_message_id: output.id.clone(),
        model: "fixture".into(),
        summary: "legacy fixture".into(),
        created_at: now(),
        usage: None,
    })?;
    let frontier = Some(store.message_seq(&session.id, &output.id)?);
    for bad in [
        ContextView {
            frontier,
            clipped_tool_call_ids: Vec::new(),
            ..saved.clone()
        },
        ContextView {
            frontier,
            masked_tool_output_ids: Vec::new(),
            ..saved.clone()
        },
    ] {
        assert!(store.save_context_view(&bad).is_err());
        assert_eq!(
            serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
            baseline
        );
    }
    let legacy_view = ContextView {
        frontier,
        masked_tool_output_ids: Vec::new(),
        clipped_tool_call_ids: Vec::new(),
        ..saved
    };
    store.save_context_view(&legacy_view)?;
    assert_eq!(
        store.messages(&session.id)?[1].text(),
        "complete tool output"
    );
    Ok(())
}

struct SnapshotProjectionProvider {
    projected: Option<usize>,
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for SnapshotProjectionProvider {
    fn estimate_input_tokens(
        &self,
        _: &ModelRequest,
        _: &dyn Fn(&Value) -> usize,
    ) -> Result<Option<usize>> {
        Ok(self.projected)
    }
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        Ok(answer("done"))
    }
}
#[derive(Default)]
struct CapturedProjectionContext {
    entered: Notify,
    release: Notify,
    estimates: Mutex<Vec<usize>>,
}
impl CapturedProjectionContext {
    async fn bound(
        &self,
        request: ModelRequest,
        provider: Arc<dyn Provider>,
    ) -> Result<PreparedContext> {
        self.entered.notify_one();
        self.release.notified().await;
        let projected = provider
            .estimate_input_tokens(&request, &|_| 1)?
            .unwrap_or(1);
        self.estimates.lock().unwrap().push(projected);
        anyhow::ensure!(projected <= 100, "captured provider exceeds fit budget");
        Ok(PreparedContext {
            request,
            notice: Some("bound snapshot".into()),
            usage: None,
        })
    }
}
#[async_trait]
impl ContextPreparation for CapturedProjectionContext {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        self.bound(call.request, call.provider).await
    }
}

#[tokio::test]
async fn manual_compaction_uses_its_captured_provider_across_reload() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("manual bound provider")?;
    let old = Arc::new(SnapshotProjectionProvider {
        projected: Some(80),
        requests: Mutex::default(),
    });
    let new = Arc::new(SnapshotProjectionProvider {
        projected: None,
        requests: Mutex::default(),
    });
    let selected = Arc::new(Mutex::new(old.clone() as Arc<dyn Provider>));
    let resolve = selected.clone();
    let context = Arc::new(CapturedProjectionContext::default());
    let agent = Harness::new(
        store,
        old,
        ToolRegistry::new(),
        HarnessConfig {
            context: context.clone(),
            provider_resolver: Some(Arc::new(move || {
                ("test".into(), resolve.lock().unwrap().clone())
            })),
            ..Default::default()
        },
    );
    let compact = tokio::spawn(async move { agent.compact_session(&session.id, None).await });
    context.entered.notified().await;
    *selected.lock().unwrap() = new;
    context.release.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), compact).await???,
        Some("bound snapshot".into())
    );
    assert_eq!(*context.estimates.lock().unwrap(), vec![80]);
    Ok(())
}

#[test]
fn context_strategy_roundtrips_and_is_fixed_on_resume_and_fork() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("strategies.sqlite");
    let store = Store::open(&path)?;
    let mut sessions = Vec::new();
    for (strategy, serialized) in [
        (ContextStrategy::Lcm, "lcm"),
        (ContextStrategy::Classical, "classical"),
    ] {
        let session = store.create_session_with_strategy(serialized, strategy)?;
        assert_eq!(
            serde_json::to_value(&session)?["context_strategy"],
            serialized
        );
        let before = store.storage_stats()?.transaction_count;
        store.ensure_context_strategy(&session.id, strategy)?;
        let other = if strategy == ContextStrategy::Lcm {
            ContextStrategy::Classical
        } else {
            ContextStrategy::Lcm
        };
        assert!(store.ensure_context_strategy(&session.id, other).is_err());
        assert_eq!(store.storage_stats()?.transaction_count, before);
        assert_eq!(
            store
                .rename_session(&session.id, "renamed")?
                .context_strategy,
            strategy
        );
        let fork = store.fork(&session.id, "fork")?;
        assert_eq!(fork.context_strategy, strategy);
        assert!(store.context_view(&fork.id)?.is_none());
        assert!(store.context_checkpoint(&fork.id)?.is_none());
        sessions.push(session);
    }
    assert_eq!(
        store.create_session("default")?.context_strategy,
        ContextStrategy::Lcm
    );
    assert!(
        store
            .ensure_context_strategy("missing", ContextStrategy::Lcm)
            .is_err()
    );
    drop(store);
    let reopened = Store::open(&path)?;
    for session in sessions {
        assert_eq!(
            reopened.session(&session.id)?.context_strategy,
            session.context_strategy
        );
    }
    assert_eq!(reopened.storage_stats()?.chat_transaction_count, 0);
    Ok(())
}

#[test]
fn legacy_session_and_checkpoint_default_without_rewriting_archive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-policy.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("legacy")?;
    let message = Store::message(&session.id, Role::User, "original".into());
    store.append(&message)?;
    store.save_context_checkpoint(&ContextCheckpoint {
        id: id(),
        session_id: session.id.clone(),
        through_message_id: message.id.clone(),
        model: "old-summary".into(),
        summary: "Legacy summary".into(),
        files_touched: Vec::new(),
        created_at: now(),
        usage: None,
    })?;
    let record_path = store.chat_path(&session.id)?.unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&record_path)?;
    conn.execute(
        "UPDATE sessions SET data=json_remove(data,'$.context_strategy') WHERE id=?1",
        [&session.id],
    )?;
    conn.execute("UPDATE context_checkpoints SET data=json_remove(data,'$.files_touched') WHERE session_id=?1", [&session.id])?;
    let originals: (String, String, String) = conn.query_row(
        "SELECT s.data,c.data,m.data FROM sessions s JOIN context_checkpoints c ON c.session_id=s.id JOIN messages m ON m.session_id=s.id WHERE s.id=?1",
        [&session.id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?;
    drop(conn);
    let reopened = Store::open(&path)?;
    assert_eq!(
        reopened.session(&session.id)?.context_strategy,
        ContextStrategy::Lcm
    );
    assert!(
        reopened
            .context_checkpoint(&session.id)?
            .unwrap()
            .files_touched
            .is_empty()
    );
    reopened.ensure_context_strategy(&session.id, ContextStrategy::Lcm)?;
    assert!(
        reopened
            .ensure_context_strategy(&session.id, ContextStrategy::Classical)
            .is_err()
    );
    assert_eq!(reopened.storage_stats()?.chat_transaction_count, 0);
    let conn = rusqlite::Connection::open(&record_path)?;
    let after: (String, String, String) = conn.query_row(
        "SELECT s.data,c.data,m.data FROM sessions s JOIN context_checkpoints c ON c.session_id=s.id JOIN messages m ON m.session_id=s.id WHERE s.id=?1",
        [&session.id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?;
    assert_eq!(after, originals);
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        17
    );
    Ok(())
}

#[test]
fn removed_context_strategy_is_rejected_without_rewriting_persisted_sessions() -> Result<()> {
    let error = serde_json::from_str::<ContextStrategy>("\"minimal\"").unwrap_err();
    assert!(error.to_string().contains("unknown variant `minimal`"));
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("removed-strategy.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("removed strategy fixture")?;
    let record_path = store.chat_path(&session.id)?.unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&record_path)?;
    conn.execute(
        "UPDATE sessions SET data=json_set(data,'$.context_strategy','minimal') WHERE id=?1",
        [&session.id],
    )?;
    let original: String = conn.query_row(
        "SELECT data FROM sessions WHERE id=?1",
        [&session.id],
        |row| row.get(0),
    )?;
    drop(conn);
    assert!(
        Store::open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("unknown variant `minimal`")
    );
    let conn = rusqlite::Connection::open(&record_path)?;
    let after: String = conn.query_row(
        "SELECT data FROM sessions WHERE id=?1",
        [&session.id],
        |row| row.get(0),
    )?;
    assert_eq!(after, original);
    Ok(())
}

#[test]
fn classical_checkpoint_rejects_partial_tool_round_and_persists_file_trail() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session_with_strategy("classical", ContextStrategy::Classical)?;
    let mut assistant = Store::message(&session.id, Role::Assistant, String::new());
    assistant.tool_calls = vec![call("complete")];
    store.append(&assistant)?;
    let mut checkpoint = ContextCheckpoint {
        id: id(),
        session_id: session.id.clone(),
        through_message_id: assistant.id.clone(),
        model: "summary".into(),
        summary: "rolling summary".into(),
        files_touched: vec!["src/main.rs".into()],
        created_at: now(),
        usage: None,
    };
    let before = store.storage_stats()?.transaction_count;
    assert!(store.save_context_checkpoint(&checkpoint).is_err());
    assert_eq!(store.storage_stats()?.transaction_count, before);
    assert!(store.context_checkpoint(&session.id)?.is_none());
    let mut output = Store::message(&session.id, Role::Tool, "complete result".into());
    output.tool_call_id = Some("complete".into());
    store.append(&output)?;
    assert!(store.save_context_checkpoint(&checkpoint).is_err());
    checkpoint.through_message_id = output.id;
    store.save_context_checkpoint(&checkpoint)?;
    assert_eq!(
        store
            .context_checkpoint(&session.id)?
            .unwrap()
            .files_touched,
        vec!["src/main.rs"]
    );
    Ok(())
}
