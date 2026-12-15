use super::*;
use crate::test_support::{FakeTool, ScriptProvider, answer, call, calls_reply};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

fn policy(mode: ApprovalMode) -> ApprovalPolicy {
    ApprovalPolicy {
        confirm: mode,
        ..Default::default()
    }
}

#[tokio::test]
async fn live_approval_resolver_applies_to_direct_and_nested_calls() -> Result<()> {
    struct PolicyFlip {
        deny: Arc<AtomicBool>,
        nested: bool,
    }
    #[async_trait]
    impl Tool for PolicyFlip {
        fn definition(&self) -> ToolDefinition {
            FakeTool::new("flip", false).definition()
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
            if self.nested {
                assert!(
                    !d.invoke(ctx.clone(), "effect", serde_json::json!({}))
                        .await?
                        .is_error
                );
            }
            self.deny.store(true, Ordering::SeqCst);
            if self.nested {
                let res = d.invoke(ctx, "effect", serde_json::json!({})).await?;
                assert!(res.is_error);
                return Ok(res);
            }
            Ok(ToolResult::text("policy changed"))
        }
    }

    for nested in [false, true] {
        let store = Store::in_memory()?;
        let session = store.create_session("live approval")?;
        let deny = Arc::new(AtomicBool::new(false));
        let effect = Arc::new(
            FakeTool::new("effect", false)
                .as_ref()
                .clone_with_approval(Approval::Confirm),
        );
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(PolicyFlip {
            deny: deny.clone(),
            nested,
        }))?;
        let resp = if nested {
            tools.register_host(effect.clone())?;
            calls_reply(vec![call("flip", "flip", serde_json::json!({}))])
        } else {
            tools.register(effect.clone())?;
            calls_reply(vec![
                call("first", "effect", serde_json::json!({})),
                call("flip", "flip", serde_json::json!({})),
                call("second", "effect", serde_json::json!({})),
            ])
        };
        let d_flag = deny.clone();
        let h = Harness::new(
            store.clone(),
            ScriptProvider::new(vec![resp, answer("done")]),
            tools,
            HarnessConfig {
                approval_resolver: Some(Arc::new(move |_| {
                    policy(if d_flag.load(Ordering::SeqCst) {
                        ApprovalMode::Deny
                    } else {
                        ApprovalMode::Allow
                    })
                })),
                ..Default::default()
            },
        );
        assert_eq!(
            h.prompt(&session.id, "go", RunOptions::default())
                .await?
                .status,
            "completed"
        );
        assert_eq!(effect.count(), 1);
        assert!(
            store
                .messages(&session.id)?
                .iter()
                .any(|m| m.role == Role::Tool && m.text().contains("Denied by the user: policy"))
        );
    }

    // ApprovalPolicy::resolver_of queries origin session resolver or returns pinned policy.
    let deny = Arc::new(AtomicBool::new(false));
    let state = deny.clone();
    let base_ctx = || ToolContext {
        session_id: "parent".into(),
        run_id: String::new(),
        invocation_id: String::new(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };
    let mut ctx = base_ctx();
    ApprovalPolicy::context_setup(
        policy(ApprovalMode::Deny),
        Some(Arc::new(move |s| {
            assert_eq!(s, "parent");
            policy(if state.load(Ordering::SeqCst) {
                ApprovalMode::Deny
            } else {
                ApprovalMode::Allow
            })
        })),
    )(&mut ctx);
    let inherited = ApprovalPolicy::resolver_of(&ctx);
    assert_eq!(inherited("child").confirm, ApprovalMode::Allow);
    deny.store(true, Ordering::SeqCst);
    assert_eq!(inherited("child").confirm, ApprovalMode::Deny);
    let mut ctx2 = base_ctx();
    ApprovalPolicy::context_setup(policy(ApprovalMode::Deny), None)(&mut ctx2);
    let pinned = ApprovalPolicy::resolver_of(&ctx2);
    deny.store(false, Ordering::SeqCst);
    assert_eq!(pinned("child").confirm, ApprovalMode::Deny);
    Ok(())
}

#[tokio::test]
async fn live_registry_swap_refreshes_calls_without_rebinding_frozen_prefix() -> Result<()> {
    struct JsBridge;
    #[async_trait]
    impl Tool for JsBridge {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: crate::CODE_TOOL.into(),
                description: "Compose".into(),
                input_schema: serde_json::json!({"type":"object","properties":{"target":{"type":"string"}},"required":["target"],"additionalProperties":false}),
                read_only: true,
                approval: Approval::None,
            }
        }
        fn definition_in(&self, reg: &ToolRegistry) -> ToolDefinition {
            let mut def = self.definition();
            for t in reg.capabilities() {
                def.description
                    .push_str(&format!("\n- {}: {}", t.name, t.description));
            }
            def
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
    struct Swap {
        live: Arc<Mutex<ToolRegistry>>,
        next: ToolRegistry,
        refresh: bool,
    }
    #[async_trait]
    impl Tool for Swap {
        fn definition(&self) -> ToolDefinition {
            FakeTool::new("swap", false).definition()
        }
        async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
            unreachable!()
        }
        async fn invoke_with_dispatcher(
            &self,
            _: ToolContext,
            _: Value,
            d: ToolDispatcher,
        ) -> Result<ToolResult> {
            *self.live.lock().unwrap() = self.next.clone();
            if self.refresh {
                d.refresh_tools_next_round();
            }
            Ok(ToolResult::text("swapped"))
        }
    }

    for refresh in [false, true] {
        let store = Store::in_memory()?;
        let session = store.create_session("snapshot boundary")?;
        let live = Arc::new(Mutex::new(ToolRegistry::new()));
        let old = FakeTool::new("value", true);
        let new = FakeTool::new("value", true);
        let hidden = FakeTool::new("hidden", true);
        let mut next = ToolRegistry::new();
        next.register(Arc::new(JsBridge))?;
        next.register_host(new.clone())?;
        next.register_host(hidden.clone())?;
        let mut initial = ToolRegistry::new();
        initial.register(Arc::new(JsBridge))?;
        initial.register_host(old.clone())?;
        initial.register_host(Arc::new(Swap {
            live: live.clone(),
            next,
            refresh,
        }))?;
        *live.lock().unwrap() = initial;
        let source = live.clone();
        let js_call =
            |id: &str, t: &str| call(id, crate::CODE_TOOL, serde_json::json!({"target": t}));
        let provider = ScriptProvider::new(vec![
            calls_reply(vec![js_call("swap", "swap"), js_call("old", "value")]),
            calls_reply(vec![js_call("next", "value")]),
            calls_reply(vec![js_call("over-budget", "value")]),
            answer("done"),
            calls_reply(vec![js_call("new-turn-hidden", "hidden")]),
            answer("done"),
        ]);
        let h = Harness::new(
            store.clone(),
            provider.clone(),
            ToolRegistry::new(),
            HarnessConfig {
                execution_mode: ExecutionMode::Js,
                registry_resolver: Some(Arc::new(move || source.lock().unwrap().clone())),
                ..Default::default()
            },
        );
        assert_eq!(
            h.prompt(
                &session.id,
                "go",
                RunOptions {
                    max_tool_calls: Some(6),
                    tool_names: Some(vec!["swap".into(), "value".into()]),
                    ..Default::default()
                }
            )
            .await?
            .status,
            "completed"
        );
        assert_eq!(
            (old.count(), new.count()),
            (if refresh { 1 } else { 2 }, usize::from(refresh))
        );
        assert!(
            store
                .messages(&session.id)?
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("over-budget")
                    && m.text().contains("Tool call budget exhausted"))
        );
        h.prompt(&session.id, "again", RunOptions::default())
            .await?;
        let reqs = provider.requests();
        assert_eq!(
            serde_json::to_vec(&reqs[1].tools)?,
            serde_json::to_vec(&reqs[0].tools)?
        );
        assert!(!reqs[5].tools[0].description.contains("hidden"));
        assert_eq!(hidden.count(), 1);
    }

    // Removed tool surfaces its reason in validation & dispatcher, then clears on re-register.
    let mut tools = ToolRegistry::new();
    tools.register_host(FakeTool::new("removed", true))?;
    tools.remove("removed", "server config removed");
    assert!(
        tools.capabilities().is_empty()
            && tools
                .validate_model_call(&call("g", "removed", serde_json::json!({})))
                .unwrap_err()
                .to_string()
                .contains("server config removed")
    );
    let store = Store::in_memory()?;
    let log = store.runtime().log.clone();
    let d = ToolDispatcher::from_seams(
        tools.clone(),
        1024,
        None,
        Arc::new(crate::journal_sqlite::SqliteJournal::new(
            store.clone(),
            log.clone(),
        )),
        Arc::new(crate::approvals::StockGate::new(store, None, None)),
        log,
        ApprovalPolicy::context_setup(Default::default(), None),
    );
    let err = d
        .invoke(
            ToolContext {
                session_id: "s".into(),
                run_id: "r".into(),
                invocation_id: String::new(),
                cancellation: CancellationToken::new(),
                extensions: Default::default(),
            },
            "removed",
            serde_json::json!({}),
        )
        .await?;
    assert!(err.is_error && err.body() == "Tool removed is unavailable: server config removed");
    tools.register_host(FakeTool::new("removed", true))?;
    assert_eq!(tools.capabilities().len(), 1);
    Ok(())
}

trait FakeCloneExt {
    fn clone_with_approval(&self, approval: Approval) -> FakeTool;
}
impl FakeCloneExt for FakeTool {
    fn clone_with_approval(&self, approval: Approval) -> FakeTool {
        FakeTool {
            name: self.name.clone(),
            description: self.description.clone(),
            read_only: self.read_only,
            approval,
            schema: self.schema.clone(),
            output: self.output.clone(),
            calls: Arc::default(),
        }
    }
}
