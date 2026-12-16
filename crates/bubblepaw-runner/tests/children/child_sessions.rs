//! PROBE/SCRIPTED acceptance only. No provider transport or live model calls.
use super::common::{
    BridgeTool, CounterTool, DEADLINE, allow_policy as allow, append_tool_calls, call_resp,
    eventually, has_tool_after, insert_interrupted_effect, last_tool_json, last_user, owner_ctx,
    ro_profile, sid, text_resp, wait_child,
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Approval, CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider,
    RunOptions, Store, StreamCallback, ToolContext, ToolRegistry,
};
use bubblepaw_runner::{agent_handles::register_agent_handles, agents::AgentTools, config::Agents};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

struct Probe(mpsc::UnboundedSender<String>);
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let (idx, input) = last_user(&req).unwrap();
        let has_res = has_tool_after(&req, idx);
        if input == "block" {
            self.0.send(req.session_id)?;
            cancel.cancelled().await;
            anyhow::bail!("cancelled");
        }
        if let Some(args) = input.strip_prefix("CALL:")
            && !has_res
        {
            return Ok(call_resp("bridge", serde_json::from_str(args)?));
        }
        Ok(text_resp(format!("answer:{input}")))
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    parent: Harness,
    manager: Arc<AgentTools>,
    owner: ToolContext,
    entered: mpsc::UnboundedReceiver<String>,
}
impl Fixture {
    fn new(limits: Agents) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let store = Store::open_data_dir(dir.path())?;
        let session = store.create_session("parent")?;
        let (tx, entered) = mpsc::unbounded_channel();
        let probe = Arc::new(Probe(tx));
        let child = Arc::new(Harness::new(
            store.clone(),
            probe.clone(),
            ToolRegistry::new(),
            HarnessConfig {
                approval: allow(),
                ..Default::default()
            },
        ));
        let manager = Arc::new(
            AgentTools::from_profiles(
                store.clone(),
                vec![ro_profile("read-only", child, Some(12), None)],
            )?
            .with_limits(limits),
        );
        let mut ptools = ToolRegistry::new();
        ptools.register(Arc::new(BridgeTool))?;
        manager.register(&mut ptools)?;
        register_agent_handles(&mut ptools, manager.clone())?;
        let parent = Harness::new(
            store.clone(),
            probe,
            ptools,
            HarnessConfig {
                approval: allow(),
                ..Default::default()
            },
        );
        let mut owner = owner_ctx(&session.id);
        owner.extensions = allow().into_extensions();
        Ok(Self {
            _dir: dir,
            store,
            parent,
            manager,
            owner,
            entered,
        })
    }
    fn spawn(&self, task: &str) -> Result<Value> {
        self.manager.start(&self.owner, json!({"task": task}))
    }
    async fn wait(&self, child: &Value) -> Result<Value> {
        wait_child(&self.manager, &self.owner.session_id, sid(child)).await
    }
    async fn entered(&mut self, child: &Value) -> Result<()> {
        assert_eq!(
            tokio::time::timeout(DEADLINE, self.entered.recv())
                .await?
                .unwrap(),
            child["sessionId"]
        );
        Ok(())
    }
    async fn call(&self, target: &str, input: Value, opts: RunOptions) -> Result<Value> {
        let msg = format!("CALL:{}", json!({"target": target, "input": input}));
        let run = tokio::time::timeout(
            DEADLINE,
            self.parent.prompt(&self.owner.session_id, msg, opts),
        )
        .await??;
        assert_eq!(run.status, "completed");
        last_tool_json(&self.store, &self.owner.session_id)
    }
}

#[tokio::test]
async fn idle_child_new_turn_status_unread_and_steering() -> Result<()> {
    let mut f = Fixture::new(Agents::default())?;
    let owner = f.owner.session_id.clone();
    let child = f.spawn("first")?;
    let cid = sid(&child);
    let children = || f.manager.status(&owner, &json!({})).unwrap()["children"].clone();
    eventually(DEADLINE, || children()[0]["status"] == "idle").await;
    assert_eq!(children()[0]["unread"], true);
    assert_eq!(f.wait(&child).await?["text"], "answer:first");
    assert_eq!(children()[0]["unread"], false);
    assert_eq!(
        f.manager
            .send(&f.owner, json!({"sessionId": cid, "text": "second"}))?["status"],
        "running"
    );
    assert!(f.wait(&child).await?["text"] == "answer:second" && f.store.runs(cid)?.len() == 2);

    let foreign = owner_ctx(&f.store.create_session("foreign")?.id);
    assert!(
        f.manager
            .status(&foreign.session_id, &json!({"sessionId": cid}))
            .is_err()
    );
    assert!(
        f.manager
            .send(&foreign, json!({"sessionId": cid, "text": "x"}))
            .is_err()
    );

    let reg = f
        .call("agent", json!({"task": "block"}), Default::default())
        .await?;
    f.entered(&reg).await?;
    let rid = sid(&reg);
    assert_eq!(
        f.call(
            "wait",
            json!({"sessionId": rid, "timeoutMs": 0}),
            Default::default()
        )
        .await?["status"],
        "timeout"
    );
    let before = f.store.pending_effects(&owner)?;
    let sent = f
        .call(
            "agent_send",
            json!({"sessionId": rid, "text": "steered"}),
            Default::default(),
        )
        .await?;
    assert!(
        before.len() == 1
            && sent["status"] == "running"
            && f.store.pending_effects(&owner)? == before
    );
    assert_eq!(
        f.call("cancel", json!({"sessionId": rid}), Default::default())
            .await?["status"],
        "cancelled"
    );
    assert!(f.store.pending_effects(&owner)?.is_empty());
    f.manager.shutdown().await
}

#[tokio::test]
async fn explicit_limits_and_depth_two_subtree_cancel() -> Result<()> {
    let limits = Agents {
        max_depth: Some(1),
        max_active_per_parent: Some(1),
        max_active_total: Some(2),
        ..Default::default()
    };
    let mut f = Fixture::new(limits)?;
    let owner = f.owner.session_id.clone();
    let first = f.spawn("block")?;
    f.entered(&first).await?;
    assert!(
        f.spawn("overflow").is_err()
            && f.manager
                .start(&owner_ctx(sid(&first)), json!({"task": "deep"}))
                .is_err()
    );
    let p2 = owner_ctx(&f.store.create_session("p2")?.id);
    let second = f.manager.start(&p2, json!({"task": "block"}))?;
    f.entered(&second).await?;
    let p3 = owner_ctx(&f.store.create_session("p3")?.id);
    assert!(f.manager.start(&p3, json!({"task": "over"})).is_err());
    // Only the direct parent may cancel a child (the `child.cancel` RPC calls this).
    assert!(f.manager.cancel(&p2.session_id, sid(&first)).await.is_err());
    assert_eq!(
        f.manager.cancel(&owner, sid(&first)).await?["status"],
        "cancelled"
    );
    assert_eq!(
        f.wait(&f.spawn("replacement")?).await?["status"],
        "completed"
    );
    f.manager.shutdown().await?;
    assert_eq!(
        f.manager
            .wait(&p2.session_id, sid(&second), Some(0))
            .await?["status"],
        "cancelled"
    );
    Ok(())
}

#[tokio::test]
async fn restart_marks_unknown_reattaches_and_never_replays() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (parent_id, child_id, chat) = {
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("interrupted parent")?;
        let child = store.create_session_with_parent(
            "interrupted child",
            Default::default(),
            Some(&parent.id),
        )?;
        append_tool_calls(
            &store,
            &[
                (&parent.id, vec![("spawn-interrupted", "agent", json!({}))]),
                (&child.id, vec![("effect-interrupted", "effect", json!({}))]),
            ],
        )?;
        (
            parent.id.clone(),
            child.id,
            store.chat_path(&parent.id)?.unwrap(),
        )
    };
    insert_interrupted_effect(
        &chat,
        &parent_id,
        "parent-int",
        "spawn-interrupted",
        "agent",
    )?;
    insert_interrupted_effect(
        &chat,
        &child_id,
        "child-int",
        "effect-interrupted",
        "effect",
    )?;

    let store = Store::open_data_dir(dir.path())?;
    assert!(store.pending_effects(&parent_id)?[0]["state"] == "unknown");
    assert!(store.pending_effects(&child_id)?[0]["state"] == "unknown");
    assert_eq!(store.run("child-int")?.status, "interrupted");
    let (entered, _rx) = mpsc::unbounded_channel();
    let probe = Arc::new(Probe(entered));
    let effects = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CounterTool {
        name: "effect",
        approval: Approval::Confirm,
        calls: effects.clone(),
    }))?;
    let mgr = Arc::new(AgentTools::new(
        store.clone(),
        Harness::new(store.clone(), probe, tools, Default::default()),
        None,
    ));
    let st = mgr.status(&parent_id, &json!({"sessionId": child_id}))?;
    assert!(st["handle"].as_str().unwrap().starts_with("agent:"));
    let mut owner = owner_ctx(&parent_id);
    owner.extensions = allow().into_extensions();
    mgr.send(&owner, json!({"sessionId": child_id, "text": "resume"}))?;
    assert_eq!(
        mgr.wait(&parent_id, &child_id, Some(crate::eventually::wait_ms()))
            .await?["text"],
        "answer:resume"
    );
    assert!(
        effects.load(Ordering::SeqCst) == 0
            && store.pending_effects(&child_id)?[0]["state"] == "unknown"
    );
    mgr.shutdown().await
}

#[path = "child_sessions/deny_inheritance.rs"]
mod deny_inheritance;
