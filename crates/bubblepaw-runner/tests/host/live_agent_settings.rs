//! Scripted live child settings and registry refresh; no network/model calls.
use crate::common::{build_child_tools, live_stack, load_cfg, test_ctx};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::*;
use bubblepaw_runner::{agents::AgentTools, config::Agents, provider::LiveProviderConfig};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::{Notify, mpsc};

const BASE_CFG: &str = "[model]\nmain='local/fixture'\n[providers.local]\nkind='scripted'\n";

struct Probe(
    Mutex<Vec<ModelRequest>>,
    mpsc::UnboundedSender<String>,
    Notify,
);
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let (idx, input) = req
            .messages
            .iter()
            .enumerate()
            .rev()
            .find(|(_, m)| m.role == Role::User && m.origin != Some(MessageOrigin::Generated))
            .unwrap();
        let finished = req.messages[idx + 1..].iter().any(|m| m.role == Role::Tool);
        let text = input.text().into_owned();
        let sid = req.session_id.clone();
        self.0.lock().unwrap().push(req);
        if !finished && matches!(text.as_str(), "next" | "gated effect") {
            let code = if text == "next" {
                "return await tools.$list();"
            } else {
                self.1.send(sid)?;
                tokio::select! { _ = self.2.notified() => {}, _ = cancel.cancelled() => anyhow::bail!("cancelled") }
                "return await tools.effect({});"
            };
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: "js".into(),
                    arguments: json!({"code": code}),
                }],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}

struct Cap(&'static str, bool);
#[async_trait]
impl Tool for Cap {
    fn definition(&self) -> ToolDefinition {
        let approval = if self.0 == "effect" {
            Approval::Confirm
        } else {
            Approval::None
        };
        ToolDefinition {
            name: self.0.into(),
            description: self.0.into(),
            input_schema: json!({"type":"object"}),
            read_only: self.1,
            approval,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::text("called"))
    }
}

struct S {
    _dir: tempfile::TempDir,
    cfg: PathBuf,
    store: Store,
    parent: Harness,
    mgr: Arc<AgentTools>,
    tools: Arc<RwLock<ToolRegistry>>,
    pol: Arc<RwLock<ApprovalPolicy>>,
    probe: Arc<Probe>,
    entered: mpsc::UnboundedReceiver<String>,
    owner: ToolContext,
    live: Arc<LiveProviderConfig>,
}

async fn setup(toml: &str, caps: &[(&'static str, bool)]) -> Result<S> {
    let dir = tempfile::tempdir()?;
    let p = dir.path();
    let cfg = p.join("config.toml");
    std::fs::write(&cfg, toml)?;
    let store = Store::open_data_dir(p.join("data"))?;
    let root = store.create_session("parent")?;
    let (tx, entered) = mpsc::unbounded_channel();
    let probe = Arc::new(Probe(Mutex::default(), tx, Notify::new()));
    let mut base = ToolRegistry::new();
    let (procs, _mcp, live, _lc) = live_stack(load_cfg(p, &cfg), p, &store, &mut base).await;
    for &(n, ro) in caps {
        base.register_host(Arc::new(Cap(n, ro)))?;
    }
    let allow = ApprovalPolicy {
        confirm: ApprovalMode::Allow,
        ..Default::default()
    };
    let tools = Arc::new(RwLock::new(base.clone()));
    let (src, pol) = (Arc::downgrade(&tools), Arc::new(RwLock::new(allow.clone())));
    let ap = pol.clone();
    let hc = HarnessConfig {
        execution_mode: ExecutionMode::Js,
        registry_resolver: Some(Arc::new(move || {
            src.upgrade()
                .map(|s| s.read().unwrap().clone())
                .unwrap_or_default()
        })),
        approval_resolver: Some(Arc::new(move |_| ap.read().unwrap().clone())),
        approval: allow.clone(),
        ..Default::default()
    };
    let (_repl, mgr, full) = build_child_tools(
        &store,
        p,
        base,
        &hc,
        Agents {
            auto_wake: false,
            ..Default::default()
        },
        probe.clone(),
        live.clone(),
        procs,
    );
    *tools.write().unwrap() = full.clone();
    let parent = Harness::new(store.clone(), probe.clone(), full, hc);
    let mut owner = test_ctx(&root.id);
    owner.extensions = allow.into_extensions();
    Ok(S {
        _dir: dir,
        cfg,
        store,
        parent,
        mgr,
        tools,
        pol,
        probe,
        entered,
        owner,
        live,
    })
}

async fn spawn_wait(s: &S, args: Value) -> Result<String> {
    let sid = s.mgr.start(&s.owner, args)?["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        s.mgr.wait(&s.owner.session_id, &sid, Some(5000)).await?["status"],
        "timeout"
    );
    Ok(sid)
}

#[tokio::test]
async fn depth_limit_growth_and_fork_depth_caps() -> Result<()> {
    let lim = |d| Agents {
        max_depth: Some(d),
        auto_wake: false,
        ..Default::default()
    };
    let s = setup(BASE_CFG, &[]).await?;
    s.mgr.apply_limits(&lim(0));
    assert!(
        s.mgr
            .start(&s.owner, json!({"task":"first"}))
            .unwrap_err()
            .to_string()
            .contains("depth limit")
    );
    s.mgr.apply_limits(&lim(2));
    let cid = spawn_wait(&s, json!({"task":"first"})).await?;
    s.mgr.apply_limits(&lim(1));
    let fork = s.store.fork(&cid, "cf")?;
    let owner = ToolContext {
        session_id: fork.id,
        ..s.owner.clone()
    };
    assert_eq!(
        s.mgr
            .start(&owner, json!({"task":"deep"}))
            .unwrap_err()
            .to_string(),
        "subagent depth limit 1 reached"
    );
    s.mgr.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn live_research_profile_and_capability_refresh_preserve_frozen_tools() -> Result<()> {
    let cfg = |en: bool| {
        format!(
            "{BASE_CFG}[web]\nenabled={en}\n[web.expose]\nfetch=false\nsearch=false\n[approvals]\nread_only={}\n",
            !en
        )
    };
    let s = setup(
        &cfg(false),
        &[("mcp__private__read", true), ("old_read", true)],
    )
    .await?;
    assert!(
        s.mgr
            .start(&s.owner, json!({"task":"i","profile":"workspace"}))
            .is_err()
    );

    std::fs::write(&s.cfg, cfg(true))?;
    s.live
        .apply_prepared(s.live.prepare(load_cfg(s.cfg.parent().unwrap(), &s.cfg))?);

    let rsid = spawn_wait(&s, json!({"task":"inspect","profile":"research"})).await?;
    let rdesc = s
        .probe
        .0
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r.session_id == rsid)
        .unwrap()
        .tools[0]
        .description
        .clone();
    assert!(
        ["web_search", "web_fetch", "agent_send"]
            .iter()
            .all(|k| rdesc.contains(k))
            && !rdesc.contains("mcp__private__read")
    );

    let sid = spawn_wait(&s, json!({"task":"first","profile":"workspace"})).await?;
    {
        let mut t = s.tools.write().unwrap();
        let keep: Vec<_> = t
            .capabilities()
            .into_iter()
            .filter(|c| c.name != "old_read")
            .map(|c| c.name)
            .collect();
        *t = t.restricted_capabilities(&keep);
        t.register_host(Arc::new(Cap("new_read", true)))?;
    }
    s.mgr
        .send(&s.owner, json!({"sessionId": sid, "text": "next"}))?;
    s.mgr.wait(&s.owner.session_id, &sid, Some(5000)).await?;
    let body = s
        .store
        .messages(&sid)?
        .into_iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .unwrap()
        .text()
        .into_owned();
    assert!(body.contains("\"name\":\"new_read\"") && !body.contains("\"name\":\"old_read\""));
    {
        let reqs = s.probe.0.lock().unwrap();
        let sreqs: Vec<_> = reqs.iter().filter(|r| r.session_id == sid).collect();
        assert_eq!(sreqs.len(), 3);
        assert!(sreqs.iter().all(|r| serde_json::to_vec(&r.tools).unwrap()
            == serde_json::to_vec(&sreqs[0].tools).unwrap()));
    }

    s.mgr.shutdown().await?;
    Ok(())
}

/// A running child follows the live deny rules in both directions even though
/// its parent run pinned an allow-all `RunOptions::approval` override.
#[tokio::test]
async fn running_child_follows_live_deny_additions_and_removals_despite_run_override() -> Result<()>
{
    for initially_denied in [false, true] {
        let mut s = setup(BASE_CFG, &[("effect", false)]).await?;
        if initially_denied {
            s.pol.write().unwrap().deny.push("effect".into());
        }
        let opts = RunOptions {
            script: Some(
                "return await tools.agent({task:'gated effect',profile:'workspace'});".into(),
            ),
            approval: Some(ApprovalPolicy {
                confirm: ApprovalMode::Allow,
                ..Default::default()
            }),
            ..Default::default()
        };
        s.parent.prompt(&s.owner.session_id, "spawn", opts).await?;
        let child = tokio::time::timeout(Duration::from_secs(5), s.entered.recv())
            .await?
            .unwrap();
        if initially_denied {
            s.pol.write().unwrap().deny.clear();
        } else {
            s.pol.write().unwrap().deny.push("effect".into());
        }
        s.probe.2.notify_one();
        assert_eq!(
            s.mgr.wait(&s.owner.session_id, &child, Some(5000)).await?["status"],
            "completed"
        );
        let denied =
            s.store.messages(&child)?.iter().any(|m| {
                m.role == Role::Tool && m.is_error && m.text().contains("deny rule effect")
            });
        assert_eq!(denied, !initially_denied);
        s.mgr.shutdown().await?;
    }
    Ok(())
}
