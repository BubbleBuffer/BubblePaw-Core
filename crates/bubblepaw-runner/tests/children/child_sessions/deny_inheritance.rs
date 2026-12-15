use super::*;
use crate::common::SyncProvider;
use bubblepaw_runner::agents::AgentRegistry;
use std::collections::{BTreeMap, BTreeSet};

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
async fn recursive_deny_rules_union_at_every_generation_with_pinned_override() -> Result<()> {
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
            calls.push(ToolCall { id: format!("rd-{depth}-spawn"), name: "bridge".into(), arguments: json!({"target": "agent", "input": {"task": format!("recursive-deny:{}", depth + 1), "profile": prof}}) });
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
            mgr.wait(&nodes[d - 1], &nodes[d], Some(crate::eventually::wait_ms()))
                .await?["status"],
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
    mgr.shutdown().await
}

#[tokio::test]
async fn real_child_honours_host_hardline_floor() -> Result<()> {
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
        AgentTools::from_profiles(store.clone(), vec![prof])?.with_limits(Agents::default()),
    );
    let session = store.create_session("hardline")?;
    let mut owner = owner_ctx(&session.id);
    owner.extensions = off.into_extensions();
    let child = mgr.start(&owner, json!({"task": "hardline", "profile": "floor-off"}))?;
    assert_eq!(
        mgr.wait(&session.id, sid(&child), Some(crate::eventually::wait_ms()))
            .await?["status"],
        "completed"
    );
    assert_eq!(exec_calls.load(Ordering::SeqCst), 1);
    let msgs = store.messages(sid(&child))?;
    let blocked = msgs
        .into_iter()
        .find(|m| m.tool_call_id.as_deref() == Some("hardline-rm"))
        .unwrap();
    assert!(blocked.text().contains("Blocked by hardline rule"));
    mgr.shutdown().await
}

#[test]
fn profile_cannot_drop_the_host_hardline_floor() {
    let off = ApprovalPolicy {
        hardline: false,
        ..allow()
    };
    let clamp = bubblepaw_runner::agents::clamp_approval;
    assert!(clamp(&allow(), None).hardline);
    assert!(clamp(&allow(), Some(&off)).hardline);
    assert!(!clamp(&off, Some(&allow())).hardline);
}

#[tokio::test]
async fn worker_spawn_keeps_host_hardline_floor_against_profile_override() -> Result<()> {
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
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: "hardline-rm".into(),
                name: "exec".into(),
                arguments: json!({"command": "rm -rf /"}),
            }],
            ..Default::default()
        })
    }));
    let child_h = Arc::new(Harness::new(
        store.clone(),
        cprov,
        ctools,
        HarnessConfig {
            approval: allow(),
            ..Default::default()
        },
    ));
    // The profile tries to turn the floor off; the host keeps it on.
    let off = ApprovalPolicy {
        hardline: false,
        ..allow()
    };
    let prof = ro_profile("floor-off", child_h, Some(12), Some(off));
    let mgr = Arc::new(
        AgentTools::from_profiles(store.clone(), vec![prof.clone()])?
            .with_limits(Agents::default()),
    );
    let session = store.create_session("hardline worker")?;
    let mut owner = owner_ctx(&session.id);
    owner.extensions = allow().into_extensions();
    let child = mgr.start_worker(&owner, prof, json!({"task": "hardline"}))?;
    assert_eq!(
        mgr.wait(&session.id, sid(&child), Some(crate::eventually::wait_ms()))
            .await?["status"],
        "completed"
    );
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);
    let blocked = store
        .messages(sid(&child))?
        .into_iter()
        .find(|m| m.tool_call_id.as_deref() == Some("hardline-rm"))
        .unwrap();
    assert!(blocked.is_error && blocked.text().contains("Blocked by hardline rule"));
    mgr.shutdown().await
}
