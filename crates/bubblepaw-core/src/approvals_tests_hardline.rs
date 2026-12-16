//! Hardline policy across direct and native composition routes.
use super::*;

fn exec_direct(call_id: &str, command: &str) -> ModelResponse {
    calls_reply(vec![call(
        call_id,
        "exec",
        serde_json::json!({"command": command}),
    )])
}
fn exec_bridge(call_id: &str, command: &str) -> ModelResponse {
    calls_reply(vec![call(
        call_id,
        "compose",
        serde_json::json!({"target": "exec", "command": command}),
    )])
}

struct CommandBridge;
#[async_trait]
impl Tool for CommandBridge {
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
            serde_json::json!({"command": input["command"]}),
        )
        .await
    }
}

const RM_ROOT: &str = "hardline rm -rf of the filesystem root";

#[tokio::test]
async fn hardline_precedes_modes_allowances_and_overrides() -> Result<()> {
    for (nested_call, mode, allowance, run_override) in [
        (false, ApprovalMode::Allow, false, true),
        (true, ApprovalMode::Allow, true, true),
        (false, ApprovalMode::Auto, true, true),
        (true, ApprovalMode::Deny, false, true),
    ] {
        let store = Store::in_memory()?;
        let session = store.create_session("hardline")?;
        if allowance {
            store.write(|tx| {
                tx.execute(
                    "INSERT INTO approval_rules(session_id,tool) VALUES(?1,'exec')",
                    [&session.id],
                )?;
                Ok(())
            })?;
        }
        let tool = effect("exec", Approval::Confirm);
        let mut tools = ToolRegistry::new();
        let resp = if nested_call {
            tools.register(Arc::new(CommandBridge))?;
            tools.register_host(tool.clone())?;
            exec_bridge("c1", "rm -rf /")
        } else {
            tools.register(tool.clone())?;
            exec_direct("c1", "rm -rf /")
        };
        let agent = harness(
            &store,
            ScriptProvider::or_done(vec![resp]),
            tools,
            ApprovalPolicy {
                confirm: mode,
                tools: [("exec".into(), mode)].into(),
                ..Default::default()
            },
        );
        let run = tokio::time::timeout(
            Duration::from_secs(10),
            agent.prompt(
                &session.id,
                "go",
                RunOptions {
                    approval: run_override.then(|| ApprovalPolicy {
                        confirm: ApprovalMode::Allow,
                        hardline: false,
                        tools: [("exec".into(), ApprovalMode::Allow)].into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        )
        .await??;
        assert_eq!((run.status.as_str(), tool.count()), ("completed", 0));
        assert_eq!(approvals(&store), [("denied".into(), Some(RM_ROOT.into()))]);
        assert!(
            tool_message(&store, &session.id, "c1")
                .text()
                .contains("Blocked by hardline rule rm -rf of the filesystem root")
        );
    }

    for (hardline, cmd) in [
        (true, "git push --force-with-lease origin main"),
        (true, "rm -rf ./target"),
        (false, "rm -rf /"),
    ] {
        let store = Store::in_memory()?;
        let session = store.create_session("hardline off/safe")?;
        let tool = effect("exec", Approval::Confirm);
        let agent = harness(
            &store,
            ScriptProvider::or_done(vec![exec_direct("c1", cmd)]),
            direct_tools(&tool),
            ApprovalPolicy {
                confirm: ApprovalMode::Allow,
                hardline,
                ..Default::default()
            },
        );
        let run = agent
            .prompt(&session.id, "go", RunOptions::default())
            .await?;
        assert_eq!((run.status.as_str(), tool.count()), ("completed", 1));
        assert!(approvals(&store).is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn live_hardline_toggle_applies_to_next_exec_call() -> Result<()> {
    struct HardlineFlip(Arc<Mutex<ApprovalPolicy>>);
    #[async_trait]
    impl Tool for HardlineFlip {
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
            let arg = serde_json::json!({"command": "rm -rf /"});
            assert!(d.invoke(ctx.clone(), "exec", arg.clone()).await?.is_error);
            self.0.lock().unwrap().hardline = false;
            assert!(!d.invoke(ctx.clone(), "exec", arg.clone()).await?.is_error);
            self.0.lock().unwrap().hardline = true;
            assert!(d.invoke(ctx, "exec", arg).await?.is_error);
            Ok(ToolResult::text("toggled"))
        }
    }
    let store = Store::in_memory()?;
    let session = store.create_session("live hardline")?;
    let host = Arc::new(Mutex::new(ApprovalPolicy {
        confirm: ApprovalMode::Allow,
        ..Default::default()
    }));
    let tool = effect("exec", Approval::Confirm);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(HardlineFlip(host.clone())))?;
    tools.register_host(tool.clone())?;
    let resolver_host = host.clone();
    let agent = Harness::new(
        store.clone(),
        ScriptProvider::or_done(vec![direct("c1", "flip")]),
        tools,
        HarnessConfig {
            approval_resolver: Some(Arc::new(move |_| resolver_host.lock().unwrap().clone())),
            ..Default::default()
        },
    );
    let run = agent
        .prompt(&session.id, "go", RunOptions::default())
        .await?;
    assert_eq!((run.status.as_str(), tool.count()), ("completed", 1));
    assert_eq!(
        approvals(&store),
        [
            ("denied".into(), Some(RM_ROOT.into())),
            ("denied".into(), Some(RM_ROOT.into()))
        ]
    );
    Ok(())
}
