use super::*;
use crate::children::common::{SyncProvider, event_matching};
use bubblepaw_core::{
    ApprovalMode, ApprovalPolicy, Decision, EventKind, Role, Tool, ToolCall, ToolResult,
};
use bubblepaw_runner::agents::AgentRegistry;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

const TOOLS: [&str; 4] = [
    "root_effect",
    "override_effect",
    "child_effect",
    "allowed_effect",
];
struct Effect(&'static str, Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>);
#[async_trait]
impl Tool for Effect {
    fn definition(&self) -> bubblepaw_core::ToolDefinition {
        bubblepaw_core::ToolDefinition {
            name: self.0.into(),
            description: "effect".into(),
            input_schema: json!({"type":"object"}),
            read_only: false,
            approval: Approval::Confirm,
        }
    }
    async fn invoke(&self, ctx: ToolContext, _: Value) -> Result<ToolResult> {
        assert!(
            self.1
                .lock()
                .unwrap()
                .entry(ctx.session_id)
                .or_default()
                .insert(self.0.into())
        );
        Ok(ToolResult::text("ok"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recursive_deny_rules_and_approval_clamping_hold_across_generations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let root = store.create_session("recursive deny root")?;
    let (tx, mut entered) = mpsc::unbounded_channel();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        let (idx, input) = last_user(&req).unwrap();
        let depth: usize = input.strip_prefix("recursive-deny:").unwrap().parse()?;
        if has_tool_after(&req, idx) {
            return Ok(text_resp("done"));
        }
        tx.send((depth, req.session_id))?;
        let mut calls: Vec<_> = TOOLS
            .iter()
            .map(|t| ToolCall {
                id: format!("rd-{depth}-{t}"),
                name: (*t).into(),
                arguments: json!({}),
            })
            .collect();
        if depth < 2 {
            let prof = if depth == 0 {
                "workspace"
            } else {
                "restricted"
            };
            calls.push(ToolCall {
                id: format!("rd-{depth}-spawn"),
                name: "bridge".into(),
                arguments: json!({
                    "target": "agent",
                    "input": {"task": format!("recursive-deny:{}", depth + 1), "profile": prof}
                }),
            });
        }
        Ok(ModelResponse {
            tool_calls: calls,
            ..Default::default()
        })
    }));
    let ran = Arc::new(Mutex::new(BTreeMap::new()));
    let mut base = ToolRegistry::new();
    base.register(Arc::new(BridgeTool))?;
    for name in TOOLS {
        base.register(Arc::new(Effect(name, ran.clone())))?;
    }
    let cfg = HarnessConfig {
        approval: ApprovalPolicy {
            deny: vec!["root_effect".into()],
            ..allow()
        },
        ..Default::default()
    };
    let cdeny = Some(ApprovalPolicy {
        deny: vec!["child_effect".into()],
        ..allow()
    });
    let mgr = AgentTools::new_recursive(
        store.clone(),
        Agents {
            auto_wake: false,
            ..Default::default()
        },
        Arc::new(AgentRegistry::default()),
        None,
        None,
        |m| {
            ["workspace", "restricted"]
                .into_iter()
                .map(|name| {
                    let mut tools = base.clone();
                    m.register_weak(&mut tools)?;
                    let h = Arc::new(Harness::new(
                        store.clone(),
                        provider.clone(),
                        tools,
                        HarnessConfig {
                            approval: allow(),
                            ..Default::default()
                        },
                    ));
                    Ok(ro_profile(name, h, Some(12), cdeny.clone()))
                })
                .collect()
        },
    )?;
    let mut rtools = base;
    mgr.register(&mut rtools)?;
    let parent = Harness::new(store.clone(), provider, rtools, cfg);
    let opts = RunOptions {
        approval: Some(ApprovalPolicy {
            deny: vec!["override_effect".into()],
            ..allow()
        }),
        ..Default::default()
    };
    assert_eq!(
        tokio::time::timeout(DEADLINE, parent.prompt(&root.id, "recursive-deny:0", opts))
            .await??
            .status,
        "completed"
    );

    let mut nodes = vec![String::new(); 3];
    for _ in 0..3 {
        let (d, s) = tokio::time::timeout(DEADLINE, entered.recv())
            .await?
            .unwrap();
        nodes[d] = s;
    }
    for d in 1..3 {
        assert_eq!(
            wait_child(&mgr, &nodes[d - 1], &nodes[d]).await?["status"],
            "completed"
        );
    }
    {
        let guard = ran.lock().unwrap();
        for (depth, s) in nodes.iter().enumerate() {
            let exp: BTreeSet<String> = (if depth == 0 {
                &["child_effect", "allowed_effect"][..]
            } else {
                &["allowed_effect"][..]
            })
            .iter()
            .map(|t| (*t).to_owned())
            .collect();
            assert_eq!(guard.get(s).unwrap(), &exp);
            assert!(store.pending_effects(s)?.is_empty());
        }
    }
    mgr.shutdown().await?;

    let off = ApprovalPolicy {
        hardline: false,
        ..allow()
    };
    let clamp = bubblepaw_runner::agents::clamp_approval;
    assert!(clamp(&allow(), None).hardline);
    assert!(clamp(&allow(), Some(&off)).hardline);
    assert!(!clamp(&off, Some(&allow())).hardline);

    let cstore = Store::in_memory()?;
    let session = cstore.create_session("clamp")?;
    let effects = Arc::new(AtomicUsize::new(0));
    let mut ctools = ToolRegistry::new();
    ctools.register(Arc::new(CounterTool {
        name: "effect",
        approval: Approval::Confirm,
        calls: effects.clone(),
    }))?;
    let cprov = Arc::new(SyncProvider(|req: ModelRequest| {
        let (idx, input) = last_user(&req).unwrap();
        if !has_tool_after(&req, idx) {
            if input == "effect" {
                return Ok(call_resp("effect", json!({})));
            }
            if let Some(args) = input.strip_prefix("CALL:") {
                return Ok(call_resp("bridge", serde_json::from_str(args)?));
            }
        }
        Ok(text_resp("done"))
    }));
    let mut p_pol = ApprovalPolicy {
        confirm: ApprovalMode::Deny,
        timeout_secs: Some(37),
        ..Default::default()
    };
    p_pol.tools.insert("effect".into(), ApprovalMode::Ask);
    let ch = Arc::new(Harness::new(
        cstore.clone(),
        cprov.clone(),
        ctools,
        HarnessConfig {
            approval: allow(),
            ..Default::default()
        },
    ));
    let c_pol = Some(ApprovalPolicy {
        timeout_secs: Some(99),
        ..allow()
    });
    let cmgr = Arc::new(AgentTools::from_profiles(
        cstore.clone(),
        vec![ro_profile("read-only", ch, Some(12), c_pol)],
    )?);
    let mut ptools = ToolRegistry::new();
    ptools.register(Arc::new(BridgeTool))?;
    cmgr.register(&mut ptools)?;
    register_agent_handles(&mut ptools, cmgr.clone())?;
    let cp = Harness::new(
        cstore.clone(),
        cprov,
        ptools,
        HarnessConfig {
            approval: p_pol.clone(),
            ..Default::default()
        },
    );
    let mut owner = owner_ctx(&session.id);
    owner.extensions = p_pol.into_extensions();
    let mut ev = cp.subscribe();
    let child = cmgr.start(&owner, json!({"task": "effect"}))?;
    let e = event_matching(&mut ev, |e| {
        e.session_id == child["sessionId"] && matches!(e.kind, EventKind::ApprovalRequested { .. })
    })
    .await?;
    let EventKind::ApprovalRequested { approval } = e.kind else {
        unreachable!()
    };
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    cp.decide(&approval.id, Decision::Approve { note: None })?;
    wait_child(&cmgr, &session.id, sid(&child)).await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let deny = RunOptions {
        approval: Some(ApprovalPolicy {
            confirm: ApprovalMode::Deny,
            ..Default::default()
        }),
        ..Default::default()
    };
    let msg = format!(
        "CALL:{}",
        json!({
            "target": "agent_send",
            "input": {"sessionId": child["sessionId"], "text": "effect"}
        })
    );
    assert_eq!(
        tokio::time::timeout(DEADLINE, cp.prompt(&session.id, msg, deny))
            .await??
            .status,
        "completed"
    );
    assert!(
        wait_child(&cmgr, &session.id, sid(&child)).await?["status"] == "completed"
            && effects.load(Ordering::SeqCst) == 1
    );
    cmgr.shutdown().await
}

#[tokio::test]
async fn children_and_workers_keep_host_hardline_floor_against_profile_override() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut ctools = ToolRegistry::new();
    ctools.register(Arc::new(CounterTool {
        name: "exec",
        approval: Approval::Confirm,
        calls: exec_calls.clone(),
    }))?;
    let cprov = Arc::new(SyncProvider(|req: ModelRequest| {
        if req.messages.iter().any(|m| m.role == Role::Tool) {
            return Ok(text_resp("done"));
        }
        let tool_calls = [("hardline-rm", "rm -rf /"), ("hardline-safe", "echo ok")]
            .into_iter()
            .map(|(id, cmd)| ToolCall {
                id: id.into(),
                name: "exec".into(),
                arguments: json!({"command": cmd}),
            })
            .collect();
        Ok(ModelResponse {
            tool_calls,
            ..Default::default()
        })
    }));
    let off = ApprovalPolicy {
        hardline: false,
        ..allow()
    };
    let child_h = Arc::new(Harness::new(
        store.clone(),
        cprov,
        ctools,
        HarnessConfig {
            approval: allow(),
            ..Default::default()
        },
    ));
    let prof = ro_profile("floor-off", child_h, Some(12), Some(off.clone()));
    let mgr = Arc::new(
        AgentTools::from_profiles(store.clone(), vec![prof.clone()])?
            .with_limits(Agents::default()),
    );
    let session = store.create_session("hardline")?;
    let mut owner = owner_ctx(&session.id);
    owner.extensions = off.into_extensions();
    let child = mgr.start(&owner, json!({"task": "hardline", "profile": "floor-off"}))?;
    assert_eq!(
        wait_child(&mgr, &session.id, sid(&child)).await?["status"],
        "completed"
    );
    assert_eq!(exec_calls.load(Ordering::SeqCst), 1);
    let blocked_child = store
        .messages(sid(&child))?
        .into_iter()
        .find(|m| m.tool_call_id.as_deref() == Some("hardline-rm"))
        .unwrap();
    assert!(blocked_child.text().contains("Blocked by hardline rule"));

    owner.extensions = allow().into_extensions();
    let worker = mgr.start_worker(&owner, prof, json!({"task": "hardline"}))?;
    assert_eq!(
        wait_child(&mgr, &session.id, sid(&worker)).await?["status"],
        "completed"
    );
    assert_eq!(exec_calls.load(Ordering::SeqCst), 2);
    let blocked_worker = store
        .messages(sid(&worker))?
        .into_iter()
        .find(|m| m.tool_call_id.as_deref() == Some("hardline-rm"))
        .unwrap();
    assert!(blocked_worker.is_error && blocked_worker.text().contains("Blocked by hardline rule"));
    mgr.shutdown().await
}
