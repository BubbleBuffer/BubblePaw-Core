use super::*;
use crate::test_support::{FakeTool, ScriptProvider, answer, call, calls_reply};
use crate::{
    Answer, AnswerKind, CancellationToken, DecisionProvider, DecisionRequest, DecisionResponse,
    ExecutionMode, HarnessConfig, HarnessEvent, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, RequestKind, RunOptions, Tool, ToolDefinition, ToolDispatcher, ToolRegistry,
    ToolResult, Usage,
};
use async_trait::async_trait;
use tokio::sync::broadcast;

struct Bridge;
#[async_trait]
impl Tool for Bridge {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "compose".into(),
            description: "bridge".into(),
            input_schema: serde_json::json!({"type":"object"}),
            read_only: false,
            approval: Approval::None,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        unreachable!()
    }
    async fn invoke_with_dispatcher(
        &self,
        ctx: ToolContext,
        input: Value,
        d: ToolDispatcher,
    ) -> Result<ToolResult> {
        d.invoke(
            ctx,
            input["target"].as_str().unwrap(),
            serde_json::json!({}),
        )
        .await
    }
}

fn direct(call_id: &str, tool: &str) -> ModelResponse {
    calls_reply(vec![call(
        call_id,
        tool,
        serde_json::json!({"path": "a.txt"}),
    )])
}
fn nested(call_id: &str, target: &str) -> ModelResponse {
    calls_reply(vec![call(
        call_id,
        "compose",
        serde_json::json!({"target": target}),
    )])
}
fn effect(name: &str, approval: Approval) -> Arc<FakeTool> {
    Arc::new(FakeTool::new(name, false).as_ref().clone_with(approval))
}
trait FakeExt {
    fn clone_with(&self, approval: Approval) -> FakeTool;
}
impl FakeExt for FakeTool {
    fn clone_with(&self, approval: Approval) -> FakeTool {
        FakeTool {
            name: self.name.clone(),
            description: "effect".into(),
            read_only: false,
            approval,
            schema: self.schema.clone(),
            output: "effect ran".into(),
            calls: Arc::default(),
        }
    }
}
fn direct_tools(tool: &Arc<FakeTool>) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.register(tool.clone()).unwrap();
    tools
}
fn harness(
    store: &Store,
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    approval: ApprovalPolicy,
) -> Harness {
    Harness::new(
        store.clone(),
        provider,
        tools,
        HarnessConfig {
            execution_mode: ExecutionMode::Native,
            approval,
            ..Default::default()
        },
    )
}
async fn requested(events: &mut broadcast::Receiver<HarnessEvent>) -> ApprovalRecord {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let EventKind::ApprovalRequested { approval } = events.recv().await.unwrap().kind {
                return approval;
            }
        }
    })
    .await
    .expect("approval requested")
}
fn drain(events: &mut broadcast::Receiver<HarnessEvent>) -> Vec<EventKind> {
    std::iter::from_fn(|| events.try_recv().ok().map(|e| e.kind)).collect()
}
fn effects(store: &Store) -> i64 {
    store
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?))
        .unwrap()
}
fn approvals(store: &Store) -> Vec<(String, Option<String>)> {
    store
        .read(|c| {
            let mut s = c.prepare("SELECT state,reason FROM approvals ORDER BY rowid")?;
            Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .unwrap()
}
fn tool_message(store: &Store, session: &str, call_id: &str) -> crate::Message {
    store
        .messages(session)
        .unwrap()
        .into_iter()
        .find(|m| m.tool_call_id.as_deref() == Some(call_id))
        .expect("tool result")
}

#[derive(Clone, Copy)]
enum AutoResult {
    Probability(f64),
    Error,
    Waiting,
}
struct Approver {
    result: AutoResult,
    requests: Mutex<Vec<DecisionRequest>>,
    entered: tokio::sync::Notify,
}
fn auto_usage() -> Usage {
    Usage {
        input_tokens: 23,
        output_tokens: 5,
        cache_read_tokens: 11,
        cache_creation_tokens: 3,
        reasoning_tokens: None,
    }
}
#[async_trait]
impl DecisionProvider for Approver {
    async fn decide(
        &self,
        request: DecisionRequest,
        _: CancellationToken,
    ) -> Result<DecisionResponse> {
        self.requests.lock().unwrap().push(request);
        self.entered.notify_one();
        let probability = match self.result {
            AutoResult::Probability(p) => p,
            AutoResult::Error => {
                return Err(
                    ProviderError::new(ProviderErrorKind::Fatal, "approver down")
                        .with_usage(auto_usage())
                        .into(),
                );
            }
            AutoResult::Waiting => std::future::pending().await,
        };
        Ok(DecisionResponse {
            answers: vec![Answer {
                name: "approve".into(),
                kind: AnswerKind::Predicate { probability },
            }],
            model: "decision/test-model".into(),
            usage: auto_usage().into(),
        })
    }
}
fn auto_harness(
    store: &Store,
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    result: AutoResult,
) -> (Harness, Arc<Approver>) {
    let approver = Arc::new(Approver {
        result,
        requests: Mutex::default(),
        entered: Default::default(),
    });
    let h = Harness::new(
        store.clone(),
        provider,
        tools,
        HarnessConfig {
            execution_mode: ExecutionMode::Native,
            approval: ApprovalPolicy {
                confirm: ApprovalMode::Auto,
                ..Default::default()
            },
            auto_approval: Some(AutoApprovalConfig {
                provider: approver.clone(),
                model: "approver".into(),
                prompt: crate::DEFAULT_AUTO_PROMPT.into(),
                working_directory: r"C:\project".into(),
                resolve: None,
            }),
            ..Default::default()
        },
    );
    (h, approver)
}

#[tokio::test]
async fn approval_note_reaches_the_model_with_the_result_and_decides_nothing() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("note")?;
    let tool = effect("write", Approval::Confirm);
    let agent = harness(
        &store,
        ScriptProvider::or_done(vec![
            direct("c1", "write"),
            answer("one"),
            direct("c2", "write"),
            answer("two"),
            direct("c3", "write"),
            answer("three"),
        ]),
        direct_tools(&tool),
        ApprovalPolicy::default(),
    );
    let mut events = agent.subscribe();
    // The wire form: a note on approve-for-session, with padding and over the cap.
    let long = format!("  keep it small {}  ", "x".repeat(5000));
    agent.start(&session.id, "go", RunOptions::default())?;
    let a1 = requested(&mut events).await;
    let decision = Decision::parse("approve_session", Some(long))?;
    let record = agent.decide(&a1.id, decision)?;
    assert_eq!(record.state, ApprovalState::ApprovedSession);
    let stored = record.reason.expect("note stored");
    assert!(stored.starts_with("keep it small x") && stored.chars().count() == 2000);
    assert_eq!(agent.wait_for_idle(&session.id).await?.status, "completed");
    let first = tool_message(&store, &session.id, "c1");
    assert!(!first.is_error && first.text().starts_with("effect ran"));
    assert!(
        first
            .text()
            .contains(&format!("User note on approval: {stored}"))
    );
    assert_eq!(tool.count(), 1);
    // The session rule runs a later call without any note.
    agent
        .prompt(&session.id, "again", RunOptions::default())
        .await?;
    assert_eq!(tool_message(&store, &session.id, "c2").text(), "effect ran");
    assert_eq!(tool.count(), 2);
    // A whitespace-only note is no note.
    let other = store.create_session("blank")?;
    agent.start(&other.id, "go", RunOptions::default())?;
    let a3 = requested(&mut events).await;
    let record = agent.decide(&a3.id, Decision::parse("approve", Some("  \n".into()))?)?;
    assert_eq!(record.reason, None);
    agent.wait_for_idle(&other.id).await?;
    assert_eq!(tool_message(&store, &other.id, "c3").text(), "effect ran");
    Ok(())
}

#[tokio::test]
async fn approval_modes_overrides_and_session_rules() -> Result<()> {
    // 1. Direct Ask approve/double-decide/unknown-id + Deny with reason
    let store = Store::in_memory()?;
    let session = store.create_session("ask")?;
    let other = store.create_session("other")?;
    let tool = effect("write", Approval::Confirm);
    let agent = harness(
        &store,
        ScriptProvider::or_done(vec![
            direct("c1", "write"),
            answer("one"),
            direct("c2", "write"),
            answer("two"),
            direct("c3", "write"),
        ]),
        direct_tools(&tool),
        ApprovalPolicy::default(),
    );
    let mut events = agent.subscribe();
    agent.start(&session.id, "go", RunOptions::default())?;
    let a1 = requested(&mut events).await;
    assert_eq!(
        (a1.state, a1.tool.as_str(), a1.call_id.as_str()),
        (ApprovalState::Pending, "write", "c1")
    );
    assert_eq!(effects(&store), 0);
    assert_eq!(
        agent
            .decide(&a1.id, Decision::ApproveForSession { note: None })?
            .state,
        ApprovalState::ApprovedSession
    );
    assert_eq!(agent.wait_for_idle(&session.id).await?.status, "completed");
    assert!(
        agent
            .decide(&a1.id, Decision::Approve { note: None })
            .unwrap_err()
            .to_string()
            .contains("already approved")
    );
    assert!(
        agent
            .decide("missing", Decision::Approve { note: None })
            .unwrap_err()
            .to_string()
            .contains("Unknown approval")
    );
    // Same session skips prompt; other session still prompts and gets denied.
    assert_eq!(
        agent
            .prompt(&session.id, "again", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(tool.count(), 2);
    agent.start(&other.id, "elsewhere", RunOptions::default())?;
    let a2 = requested(&mut events).await;
    agent.decide(
        &a2.id,
        Decision::Deny {
            reason: Some("not now".into()),
        },
    )?;
    assert_eq!(agent.wait_for_idle(&other.id).await?.status, "completed");
    assert_eq!(tool.count(), 2);
    let denied_msg = tool_message(&store, &other.id, "c3");
    assert!(denied_msg.is_error && denied_msg.text().contains("not now"));

    // 2. Nested Bridge wait/approve/deny
    let store = Store::in_memory()?;
    let session = store.create_session("nested")?;
    let tool = effect("effect", Approval::Confirm);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Bridge))?;
    tools.register_host(tool.clone())?;
    let agent = harness(
        &store,
        ScriptProvider::or_done(vec![nested("n1", "effect"), nested("n2", "effect")]),
        tools,
        ApprovalPolicy::default(),
    );
    let mut events = agent.subscribe();
    agent.start(&session.id, "go", RunOptions::default())?;
    let first = requested(&mut events).await;
    assert_ne!(first.call_id, "n1");
    assert_eq!(effects(&store), 1);
    agent.decide(&first.id, Decision::Approve { note: None })?;
    let second = requested(&mut events).await;
    agent.decide(&second.id, Decision::Deny { reason: None })?;
    assert_eq!(agent.wait_for_idle(&session.id).await?.status, "completed");
    assert_eq!(tool.count(), 1);
    assert_eq!(effects(&store), 3);

    // 3. Policy table (Allow/Deny/overrides/Approval::None)
    let pol = |confirm, ts: &[(&str, ApprovalMode)]| ApprovalPolicy {
        confirm,
        tools: ts.iter().map(|(n, m)| ((*n).into(), *m)).collect(),
        ..Default::default()
    };
    for (cfg, ovr, name, decl, runs) in [
        (
            pol(ApprovalMode::Allow, &[]),
            None,
            "write",
            Approval::Confirm,
            1,
        ),
        (
            pol(ApprovalMode::Ask, &[("write", ApprovalMode::Allow)]),
            None,
            "write",
            Approval::Confirm,
            1,
        ),
        (
            pol(ApprovalMode::Allow, &[("write", ApprovalMode::Deny)]),
            None,
            "write",
            Approval::Confirm,
            0,
        ),
        (
            pol(ApprovalMode::Deny, &[]),
            None,
            "plain",
            Approval::None,
            1,
        ),
        (
            ApprovalPolicy::default(),
            Some(pol(ApprovalMode::Deny, &[])),
            "write",
            Approval::Confirm,
            0,
        ),
        (
            pol(ApprovalMode::Deny, &[]),
            Some(pol(ApprovalMode::Allow, &[])),
            "write",
            Approval::Confirm,
            0,
        ),
    ] {
        let store = Store::in_memory()?;
        let s = store.create_session("pol")?;
        let t = effect(name, decl);
        let h = harness(
            &store,
            ScriptProvider::or_done(vec![direct("c1", name)]),
            direct_tools(&t),
            cfg,
        );
        let r = tokio::time::timeout(
            Duration::from_secs(10),
            h.prompt(
                &s.id,
                "go",
                RunOptions {
                    approval: ovr,
                    ..Default::default()
                },
            ),
        )
        .await??;
        assert_eq!((r.status.as_str(), t.count()), ("completed", runs));
    }
    Ok(())
}

#[tokio::test]
async fn configured_deny_precedes_modes_session_allow_and_live_toggle() -> Result<()> {
    let parent = ApprovalPolicy {
        deny: vec!["exec".into(), "mcp__s__erase".into()],
        ..Default::default()
    };
    let inherited = ApprovalPolicy {
        deny: vec!["apply".into(), "exec".into(), "mcp__*".into()],
        ..Default::default()
    }
    .with_inherited_denies(&parent);
    assert_eq!(inherited.deny, ["apply", "exec", "mcp__*", "mcp__s__erase"]);
    assert_eq!(
        (
            inherited.denied_rule("exec"),
            inherited.denied_rule("execute"),
            inherited.denied_rule("Exec")
        ),
        (Some("exec"), None, None)
    );

    for (nested_call, mode, run_ovr) in [
        (false, ApprovalMode::Allow, true),
        (true, ApprovalMode::Auto, true),
        (false, ApprovalMode::Ask, false),
    ] {
        let store = Store::in_memory()?;
        let s = store.create_session("deny")?;
        store.write(|tx| {
            tx.execute(
                "INSERT INTO approval_rules(session_id,tool) VALUES(?1,'write')",
                [&s.id],
            )?;
            Ok(())
        })?;
        let tool = effect("write", Approval::Confirm);
        let mut tools = ToolRegistry::new();
        let resp = if nested_call {
            tools.register(Arc::new(Bridge))?;
            tools.register_host(tool.clone())?;
            nested("c1", "write")
        } else {
            tools.register(tool.clone())?;
            direct("c1", "write")
        };
        let agent = harness(
            &store,
            ScriptProvider::or_done(vec![resp]),
            tools,
            ApprovalPolicy {
                confirm: mode,
                tools: [("write".into(), mode)].into(),
                deny: vec!["write".into()],
                ..Default::default()
            },
        );
        let run = tokio::time::timeout(
            Duration::from_secs(10),
            agent.prompt(
                &s.id,
                "go",
                RunOptions {
                    approval: run_ovr.then(|| ApprovalPolicy {
                        confirm: ApprovalMode::Allow,
                        tools: [("write".into(), ApprovalMode::Allow)].into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        )
        .await??;
        assert_eq!((run.status.as_str(), tool.count()), ("completed", 0));
        assert_eq!(
            approvals(&store),
            [("denied".into(), Some("deny rule write".into()))]
        );
        assert!(
            tool_message(&store, &s.id, "c1")
                .text()
                .contains("deny rule write")
        );
    }

    // Live deny add/remove applies mid-run inside a RunOptions override.
    struct DenyFlip(Arc<Mutex<ApprovalPolicy>>);
    #[async_trait]
    impl Tool for DenyFlip {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "flip".into(),
                description: "flip".into(),
                input_schema: serde_json::json!({"type":"object"}),
                read_only: true,
                approval: Approval::None,
            }
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            unreachable!()
        }
        async fn invoke_with_dispatcher(
            &self,
            ctx: ToolContext,
            _: Value,
            d: ToolDispatcher,
        ) -> Result<ToolResult> {
            assert!(
                !d.invoke(ctx.clone(), "write", serde_json::json!({}))
                    .await?
                    .is_error
            );
            self.0.lock().unwrap().deny.push("write".into());
            let blocked = d
                .invoke(ctx.clone(), "write", serde_json::json!({}))
                .await?;
            assert!(blocked.is_error && blocked.text_has("deny rule write"));
            self.0.lock().unwrap().deny.clear();
            assert!(
                !d.invoke(ctx, "write", serde_json::json!({}))
                    .await?
                    .is_error
            );
            Ok(ToolResult::text("toggled"))
        }
    }
    let store = Store::in_memory()?;
    let s = store.create_session("live deny")?;
    let base = ApprovalPolicy {
        confirm: ApprovalMode::Allow,
        ..Default::default()
    };
    let current = Arc::new(Mutex::new(base.clone()));
    let tool = effect("write", Approval::Confirm);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(DenyFlip(current.clone())))?;
    tools.register_host(tool.clone())?;
    let resolver_state = current.clone();
    let agent = Harness::new(
        store.clone(),
        ScriptProvider::or_done(vec![direct("c1", "flip")]),
        tools,
        HarnessConfig {
            approval_resolver: Some(Arc::new(move |_| resolver_state.lock().unwrap().clone())),
            ..Default::default()
        },
    );
    assert_eq!(
        agent
            .prompt(
                &s.id,
                "go",
                RunOptions {
                    approval: Some(base),
                    ..Default::default()
                }
            )
            .await?
            .status,
        "completed"
    );
    assert_eq!(tool.count(), 2);
    Ok(())
}

#[tokio::test]
async fn auto_approval_approves_or_fails_closed_and_updates_resolver() -> Result<()> {
    for nested_call in [false, true] {
        let store = Store::in_memory()?;
        let s = store.create_session("auto")?;
        let tool = effect("write", Approval::Confirm);
        let mut tools = ToolRegistry::new();
        let resp = if nested_call {
            tools.register(Arc::new(Bridge))?;
            tools.register_host(tool.clone())?;
            nested("c1", "write")
        } else {
            tools.register(tool.clone())?;
            direct("c1", "write")
        };
        let (agent, approver) = auto_harness(
            &store,
            ScriptProvider::or_done(vec![resp]),
            tools,
            AutoResult::Probability(0.95),
        );
        let run = tokio::time::timeout(
            Duration::from_secs(10),
            agent.prompt(&s.id, "write file", RunOptions::default()),
        )
        .await??;
        assert_eq!(
            (run.status.as_str(), tool.count(), run.usage),
            ("completed", 1, Some(Usage::default()))
        );
        let decider_usage: Vec<_> = store
            .request_usage()?
            .into_iter()
            .filter(|r| r.kind == RequestKind::Decider)
            .collect();
        assert_eq!(
            (
                decider_usage.len(),
                decider_usage[0].usage.clone(),
                decider_usage[0].failed
            ),
            (1, auto_usage(), false)
        );
        assert_eq!(
            approvals(&store),
            [(
                "approved".into(),
                Some("auto decision/test-model p=0.95".into())
            )]
        );
        assert!(
            approver.requests.lock().unwrap()[0]
                .input
                .contains(r"C:\project")
        );
    }

    for result in [
        AutoResult::Probability(0.5),
        AutoResult::Error,
        AutoResult::Probability(f64::NAN),
    ] {
        let store = Store::in_memory()?;
        let s = store.create_session("auto ask")?;
        let tool = effect("write", Approval::Confirm);
        let (agent, _) = auto_harness(
            &store,
            ScriptProvider::or_done(vec![direct("c1", "write")]),
            direct_tools(&tool),
            result,
        );
        let mut events = agent.subscribe();
        agent.start(&s.id, "go", RunOptions::default())?;
        let approval = requested(&mut events).await;
        assert_eq!(
            (approval.state, tool.count(), effects(&store)),
            (ApprovalState::Pending, 0, 0)
        );
        agent.decide(&approval.id, Decision::Approve { note: None })?;
        assert_eq!(agent.wait_for_idle(&s.id).await?.status, "completed");
        assert_eq!(tool.count(), 1);
    }

    // AutoApprovalConfig::resolve swaps model & prompt between runs.
    let store = Store::in_memory()?;
    let s = store.create_session("live approver")?;
    let tool = effect("write", Approval::Confirm);
    let approver = Arc::new(Approver {
        result: AutoResult::Probability(0.8),
        requests: Mutex::default(),
        entered: Default::default(),
    });
    let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let resolve = {
        let (approver, changed) = (approver.clone(), changed.clone());
        Arc::new(move || {
            let cur = changed.load(Ordering::SeqCst);
            AutoApprovalConfig {
                provider: approver.clone(),
                model: if cur { "new-approver" } else { "old-approver" }.into(),
                prompt: if cur { "new {tool}" } else { "old {tool}" }.into(),
                working_directory: "project".into(),
                resolve: None,
            }
        })
    };
    let mut automatic = resolve();
    automatic.resolve = Some(resolve);
    let agent = Harness::new(
        store.clone(),
        ScriptProvider::or_done(vec![
            direct("c1", "write"),
            answer("done"),
            direct("c2", "write"),
        ]),
        direct_tools(&tool),
        HarnessConfig {
            approval: ApprovalPolicy {
                confirm: ApprovalMode::Auto,
                ..Default::default()
            },
            auto_approval: Some(automatic),
            ..Default::default()
        },
    );
    agent.prompt(&s.id, "first", RunOptions::default()).await?;
    changed.store(true, Ordering::SeqCst);
    agent.prompt(&s.id, "next", RunOptions::default()).await?;
    let reqs = approver.requests.lock().unwrap();
    assert_eq!(
        (
            reqs[0].model.as_str(),
            reqs[1].model.as_str(),
            reqs[0].input.as_str(),
            reqs[1].input.as_str()
        ),
        ("old-approver", "new-approver", "old write", "new write")
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_during_auto_or_pending_wait_leaves_no_effects() -> Result<()> {
    let store = Store::in_memory()?;
    let s = store.create_session("cancel auto")?;
    let tool = effect("write", Approval::Confirm);
    let (agent, approver) = auto_harness(
        &store,
        ScriptProvider::or_done(vec![direct("c1", "write")]),
        direct_tools(&tool),
        AutoResult::Waiting,
    );
    agent.start(&s.id, "go", RunOptions::default())?;
    tokio::time::timeout(Duration::from_secs(10), approver.entered.notified()).await?;
    assert!(agent.cancel(&s.id));
    assert_eq!(agent.wait_for_idle(&s.id).await?.status, "cancelled");
    assert_eq!((tool.count(), effects(&store)), (0, 0));
    assert_eq!(approvals(&store), [("cancelled".into(), None)]);
    let usage: Vec<_> = store
        .request_usage()?
        .into_iter()
        .filter(|r| r.kind == RequestKind::Decider)
        .collect();
    assert_eq!((usage.len(), usage[0].failed), (1, true));

    for nested_call in [false, true] {
        let store = Store::in_memory()?;
        let s = store.create_session("cancel pending")?;
        let tool = effect("write", Approval::Confirm);
        let mut tools = ToolRegistry::new();
        let resp = if nested_call {
            tools.register(Arc::new(Bridge))?;
            tools.register_host(tool.clone())?;
            nested("c1", "write")
        } else {
            tools.register(tool.clone())?;
            direct("c1", "write")
        };
        let agent = harness(
            &store,
            ScriptProvider::or_done(vec![resp]),
            tools,
            ApprovalPolicy::default(),
        );
        let mut events = agent.subscribe();
        agent.start(&s.id, "go", RunOptions::default())?;
        let approval = requested(&mut events).await;
        assert!(agent.cancel(&s.id));
        assert_eq!(agent.wait_for_idle(&s.id).await?.status, "cancelled");
        assert_eq!(
            (tool.count(), approvals(&store)),
            (0, vec![("cancelled".into(), None)])
        );
        assert!(
            agent
                .decide(&approval.id, Decision::Approve { note: None })
                .is_err()
        );
        assert!(
            store
                .pending_effects(&s.id)?
                .iter()
                .all(|e| e["call"].is_null())
        );
    }
    Ok(())
}

#[tokio::test]
async fn timeout_expires_approval_and_denies_call() -> Result<()> {
    let store = Store::in_memory()?;
    let s = store.create_session("timeout")?;
    let tool = effect("write", Approval::Confirm);
    let agent = harness(
        &store,
        ScriptProvider::or_done(vec![direct("c1", "write")]),
        direct_tools(&tool),
        ApprovalPolicy {
            timeout_secs: Some(1),
            ..Default::default()
        },
    );
    let mut events = agent.subscribe();
    agent.start(&s.id, "go", RunOptions::default())?;
    let approval = requested(&mut events).await;
    assert_eq!(agent.wait_for_idle(&s.id).await?.status, "completed");
    assert_eq!((tool.count(), effects(&store)), (0, 0));
    assert_eq!(
        approvals(&store),
        [("expired".into(), Some("timeout".into()))]
    );
    let msg = tool_message(&store, &s.id, "c1");
    assert!(msg.is_error && msg.text() == "Approval timed out.");
    assert!(drain(&mut events).iter().any(|k| matches!(
        k,
        EventKind::ApprovalResolved {
            state: ApprovalState::Expired,
            ..
        }
    )));
    assert!(
        agent
            .decide(&approval.id, Decision::Approve { note: None })
            .unwrap_err()
            .to_string()
            .contains("already expired")
    );
    Ok(())
}

#[test]
fn restart_expires_pending_approvals_and_archived_decisions_stay_terminal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.sqlite");
    let (session, run_id, approval_id) = {
        let store = Store::open(&path)?;
        let s = store.create_session("restart")?;
        let run = crate::Run {
            id: id(),
            session_id: s.id.clone(),
            model: "default".into(),
            status: "running".into(),
            text: None,
            error: None,
            started_at: now(),
            ended_at: None,
            usage: None,
        };
        store.admit(&run, Some("go"), crate::MessageOrigin::Typed)?;
        let record = ApprovalRecord {
            id: id(),
            session_id: s.id.clone(),
            run_id: run.id.clone(),
            call_id: "c1".into(),
            tool: "write".into(),
            arguments: serde_json::json!({}),
            state: ApprovalState::Pending,
            reason: None,
            created_at: now(),
            decided_at: None,
        };
        insert(&store, &record)?;
        (s.id, run.id, record.id)
    };
    let reopened = Store::open(&path)?;
    assert_eq!(reopened.run(&run_id)?.status, "interrupted");
    assert!(pending(&reopened, &session)?.is_empty());
    let record = load(&reopened, &approval_id)?;
    assert_eq!(
        (record.state, record.reason.as_deref()),
        (ApprovalState::Expired, Some("restart"))
    );
    assert!(decide(&reopened, &approval_id, Decision::Approve { note: None }).is_err());

    let dir2 = tempfile::tempdir()?;
    let dir_store = Store::open_data_dir(dir2.path())?;
    let s2 = dir_store.create_session("archive")?;
    let rec = ApprovalRecord {
        id: id(),
        session_id: s2.id.clone(),
        run_id: "r1".into(),
        call_id: "c1".into(),
        tool: "write".into(),
        arguments: serde_json::json!({}),
        state: ApprovalState::Pending,
        reason: None,
        created_at: now(),
        decided_at: None,
    };
    insert(&dir_store, &rec)?;
    assert_eq!(
        decide(&dir_store, &rec.id, Decision::Approve { note: None })?.state,
        ApprovalState::Approved
    );
    assert!(
        decide(
            &dir_store,
            &rec.id,
            Decision::Deny {
                reason: Some("late".into())
            }
        )
        .unwrap_err()
        .to_string()
        .contains("already approved")
    );
    assert!(transition(&dir_store, &rec.id, ApprovalState::Cancelled, Some("late"))?.is_none());
    assert_eq!(load(&dir_store, &rec.id)?.state, ApprovalState::Approved);
    Ok(())
}

#[path = "approvals_tests_hardline.rs"]
mod hardline_tests;
