use super::*;
use crate::test_support::{ScriptProvider, answer, call, calls_reply};
use serde_json::json;
use std::future::{Future, poll_fn};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::Notify;

struct Capability {
    name: &'static str,
    approval: Approval,
    calls: Arc<AtomicUsize>,
    pending: bool,
    read_only: bool,
    blocked: Option<Arc<Notify>>,
}
impl Capability {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            approval: Approval::None,
            calls: Arc::default(),
            pending: false,
            read_only: true,
            blocked: None,
        }
    }
}
#[async_trait]
impl Tool for Capability {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: "fixture".into(),
            input_schema: json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false}),
            approval: self.approval,
            read_only: self.read_only,
        }
    }
    async fn invoke(&self, ctx: ToolContext, input: Value) -> Result<ToolResult> {
        assert!(!ctx.invocation_id.is_empty());
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = &self.blocked {
            entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(ToolResult {
            content: crate::text_blocks(input["value"].as_str().unwrap()),
            is_error: false,
            details: None,
            terminate: false,
            pending: self.pending,
        })
    }
}

struct JsBridge;
#[async_trait]
impl Tool for JsBridge {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: crate::CODE_TOOL.into(),
            description: "composition".into(),
            input_schema: json!({"type":"object"}),
            approval: Approval::None,
            read_only: true,
        }
    }
    fn definition_in(&self, reg: &ToolRegistry) -> ToolDefinition {
        ToolDefinition {
            description: reg
                .capabilities()
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>()
                .join(","),
            ..self.definition()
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
        d.invoke(ctx, "read", input).await
    }
}

fn fixture(cfg: HarnessConfig, cap: Arc<Capability>) -> Result<(Store, Session, Harness)> {
    let store = Store::in_memory()?;
    let session = store.create_session("single tool")?;
    let mut tools = ToolRegistry::new();
    tools.register_host(cap)?;
    tools.register(Arc::new(JsBridge))?;
    Ok((
        store.clone(),
        session,
        Harness::new(store, ScriptProvider::new(vec![]), tools, cfg),
    ))
}
fn native_cfg() -> HarnessConfig {
    HarnessConfig {
        execution_mode: ExecutionMode::Native,
        ..Default::default()
    }
}
fn route_args(route: &str, args: Value) -> Value {
    if route == "call_tool" {
        json!({"name":"read","arguments":args})
    } else {
        args
    }
}
fn route_mode(route: &str) -> ExecutionMode {
    if route == crate::CODE_TOOL {
        ExecutionMode::Js
    } else {
        ExecutionMode::Native
    }
}
fn names(defs: Vec<ToolDefinition>) -> Vec<String> {
    defs.into_iter().map(|d| d.name).collect()
}

#[tokio::test]
async fn unified_dispatch_shares_schema_deny_allowlist_budget_and_unavailable_contract()
-> Result<()> {
    for case in ["schema", "deny", "allowlist", "unavailable"] {
        let mut expected = None;
        for route in ["read", crate::CODE_TOOL, "call_tool"] {
            let store = Store::in_memory()?;
            let session = store.create_session("parity")?;
            let cap = Arc::new(Capability::new("read"));
            let args = route_args(
                route,
                if case == "schema" {
                    json!({"typo":"x"})
                } else {
                    json!({"value":"hello"})
                },
            );
            let mut tools = ToolRegistry::new();
            tools.register_host(cap.clone())?;
            tools.register(Arc::new(JsBridge))?;
            if case == "unavailable" {
                tools.remove("read", "disconnected");
            }
            let prov = ScriptProvider::new(vec![
                calls_reply(vec![call("p1", route, args.clone())]),
                answer("done"),
            ]);
            let h = Harness::new(
                store.clone(),
                prov,
                tools,
                HarnessConfig {
                    execution_mode: route_mode(route),
                    ..Default::default()
                },
            );
            let opts = RunOptions {
                tool_names: (case == "allowlist").then(|| vec!["other".into()]),
                approval: (case == "deny").then(|| ApprovalPolicy {
                    deny: vec!["read".into()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            if case != "unavailable" {
                assert_eq!(
                    h.prompt(&session.id, "try", opts.clone()).await?.status,
                    "completed"
                );
            }
            let emb = h
                .call_tool(&session.id, route, args, opts, CancellationToken::new())
                .await?;
            assert!(emb.is_error);
            if case != "unavailable" {
                let model_err = store
                    .messages(&session.id)?
                    .into_iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("p1"))
                    .unwrap();
                assert!(model_err.is_error && model_err.text().starts_with(emb.body().as_ref()));
            }
            if let Some(exp) = &expected {
                assert_eq!(exp, &emb.content, "{case}/{route}");
            } else {
                expected = Some(emb.content);
            }
            assert_eq!(cap.calls.load(Ordering::SeqCst), 0);
        }
    }
    // Deferred promotion + shared budget across routes.
    let mut reg = ToolRegistry::new();
    reg.register_host(Arc::new(Capability::new("read")))?;
    reg.register_host(Arc::new(Capability::new("mcp__r__read")))?;
    reg.mark_deferred("mcp__r__read");
    reg.set_tool_server("mcp__r__read", "orig");
    assert!(
        reg.read_only().is_deferred("mcp__r__read")
            && reg
                .with_execution_mode(ExecutionMode::Native)
                .get_model("mcp__r__read")
                .is_none()
    );
    reg.set_deferred("mcp__r__read", false);
    assert!(
        reg.with_execution_mode(ExecutionMode::Native)
            .get_model("mcp__r__read")
            .is_some()
    );
    for route in ["read", crate::CODE_TOOL, "call_tool"] {
        let cap = Arc::new(Capability::new("read"));
        let (_, s, h) = fixture(
            HarnessConfig {
                execution_mode: route_mode(route),
                ..Default::default()
            },
            cap.clone(),
        )?;
        assert!(
            !h.call_tool(
                &s.id,
                route,
                route_args(route, json!({"value":"ok"})),
                RunOptions {
                    tool_names: Some(vec!["read".into()]),
                    ..Default::default()
                },
                CancellationToken::new()
            )
            .await?
            .is_error
        );
        if route != "read" {
            let b = h
                .call_tool(
                    &s.id,
                    route,
                    route_args(route, json!({"value":"no"})),
                    RunOptions {
                        max_tool_calls: Some(1),
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await?;
            assert!(b.is_error && b.text_has("Tool call budget exhausted"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn single_tool_call_enforces_validation_approval_read_only_and_cancel() -> Result<()> {
    let cap = Arc::new(Capability::new("read"));
    let (store, s, h) = fixture(native_cfg(), cap.clone())?;
    for (name, input, opts, msg) in [
        (
            "missing",
            json!({}),
            RunOptions::default(),
            "Unknown tool: missing",
        ),
        (
            "read",
            json!({"typo":"x"}),
            RunOptions::default(),
            "Invalid arguments",
        ),
        (
            "read",
            json!({"value":"x"}),
            RunOptions {
                tool_names: Some(vec![]),
                ..Default::default()
            },
            "Allowed tools: none.",
        ),
    ] {
        let r = h
            .call_tool(&s.id, name, input, opts, CancellationToken::new())
            .await?;
        assert!(r.is_error && r.text_has(msg) && store.pending_effects(&s.id)?.is_empty());
    }
    assert_eq!(cap.calls.load(Ordering::SeqCst), 0);

    for (mode, route) in [
        (ExecutionMode::Native, "read"),
        (ExecutionMode::Js, crate::CODE_TOOL),
    ] {
        let c = Arc::new(Capability {
            approval: Approval::Confirm,
            ..Capability::new("read")
        });
        let (_, sess, hh) = fixture(
            HarnessConfig {
                execution_mode: mode,
                ..Default::default()
            },
            c.clone(),
        )?;
        let denied = hh
            .call_tool(
                &sess.id,
                route,
                json!({"value":"hi"}),
                RunOptions::default(),
                CancellationToken::new(),
            )
            .await?;
        assert!(
            denied.is_error
                && denied.text_has("Interactive approval is unavailable")
                && c.calls.load(Ordering::SeqCst) == 0
        );
        let allowed = hh
            .call_tool(
                &sess.id,
                route,
                json!({"value":"hi"}),
                RunOptions {
                    approval: Some(ApprovalPolicy {
                        confirm: ApprovalMode::Allow,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await?;
        assert!(!allowed.is_error && c.calls.load(Ordering::SeqCst) == 1);
    }

    // Cancellation, SessionBusy, queued followup, and read-only rejection.
    let entered = Arc::new(Notify::new());
    let (store, mut sess, hh) = fixture(
        native_cfg(),
        Arc::new(Capability {
            blocked: Some(entered.clone()),
            read_only: false,
            ..Capability::new("write")
        }),
    )?;
    let tok = CancellationToken::new();
    let (hc, sid, tc) = (hh.clone(), sess.id.clone(), tok.clone());
    let task = tokio::spawn(async move {
        hc.call_tool(
            &sid,
            "write",
            json!({"value":"v"}),
            RunOptions::default(),
            tc,
        )
        .await
    });
    entered.notified().await;
    assert!(
        hh.call_tool(
            &sess.id,
            "write",
            json!({"value":"v"}),
            RunOptions::default(),
            CancellationToken::new()
        )
        .await
        .unwrap_err()
        .downcast_ref::<SessionBusy>()
        .is_some()
    );
    hh.followup(&sess.id, "queued")?;
    tok.cancel();
    assert!(task.await?.is_err() && hh.wait_for_idle(&sess.id).await?.status == "cancelled");
    assert!(
        store
            .queued_inputs(&sess.id)?
            .iter()
            .any(|i| i.text() == "queued" && i.state == "pending")
    );

    // A fresh chat: declarations are only fixed once a chat has run.
    let (store, mut sess, hh) = fixture(
        native_cfg(),
        Arc::new(Capability {
            read_only: false,
            ..Capability::new("write")
        }),
    )?;
    sess.read_only = true;
    store.write(|tx| {
        tx.execute(
            "UPDATE sessions SET data=?2 WHERE id=?1",
            rusqlite::params![sess.id, serde_json::to_string(&sess)?],
        )?;
        Ok(())
    })?;
    assert_eq!(
        names(hh.effective_tool_definitions(&sess.id, &RunOptions::default())?),
        ["call_tool", "tool_search"]
    );
    assert!(
        hh.call_tool(
            &sess.id,
            "write",
            json!({"value":"v"}),
            RunOptions::default(),
            CancellationToken::new()
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("read only")
    );
    Ok(())
}

#[tokio::test]
async fn effective_definitions_match_model_requests_and_call_tool_preserves_effects_and_queue()
-> Result<()> {
    struct CodeProvider(Mutex<Vec<ModelRequest>>);
    #[async_trait]
    impl Provider for CodeProvider {
        fn capabilities(&self, _: &str) -> Capabilities {
            Capabilities {
                tool_surface: ToolSurface::Code,
                ..Default::default()
            }
        }
        async fn generate(
            &self,
            req: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            self.0.lock().unwrap().push(req);
            Ok(answer("done"))
        }
    }
    for mode in [ExecutionMode::Js, ExecutionMode::Native] {
        let store = Store::in_memory()?;
        let s = store.create_session("defs")?;
        let prov = Arc::new(CodeProvider(Mutex::default()));
        let mut tools = ToolRegistry::new();
        tools.register_host(Arc::new(Capability::new("read")))?;
        tools.register_host(Arc::new(Capability::new("list")))?;
        tools.register(Arc::new(JsBridge))?;
        let h = Harness::new(
            store,
            prov.clone(),
            tools,
            HarnessConfig {
                execution_mode: mode,
                ..Default::default()
            },
        );
        let opts = RunOptions {
            tool_names: Some(vec![crate::CODE_TOOL.into(), "read".into()]),
            approval: Some(ApprovalPolicy {
                deny: vec!["read".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let exp = h.effective_tool_definitions(&s.id, &opts)?;
        assert_eq!(h.prompt(&s.id, "inspect", opts).await?.status, "completed");
        assert_eq!(
            serde_json::to_value(&exp)?,
            serde_json::to_value(&prov.0.lock().unwrap()[0].tools)?
        );
    }

    // Pending effects + unpolled call_tool completes even when another run starts.
    struct BlockingProvider {
        entered: Notify,
    }
    #[async_trait]
    impl Provider for BlockingProvider {
        async fn generate(
            &self,
            _: ModelRequest,
            _: StreamCallback,
            c: CancellationToken,
        ) -> Result<ModelResponse> {
            self.entered.notify_one();
            c.cancelled().await;
            anyhow::bail!("cancelled")
        }
    }
    let store = Store::in_memory()?;
    let s = store.create_session("pending-effect")?;
    let mut tools = ToolRegistry::new();
    tools.register_host(Arc::new(Capability {
        pending: true,
        ..Capability::new("read")
    }))?;
    let prov = Arc::new(BlockingProvider {
        entered: Notify::new(),
    });
    let h = Harness::new(store.clone(), prov.clone(), tools, native_cfg());
    h.followup(&s.id, "later")?;
    let mut events = h.subscribe();
    let first = h.call_tool(
        &s.id,
        "read",
        json!({"value":"first"}),
        RunOptions::default(),
        CancellationToken::new(),
    );
    tokio::pin!(first);
    poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    loop {
        if matches!(events.recv().await?.kind, EventKind::RunFinished { .. }) {
            break;
        }
    }
    assert_eq!(store.pending_effects(&s.id)?.len(), 1);
    assert!(
        store
            .queued_inputs(&s.id)?
            .iter()
            .any(|i| i.text() == "later" && i.state == "pending")
    );
    let _second = h.start(&s.id, "second", RunOptions::default())?;
    prov.entered.notified().await;
    let res = tokio::time::timeout(Duration::from_secs(2), first.as_mut()).await;
    h.cancel(&s.id);
    assert_eq!(h.wait_for_idle(&s.id).await?.status, "cancelled");
    assert_eq!(res??.body(), "first");
    Ok(())
}
