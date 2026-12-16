use crate::test_support::{FakeTool, ScriptProvider, answer, call, calls_reply, simple_harness};
use crate::*;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn tool_loop_persists_provider_state_bounds_results_and_validates_args_without_echo()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("tool loop")?;
    let guarded = Arc::new(FakeTool::new("guarded", true).as_ref().clone_with_schema(
        json!({"type":"object","properties":{"count":{"type":"integer","minimum":1}},"required":["count"],"additionalProperties":false}),
    ));
    let nested_tool = Arc::new(FakeTool::new("nested", true).as_ref().clone_with_schema(json!({
        "type":"object",
        "properties":{
            "items":{"type":"array","items":{"type":"object","properties":{"offset":{"type":"integer"}},"additionalProperties":false}},
            "empty":{"type":"object","additionalProperties":false}
        },
        "additionalProperties":false
    })));
    let union_tool = Arc::new(FakeTool::new("command_input", true).as_ref().clone_with_schema(json!({
        "type":"object","properties":{"command":{"oneOf":[{"type":"string"},{"type":"object"}]}},"required":["command"],"additionalProperties":false
    })));
    let big = Arc::new(
        FakeTool::new("native", false)
            .as_ref()
            .clone_with_output(&"猫".repeat(1000)),
    );
    let mut tools = ToolRegistry::new();
    tools.register_host(guarded.clone())?;
    tools.register_host(nested_tool.clone())?;
    tools.register(union_tool.clone())?;
    tools.register(big.clone())?;

    for (tool, input, valid_msg) in [
        (
            "guarded",
            json!({"count":1,"typo":"private-value"}),
            "Valid arguments: count.",
        ),
        (
            "guarded",
            json!({"typo":"private-value"}),
            "Valid arguments: count.",
        ),
        (
            "nested",
            json!({"items":[{"typo":"private-value"}]}),
            "Valid arguments: offset.",
        ),
        (
            "nested",
            json!({"empty":{"typo":1}}),
            "Valid arguments: (none).",
        ),
    ] {
        let err = tools.validate(tool, &input).unwrap_err().to_string();
        assert!(
            err.contains(valid_msg) && !err.contains("private-value"),
            "{err}"
        );
    }
    assert_eq!(guarded.count(), 0);

    let provider = ScriptProvider::new(vec![
        ModelResponse {
            text: "Using.".into(),
            tool_calls: vec![
                call("c1", "native", json!({})),
                call("bad-u", "command_input", json!({"command":123})),
            ],
            provider_state: Some(json!({"opaque":[{"type":"reasoning","id":"r"}]})),
            ..Default::default()
        },
        calls_reply(vec![call(
            "ok-u",
            "command_input",
            json!({"command":"echo ok"}),
        )]),
        answer("Finished."),
    ]);
    let agent = Harness::new(
        store.clone(),
        provider.clone(),
        tools,
        HarnessConfig {
            max_tool_result_bytes: 400,
            ..Default::default()
        },
    );
    let run = agent
        .prompt(&session.id, "Start", RunOptions::default())
        .await?;
    assert_eq!(
        (run.status.as_str(), run.text.as_deref()),
        ("completed", Some("Finished."))
    );
    assert_eq!((big.count(), union_tool.count()), (1, 1));
    let reqs = provider.requests();
    assert!(reqs[1].messages[1].provider_state.is_some());
    let tool_results = &reqs[1].messages[2..4];
    assert!(
        tool_results
            .iter()
            .any(|m| m.is_error && m.text().contains("string or object"))
    );
    assert!(
        tool_results
            .iter()
            .any(|m| !m.is_error && m.text().contains('猫') && m.text().len() <= 400)
    );
    drop((agent, store));

    let reopened = Store::open(&path)?;
    assert_eq!(reopened.messages(&session.id)?.len(), 7);
    assert!(reopened.run(&run.id)?.text.is_none());
    Ok(())
}

#[tokio::test]
async fn read_only_and_mutating_tool_calls_run_one_at_a_time() -> Result<()> {
    struct BarrierTool {
        active: AtomicUsize,
        max_active: AtomicUsize,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Tool for BarrierTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "ro".into(),
                description: "ro".into(),
                input_schema: json!({"type":"object"}),
                read_only: true,
                approval: Approval::None,
            }
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolResult::text("ro"))
        }
    }
    struct SeqTool {
        active: AtomicUsize,
        max_active: AtomicUsize,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Tool for SeqTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "rw".into(),
                description: "rw".into(),
                input_schema: json!({"type":"object"}),
                read_only: false,
                approval: Approval::None,
            }
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolResult::text("rw"))
        }
    }
    let store = Store::in_memory()?;
    let session = store.create_session("parallel vs seq")?;
    let ro = Arc::new(BarrierTool {
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
    });
    let rw = Arc::new(SeqTool {
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
    });
    let mut tools = ToolRegistry::new();
    tools.register(ro.clone())?;
    tools.register(rw.clone())?;
    let provider = ScriptProvider::new(vec![
        calls_reply(vec![
            call("r1", "ro", json!({})),
            call("r2", "ro", json!({})),
        ]),
        calls_reply(vec![
            call("w1", "rw", json!({})),
            call("w2", "rw", json!({})),
        ]),
        answer("done"),
    ]);
    let agent = simple_harness(store, provider, tools);
    let run = tokio::time::timeout(
        Duration::from_secs(5),
        agent.prompt(&session.id, "go", RunOptions::default()),
    )
    .await??;
    assert_eq!(run.status, "completed");
    assert_eq!(
        (
            ro.calls.load(Ordering::SeqCst),
            rw.calls.load(Ordering::SeqCst),
            ro.max_active.load(Ordering::SeqCst),
            rw.max_active.load(Ordering::SeqCst)
        ),
        (2, 2, 1, 1)
    );
    Ok(())
}

#[tokio::test]
async fn stream_tokens_are_transient_and_events_are_bounded() -> Result<()> {
    struct Deltas(Store);
    #[async_trait]
    impl Provider for Deltas {
        async fn generate(
            &self,
            _: ModelRequest,
            on_text: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            let before = self.0.storage_stats()?.transaction_count;
            for _ in 0..20_000 {
                on_text(StreamEvent::TextDelta("x"));
            }
            assert_eq!(self.0.storage_stats()?.transaction_count, before);
            Ok(answer(&"x".repeat(20_000)))
        }
    }
    let store = Store::in_memory()?;
    let session = store.create_session("stream")?;
    let agent = Harness::new(
        store.clone(),
        Arc::new(Deltas(store.clone())),
        ToolRegistry::new(),
        HarnessConfig {
            max_paragraph_bytes: 128,
            event_capacity: 65536,
            ..Default::default()
        },
    );
    let mut events = agent.subscribe();
    let before = store.storage_stats()?.transaction_count;
    assert_eq!(
        agent
            .prompt(&session.id, "hello", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert!(store.storage_stats()?.transaction_count - before <= 2);
    let (mut paragraphs, mut progress_bytes) = (0usize, 0usize);
    while let Ok(event) = events.try_recv() {
        match event.kind {
            EventKind::Paragraph { text } => {
                assert!(text.len() <= 128);
                paragraphs += 1;
            }
            EventKind::TextDelta { text } => {
                assert!(!event.durable);
                progress_bytes += text.len();
            }
            _ => {}
        }
    }
    assert!(paragraphs > 1 && paragraphs < 200 && progress_bytes == 20_000);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_preserves_partial_text_and_signals_the_run_token_before_the_hook()
-> Result<()> {
    struct PendingProvider(Arc<Notify>);
    #[async_trait]
    impl Provider for PendingProvider {
        async fn generate(
            &self,
            _: ModelRequest,
            on_text: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            on_text(StreamEvent::TextDelta("partial stream"));
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let store = Store::in_memory()?;
    let s1 = store.create_session("stop")?;
    let entered = Arc::new(Notify::new());
    let agent = simple_harness(
        store.clone(),
        Arc::new(PendingProvider(entered.clone())),
        ToolRegistry::new(),
    );
    let run = agent.start(&s1.id, "hi", RunOptions::default())?;
    entered.notified().await;
    assert!(agent.cancel(&s1.id));
    let fin = tokio::time::timeout(Duration::from_secs(2), agent.wait_for_idle(&s1.id)).await??;
    assert_eq!(
        (fin.id.as_str(), fin.status.as_str()),
        (run.id.as_str(), "cancelled")
    );
    assert_eq!(
        store.messages(&s1.id)?[1].incomplete,
        Some(IncompleteReason::Cancelled)
    );

    // cancel_from signals run token before Tool::cancel_session unblocks completion.
    struct HookProvider(Arc<Notify>, Arc<Notify>);
    #[async_trait]
    impl Provider for HookProvider {
        async fn generate(
            &self,
            _: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            self.0.notify_one();
            self.1.notified().await;
            Ok(answer("late reply"))
        }
    }
    struct HookTool {
        release: Arc<Notify>,
        rx: Mutex<std::sync::mpsc::Receiver<HarnessEvent>>,
        seen: Arc<Mutex<Option<HarnessEvent>>>,
    }
    #[async_trait]
    impl Tool for HookTool {
        fn definition(&self) -> ToolDefinition {
            FakeTool::new("native", false).definition()
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            anyhow::bail!("unused")
        }
        fn cancel_session(&self, _: &str) -> usize {
            self.release.notify_one();
            *self.seen.lock().unwrap() = self
                .rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .ok();
            1
        }
    }
    let s2 = store.create_session("hook-order")?;
    let (e2, r2, seen) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Mutex::new(None)),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let mut tools = ToolRegistry::new();
    tools.register_host(Arc::new(HookTool {
        release: r2.clone(),
        rx: Mutex::new(rx),
        seen: seen.clone(),
    }))?;
    let agent2 = Arc::new(simple_harness(
        store.clone(),
        Arc::new(HookProvider(e2.clone(), r2)),
        tools,
    ));
    let mut ev2 = agent2.subscribe();
    let waiter = tokio::spawn(async move {
        loop {
            let e = ev2.recv().await?;
            if matches!(e.kind, EventKind::RunFinished { .. }) {
                tx.send(e)?;
                return Ok::<_, anyhow::Error>(());
            }
        }
    });
    agent2.start(&s2.id, "hold", RunOptions::default())?;
    tokio::time::timeout(Duration::from_secs(2), e2.notified()).await?;
    let a_clone = agent2.clone();
    let sid = s2.id.clone();
    assert!(
        tokio::task::spawn_blocking(move || a_clone.cancel_from(
            &sid,
            Some(ClientInfo {
                id: "c1".into(),
                name: None
            })
        ))
        .await?
    );
    waiter.await??;
    assert_eq!(agent2.wait_for_idle(&s2.id).await?.status, "cancelled");
    assert_eq!(store.messages(&s2.id)?.len(), 1);
    assert!(
        matches!(seen.lock().unwrap().take().unwrap().kind, EventKind::RunFinished { status, .. } if status == "cancelled")
    );

    Ok(())
}

/// Reopening a data directory whose store handle is still alive returns that
/// same live store, shutdown flag included. A finished run's task can outlive
/// `wait_for_idle` by a moment, so the first phase gets its own runtime:
/// dropping it ends every task, and with them every store handle, before the
/// reopen.
#[test]
fn pending_tool_shutdown_marks_unknown_and_followup_survives_reopen() -> Result<()> {
    struct PendingTool(Arc<Notify>);
    #[async_trait]
    impl Tool for PendingTool {
        fn definition(&self) -> ToolDefinition {
            FakeTool::new("native", false).definition()
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let first = tokio::runtime::Runtime::new()?;
    let session_id = first.block_on(async {
        let store = Store::open(&path)?;
        let s3 = store.create_session("tool stop")?;
        let pe = Arc::new(Notify::new());
        let mut t3 = ToolRegistry::new();
        t3.register(Arc::new(PendingTool(pe.clone())))?;
        let agent3 = simple_harness(
            store.clone(),
            ScriptProvider::new(vec![calls_reply(vec![call("p", "native", json!({}))])]),
            t3,
        );
        agent3.start(&s3.id, "begin", RunOptions::default())?;
        pe.notified().await;
        agent3.followup(&s3.id, "later")?;
        agent3.shutdown(Duration::from_secs(1)).await?;
        assert_eq!(agent3.wait_for_idle(&s3.id).await?.status, "cancelled");
        assert!(
            store.messages(&s3.id)?[2]
                .text()
                .contains("outcome unknown")
        );
        Ok::<_, anyhow::Error>(s3.id)
    })?;
    drop(first);
    tokio::runtime::Runtime::new()?.block_on(async {
        let reopened = Store::open(&path)?;
        let prov = ScriptProvider::new(vec![answer("resumed")]);
        let res = simple_harness(reopened, prov.clone(), ToolRegistry::new())
            .resume(&session_id, RunOptions::default())
            .await?;
        assert_eq!(res.status, "completed");
        let reqs = prov.requests();
        assert_eq!(reqs[0].messages[3].text(), "later");
        assert!(reqs[0].messages[4].text().contains("tools_reloaded"));
        Ok(())
    })
}

#[tokio::test]
async fn restart_closes_unknown_and_undispatched_effects_and_blocks_reissue() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("restart")?;
    let run = Run {
        id: id(),
        session_id: session.id.clone(),
        model: "test".into(),
        status: "running".into(),
        text: None,
        error: None,
        started_at: now(),
        ended_at: None,
        usage: None,
    };
    store.start_run(&run)?;
    let mut assistant = Store::message(&session.id, Role::Assistant, String::new());
    assistant.tool_calls = vec![
        call("dispatched", "native", json!({})),
        call("not-dispatched", "native", json!({})),
    ];
    assistant.provider_state = Some(json!({"opaque":"retained"}));
    store.append(&assistant)?;
    store.dispatch(&session.id, &run.id, &assistant.tool_calls[0])?;
    store.queue(&session.id, InputKind::Followup, "recover next")?;
    drop(store);

    let reopened = Store::open(&path)?;
    assert_eq!(reopened.run(&run.id)?.status, "interrupted");
    let msgs = reopened.messages(&session.id)?;
    assert!(
        msgs[1].text().contains("outcome unknown") && msgs[2].text().contains("not dispatched")
    );
    let native = FakeTool::new("native", false);
    let mut tools = ToolRegistry::new();
    tools.register(native.clone())?;
    let prov = ScriptProvider::new(vec![
        answer("acknowledged"),
        calls_reply(vec![call("dispatched", "native", json!({}))]),
    ]);
    let agent = simple_harness(reopened, prov.clone(), tools);
    assert_eq!(
        agent
            .resume(&session.id, RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(native.count(), 0);
    assert_eq!(
        prov.requests()[0].messages[0].provider_state,
        assistant.provider_state
    );
    let reused = agent
        .prompt(&session.id, "reuse", RunOptions::default())
        .await?;
    assert_eq!(reused.status, "failed");
    assert!(reused.error.unwrap().contains("reused"));
    assert_eq!(native.count(), 0);
    Ok(())
}

#[tokio::test]
async fn steering_and_followups_are_durable_survive_reopen_and_join_preparation() -> Result<()> {
    struct BoundaryProvider {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        requests: Mutex<Vec<ModelRequest>>,
        round: AtomicUsize,
    }
    #[async_trait]
    impl Provider for BoundaryProvider {
        async fn generate(
            &self,
            req: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            self.requests.lock().unwrap().push(req);
            let r = self.round.fetch_add(1, Ordering::SeqCst);
            if r == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(answer(&format!("answer {r}")))
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("queue")?;
    let prov = Arc::new(BoundaryProvider {
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        requests: Mutex::default(),
        round: AtomicUsize::new(0),
    });
    let agent = simple_harness(store.clone(), prov.clone(), ToolRegistry::new());
    agent.start(&session.id, "initial", RunOptions::default())?;
    prov.entered.notified().await;
    agent.followup(&session.id, "followup")?;
    agent.steer(&session.id, "steer")?;
    assert_eq!(store.storage_stats()?.pending_input_count, 2);
    let second_handle = Store::open(&path)?;
    assert!(
        simple_harness(second_handle, prov.clone(), ToolRegistry::new())
            .start_resume(&session.id, RunOptions::default())
            .is_err()
    );
    prov.release.notify_one();
    assert_eq!(agent.wait_for_idle(&session.id).await?.status, "completed");
    {
        let reqs = prov.requests.lock().unwrap();
        assert_eq!(
            (
                reqs.len(),
                reqs[0].messages.last().unwrap().text().as_ref(),
                reqs[1].messages.last().unwrap().text().as_ref(),
                reqs[2].messages.last().unwrap().text().as_ref()
            ),
            (3, "initial", "steer", "followup")
        );
    }
    drop((agent, store));

    // Steers accepted during async prepare join imminent request once in order; queued input survives reopen.
    struct PausedPrep {
        entered: Notify,
        release: Notify,
        paused: AtomicUsize,
    }
    #[async_trait]
    impl ContextPreparation for PausedPrep {
        async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
            if self.paused.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(PreparedContext {
                request: call.request,
                usage: None,
                notice: None,
            })
        }
    }
    let p2 = dir.path().join("prep.sqlite");
    let s2 = Store::open(&p2)?;
    let sess2 = s2.create_session("prep")?;
    s2.queue(&sess2.id, InputKind::Followup, "pre-queued")?;
    drop(s2);
    let s2 = Store::open(&p2)?;
    let ctx = Arc::new(PausedPrep {
        entered: Notify::new(),
        release: Notify::new(),
        paused: AtomicUsize::new(0),
    });
    let prov2 = ScriptProvider::new(vec![answer("r1"), answer("r2")]);
    let agent2 = Harness::new(
        s2.clone(),
        prov2.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context: ctx.clone(),
            ..Default::default()
        },
    );
    agent2.start_resume(&sess2.id, RunOptions::default())?;
    ctx.entered.notified().await;
    agent2.steer(&sess2.id, "steer-1")?;
    agent2.followup(&sess2.id, "followup-2")?;
    ctx.release.notify_one();
    assert_eq!(agent2.wait_for_idle(&sess2.id).await?.status, "completed");
    let reqs2 = prov2.requests();
    assert_eq!(reqs2.len(), 2);
    assert_eq!(
        reqs2[0]
            .messages
            .iter()
            .map(|m| m.text().into_owned())
            .collect::<Vec<_>>(),
        vec!["pre-queued", "steer-1"]
    );
    assert_eq!(reqs2[1].messages.last().unwrap().text(), "followup-2");
    Ok(())
}

#[tokio::test]
async fn single_active_run_per_session_and_rejects_zero_round_limit() -> Result<()> {
    struct PerSession(Arc<Notify>);
    #[async_trait]
    impl Provider for PerSession {
        async fn generate(
            &self,
            req: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            if req.messages[0].text() == "wait" {
                self.0.notify_one();
                std::future::pending().await
            }
            Ok(answer("independent"))
        }
    }
    let store = Store::in_memory()?;
    let (a, b) = (store.create_session("a")?, store.create_session("b")?);
    let entered = Arc::new(Notify::new());
    let agent = Harness::new(
        store.clone(),
        Arc::new(PerSession(entered.clone())),
        ToolRegistry::new(),
        HarnessConfig {
            max_rounds: Some(1),
            ..Default::default()
        },
    );
    assert!(
        agent
            .start(
                &b.id,
                "bad",
                RunOptions {
                    max_rounds: Some(0),
                    ..Default::default()
                }
            )
            .is_err()
    );
    assert!(store.messages(&b.id)?.is_empty());
    agent.start(&a.id, "wait", RunOptions::default())?;
    entered.notified().await;
    assert!(
        store.fork(&a.id, "busy").is_err()
            && agent.start(&a.id, "dup", RunOptions::default()).is_err()
    );
    assert_eq!(
        agent
            .prompt(
                &b.id,
                "go",
                RunOptions {
                    max_rounds: Some(2),
                    ..Default::default()
                }
            )
            .await?
            .status,
        "completed"
    );
    agent.shutdown(Duration::from_secs(1)).await?;
    Ok(())
}

#[tokio::test]
async fn replaceable_context_hook_keeps_canonical_history_and_enforces_hard_limit() -> Result<()> {
    struct LastMessage;
    impl ContextPreparation for LastMessage {
        fn project_history(&self, messages: &[Message]) -> Result<Vec<Message>> {
            Ok(messages.last().cloned().into_iter().collect())
        }
    }
    let store = Store::in_memory()?;
    let session = store.create_session("context")?;
    let provider = ScriptProvider::new(vec![answer("one"), answer("two")]);
    let agent = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context: Arc::new(LastMessage),
            ..Default::default()
        },
    );
    agent
        .prompt(&session.id, "a", RunOptions::default())
        .await?;
    agent
        .prompt(&session.id, "b", RunOptions::default())
        .await?;
    assert_eq!(
        (
            provider.requests()[1].messages.len(),
            store.messages(&session.id)?.len()
        ),
        (1, 4)
    );
    let limited = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            max_request_bytes: 10,
            ..Default::default()
        },
    );
    let run = limited
        .prompt(&session.id, "c", RunOptions::default())
        .await?;
    assert!(
        run.status == "failed"
            && run.error.unwrap().contains("request exceeds")
            && provider.requests().len() == 2
    );
    Ok(())
}
