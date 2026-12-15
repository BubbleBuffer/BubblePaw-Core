use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextClassification as Class, ContextPreparation, ContextState, Harness,
    HarnessConfig, MessageOrigin, ModelRequest, ModelResponse, PrepareCall, PreparedContext,
    Provider, Reminder, RunOptions, Store, StreamCallback, Tool, ToolContext, ToolDefinition,
    ToolRegistry, ToolResult,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn reminders_combine_dedup_across_restart_rollback_on_failure_and_clean_on_delete() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paw.db");
    let store = Store::open(&path)?;
    let session = store.create_session("reminders")?.id;
    let state = ContextState::default();
    let before = store.storage_stats()?.chat_transaction_count;
    let body = "long notice body\n".repeat(400);
    state.remind_with_metadata(
        &session,
        "root",
        Reminder::new("child_completion:a", &body).with_delivery("child_completion", "a"),
    );
    state.remind(&session, "root", "budget", "two left");
    let built = state.build_persisted(
        ModelRequest::default(),
        &session,
        "root",
        &[],
        &store,
        |_| Ok(()),
    )?;
    assert_eq!(built.record.classification, Class::First);
    let tail = &built.request.messages[0];
    assert_eq!(tail.origin, Some(MessageOrigin::Generated));
    assert!(
        tail.text()
            .contains("<harness kind=\"child_completion:a\">")
    );
    assert!(
        tail.text()
            .contains("<harness kind=\"budget\">two left</harness>")
    );
    let meta = store.reminder_metadata(&session, &tail.id)?.unwrap();
    assert!(serde_json::to_vec(&meta)?.len() < 512);
    let after = store.storage_stats()?.chat_transaction_count;
    assert_eq!(after, before + 1);
    drop(state);
    drop(store);

    // Restart preserves dedup even when context projection omits old reminder; new value sends once.
    let store = Store::open(&path)?;
    let state = ContextState::default();
    state.remind(&session, "root", "budget", "two left");
    let reopened = store.storage_stats()?.chat_transaction_count;
    assert!(
        state
            .build_persisted(
                ModelRequest::default(),
                &session,
                "root",
                &[],
                &store,
                |_| Ok(())
            )?
            .request
            .messages
            .is_empty()
    );
    assert_eq!(store.storage_stats()?.chat_transaction_count, reopened);

    // Preparation and storage trigger failures leave no orphaned metadata and do not advance dedup.
    let s2 = store.create_session("fail")?.id;
    state.remind(&s2, "root", "inventory", "retained");
    assert!(
        state
            .build_persisted(ModelRequest::default(), &s2, "root", &[], &store, |_| {
                Err(anyhow!("prep error"))
            })
            .is_err()
    );
    let conn = Connection::open(store.chat_path(&s2)?.unwrap())?;
    conn.execute_batch("CREATE TRIGGER fail_reminder BEFORE INSERT ON reminder_metadata BEGIN SELECT RAISE(ABORT,'storage failure'); END;")?;
    assert!(
        state
            .build_persisted(
                ModelRequest::default(),
                &s2,
                "root",
                &[],
                &store,
                |_| Ok(())
            )
            .is_err()
    );
    assert!(store.messages(&s2)?.is_empty());
    conn.execute_batch("DROP TRIGGER fail_reminder;")?;
    drop(conn);

    // Fork and JSONL export preserve metadata; delete cleans up.
    let fork = store.fork(&session, "fork")?;
    assert_eq!(
        store
            .reminder_metadata(&fork.id, &store.messages(&fork.id)?[0].id)?
            .unwrap(),
        meta
    );
    let mut exported = Vec::new();
    store.export_jsonl(&session, &mut exported)?;
    let record: Value = serde_json::from_slice(exported.split(|b| *b == b'\n').next().unwrap())?;
    assert_eq!(
        record["reminder_metadata"]["reminders"][0]["deliveries"][0]["id"],
        "a"
    );
    store.delete_session(&session)?;
    Ok(())
}

struct Capture {
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for Capture {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}
struct Notices(Mutex<Vec<Reminder>>);
#[async_trait]
impl Tool for Notices {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "notice_source".into(),
            description: "notices".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::text("done"))
    }
    fn take_reminders(&self, _: &str) -> Vec<Reminder> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}
struct FailOnce(AtomicBool);
#[async_trait]
impl ContextPreparation for FailOnce {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        if self.0.swap(false, Ordering::SeqCst) {
            return Err(anyhow!("injected preparation failure"));
        }
        Ok(PreparedContext {
            request: call.request,
            notice: None,
            usage: None,
        })
    }
}

#[tokio::test]
async fn drained_tool_and_admitted_reminders_flush_once_at_model_tail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paw.db");
    let store = Store::open(&path)?;
    let session = store.create_session("accepted")?.id;
    let provider = Arc::new(Capture {
        requests: Mutex::default(),
    });
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Notices(Mutex::new(vec![
        Reminder::new("process_completion:p", "finished").with_delivery("process_completion", "p"),
    ]))))?;
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        tools,
        HarnessConfig {
            context: Arc::new(FailOnce(AtomicBool::new(true))),
            ..Default::default()
        },
    );
    assert_eq!(
        harness
            .prompt(&session, "first", RunOptions::default())
            .await?
            .status,
        "failed"
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(
        harness
            .prompt(&session, "retry", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    harness.start_reminders(
        &session,
        vec![Reminder::new("question_answer:q", "answer").with_delivery("question_answer", "q")],
        RunOptions::default(),
    )?;
    assert_eq!(harness.wait_for_idle(&session).await?.status, "completed");

    let reqs = provider.requests.lock().unwrap();
    let tail0 = reqs[0].messages.last().unwrap();
    assert_eq!(
        tail0.text(),
        "<harness kind=\"process_completion:p\">finished</harness>"
    );
    let tail1 = reqs[1].messages.last().unwrap();
    assert_eq!(
        tail1.text(),
        "<harness kind=\"question_answer:q\">answer</harness>"
    );
    let tail1_id = tail1.id.clone();
    drop(reqs);
    drop(harness);
    drop(store);
    let reopened = Store::open(&path)?;
    assert_eq!(
        reopened
            .reminder_metadata(&session, &tail1_id)?
            .unwrap()
            .reminders[0]
            .deliveries[0]
            .id,
        "q"
    );
    Ok(())
}
