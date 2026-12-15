use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextPreparation, ContextStrategy, Harness, HarnessConfig, Message,
    ModelRequest, ModelResponse, PrepareCall, PrepareMode, PreparedContext, Provider, Role,
    RunOptions, Store, StreamCallback, ToolCall, ToolRegistry,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

fn message(session: &str, id: &str, role: Role) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(format!("content of {id}")),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "2026-10-15T00:00:00Z".into(),
        ..Default::default()
    }
}

#[test]
fn fork_at_copies_inclusive_history_and_rejects_invalid_or_effect_boundaries() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for store in [Store::in_memory()?, Store::open_data_dir(directory.path())?] {
        let source = store.create_session_with_strategy("source", ContextStrategy::Classical)?;
        let other =
            store.create_session_with_parent("other", ContextStrategy::Lcm, Some(&source.id))?;
        let first = message(&source.id, "first", Role::User);
        let mut cutoff = message(&source.id, "cutoff", Role::Assistant);
        cutoff.provider_state = Some(json!({"signature":"preserved"}));
        let last = message(&source.id, "last", Role::User);
        store.append_batch(&[
            first.clone(),
            message(&other.id, "foreign", Role::User),
            cutoff.clone(),
            last.clone(),
        ])?;
        let original = store.messages(&source.id)?;
        let fork = store.fork_at(&source.id, &cutoff.id, "branch")?;
        assert_eq!(fork.parent_cutoff, Some(2));
        assert_eq!(fork.context_strategy, ContextStrategy::Classical);
        let copied = store.messages(&fork.id)?;
        assert_eq!(copied.len(), 2);
        assert_eq!(store.messages(&source.id)?, original);
        assert!(store.context_view(&fork.id)?.is_none());
        assert!(store.context_checkpoint(&fork.id)?.is_none());
        assert_eq!(store.fork(&source.id, "full")?.parent_cutoff, Some(3));
        if store.chat_path(&source.id)?.is_some() {
            store.idle_checkpoint()?;
            let fork_id = fork.id;
            drop(store);
            let reopened = Store::open_data_dir(directory.path())?;
            assert_eq!(reopened.messages(&fork_id)?, copied);
            assert_eq!(reopened.session(&fork_id)?.parent_cutoff, Some(2));
        }
    }

    // Invalid, foreign, incomplete tool boundary, and dispatched effects all refused.
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let source = store.create_session("source")?;
    let foreign = store.create_session("foreign")?;
    let mut calls = message(&source.id, "calls", Role::Assistant);
    calls.tool_calls = ["one", "two"]
        .into_iter()
        .map(|id| ToolCall {
            id: id.into(),
            name: "synthetic".into(),
            arguments: json!({}),
        })
        .collect();
    let mut one = message(&source.id, "result-one", Role::Tool);
    one.tool_call_id = Some("one".into());
    let mut two = message(&source.id, "result-two", Role::Tool);
    two.tool_call_id = Some("two".into());
    store.append_batch(&[
        message(&source.id, "user", Role::User),
        calls,
        one,
        two,
        message(&foreign.id, "foreign-message", Role::User),
    ])?;
    for cutoff in ["missing", "foreign-message", "calls", "result-one"] {
        assert!(store.fork_at(&source.id, cutoff, "invalid").is_err());
    }
    assert_eq!(
        store
            .fork_at(&source.id, "result-two", "resolved")?
            .parent_cutoff,
        Some(4)
    );

    rusqlite::Connection::open(store.chat_path(&source.id)?.unwrap())?.execute(
        "INSERT INTO effects(id,session_id,run_id,call_id,state,detail) VALUES('effect',?1,'run','call','dispatched','{}')",
        [&source.id],
    )?;
    assert_eq!(
        store
            .fork_at(&source.id, "user", "unsafe")
            .unwrap_err()
            .to_string(),
        "Cannot fork with active background effects"
    );
    Ok(())
}

#[derive(Default)]
struct Blocking {
    compacting: Notify,
}
#[async_trait]
impl Provider for Blocking {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        cancellation.cancelled().await;
        anyhow::bail!("cancelled")
    }
}
#[async_trait]
impl ContextPreparation for Blocking {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        if call.mode == PrepareMode::Request {
            return Ok(PreparedContext {
                request: call.request,
                notice: None,
                usage: None,
            });
        }
        self.compacting.notify_one();
        call.cancellation.cancelled().await;
        anyhow::bail!("cancelled")
    }
}

#[tokio::test]
async fn fork_at_retains_active_run_and_compaction_guards() -> Result<()> {
    let blocking = Arc::new(Blocking::default());
    let store = Store::in_memory()?;
    let harness = Harness::new(
        store.clone(),
        blocking.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context: blocking.clone(),
            ..Default::default()
        },
    );
    let source = store.create_session("source")?;
    store.append_batch(&[message(&source.id, "cutoff", Role::User)])?;
    harness.start(&source.id, "block", RunOptions::default())?;
    assert_eq!(
        store
            .fork_at(&source.id, "cutoff", "busy")
            .unwrap_err()
            .to_string(),
        "Cannot fork an active session"
    );
    harness.cancel(&source.id);
    tokio::time::timeout(Duration::from_secs(5), harness.wait_for_idle(&source.id)).await??;
    let compacting = {
        let (harness, sid) = (harness.clone(), source.id.clone());
        tokio::spawn(async move { harness.compact_session(&sid, None).await })
    };
    tokio::time::timeout(Duration::from_secs(5), blocking.compacting.notified()).await?;
    assert_eq!(
        store
            .fork_at(&source.id, "cutoff", "busy")
            .unwrap_err()
            .to_string(),
        "Cannot fork a session during compaction"
    );
    harness.cancel(&source.id);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), compacting)
            .await??
            .is_err()
    );
    assert!(store.fork_at(&source.id, "cutoff", "idle").is_ok());
    Ok(())
}
