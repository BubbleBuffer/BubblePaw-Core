//! Recursive lifecycle acceptance with scripted providers only.
use super::common::{
    BridgeTool, call_resp, eventually, has_tool_after, owner_ctx, ro_profile, sid, text_resp,
    wait_child,
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, MessageOrigin, ModelRequest, ModelResponse, Provider, Role, Store,
    StreamCallback, ToolContext, ToolRegistry,
};
use bubblepaw_runner::{
    agents::{AgentRegistry, AgentTools},
    config::Agents,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Script(Mutex<HashSet<(String, String)>>);
#[async_trait]
impl Provider for Script {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let idx = req
            .messages
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap();
        let task: Value = req
            .messages
            .iter()
            .rev()
            .filter(|m| m.role == Role::User)
            .find_map(|m| {
                m.text()
                    .lines()
                    .next()
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
            })
            .unwrap_or(json!({}));
        let first = !has_tool_after(&req, idx)
            && self
                .0
                .lock()
                .unwrap()
                .insert((req.session_id, task.to_string()));
        if task["hang"] == true {
            cancel.cancelled().await;
            anyhow::bail!("script cancelled");
        }
        if first && let Some(delay) = task["delay"].as_u64() {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if first && task.get("spawn").is_some() {
            return Ok(call_resp(
                "bridge",
                json!({"tool": "agent", "input": task["spawn"]}),
            ));
        }
        if first && task.get("send").is_some() {
            return Ok(call_resp(
                "bridge",
                json!({"tool": "agent_send", "input": task["send"]}),
            ));
        }
        Ok(text_resp("script answer"))
    }
}
struct Fixture {
    store: Store,
    root: String,
    agents: Arc<AgentTools>,
}
impl Fixture {
    fn new(wake: bool) -> Result<Self> {
        let (store, script) = (Store::in_memory()?, Arc::new(Script::default()));
        let root = store.create_session("root")?.id;
        let limits = Agents {
            auto_wake: wake,
            wake_debounce_ms: 10,
            ..Default::default()
        };
        let agents = AgentTools::new_recursive(
            store.clone(),
            limits,
            Arc::new(AgentRegistry::default()),
            None,
            None,
            |mgr| {
                let mut tools = ToolRegistry::new();
                mgr.register_weak(&mut tools)?;
                tools.register(Arc::new(BridgeTool))?;
                let h = Arc::new(Harness::new(
                    store.clone(),
                    script.clone(),
                    tools,
                    Default::default(),
                ));
                Ok(vec![
                    ro_profile("read-only", h.clone(), Some(20), None),
                    ro_profile("workspace", h, Some(20), None),
                ])
            },
        )?;
        Ok(Self {
            store,
            root,
            agents,
        })
    }
    fn ctx(&self, session: &str) -> ToolContext {
        let mut c = owner_ctx(session);
        c.run_id = self
            .store
            .runs(session)
            .unwrap()
            .last()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        c
    }
    async fn wait(&self, owner: &str, child: &str) -> Result<Value> {
        wait_child(&self.agents, owner, child).await
    }
    async fn children(&self, count: usize) -> Vec<bubblepaw_core::Session> {
        eventually(Duration::from_secs(4), || {
            self.store.list_sessions().unwrap().len() == count + 1
        })
        .await;
        self.store
            .list_sessions()
            .unwrap()
            .into_iter()
            .filter(|s| s.id != self.root)
            .collect()
    }
    fn controls(&self, session: &str) -> Value {
        let run = self.store.runs(session).unwrap().last().unwrap().id.clone();
        serde_json::from_str(
            &self
                .store
                .attachment(session, &format!("bubblepaw-agent-controls-v1:{run}"))
                .unwrap()
                .unwrap()
                .0,
        )
        .unwrap()
    }
}

#[tokio::test]
async fn recursive_budget_depth_profile_clamp_and_cancel_cascade() -> Result<()> {
    let f = Fixture::new(false)?;
    let leaf = json!({"task": json!({}).to_string(), "max_tool_calls": 99});
    let mid = json!({"task": json!({"spawn": leaf}).to_string(), "max_tool_calls": 99});
    let first = f.agents.start(
        &f.ctx(&f.root),
        json!({"task": json!({"spawn": mid}).to_string(), "max_tool_calls": 7}),
    )?;
    let sessions = f.children(3).await;
    for s in &sessions {
        f.wait(s.parent_session_id.as_deref().unwrap(), &s.id)
            .await?;
    }
    let first_id = sid(&first);
    let mid_s = sessions
        .iter()
        .find(|s| s.parent_session_id.as_deref() == Some(first_id))
        .unwrap();
    let gc = sessions
        .iter()
        .find(|s| s.parent_session_id.as_deref() == Some(&mid_s.id))
        .unwrap();
    let calls = |id| f.controls(id)["max_tool_calls"].as_u64();
    assert_eq!(
        [calls(first_id), calls(&mid_s.id), calls(&gc.id)],
        [Some(7), Some(5), Some(3)]
    );
    assert!(
        f.store
            .messages(first_id)?
            .iter()
            .any(|m| m.role == Role::Tool && m.text().contains("5 tool calls left"))
    );
    f.agents.send(
        &f.ctx(&mid_s.id),
        json!({"sessionId": gc.id, "text": json!({"follow-up": true}).to_string()}),
    )?;
    assert!(
        f.wait(&mid_s.id, &gc.id).await?["status"] == "completed"
            && f.store.runs(&gc.id)?.len() == 2
    );

    let send_mid = json!({
        "send": {
            "sessionId": mid_s.id,
            "text": json!({}).to_string(),
            "max_tool_calls": 99,
            "timeout": 9999
        }
    });
    f.agents.send(
        &f.ctx(&f.root),
        json!({
            "sessionId": first_id,
            "text": send_mid.to_string(),
            "max_tool_calls": 4,
            "timeout": 1000
        }),
    )?;
    f.wait(&f.root, first_id).await?;
    eventually(Duration::from_secs(4), || {
        f.store.runs(&mid_s.id).unwrap().len() == 2
    })
    .await;
    assert_eq!(f.wait(first_id, &mid_s.id).await?["status"], "completed");
    let ctrl = f.controls(&mid_s.id);
    assert!(ctrl["max_tool_calls"] == 2 && ctrl["timeout"].as_u64().unwrap() <= 1000);
    f.agents.shutdown().await?;

    let ft = Fixture::new(false)?;
    let hang = json!({"spawn": {"task": json!({"hang": true}).to_string(), "timeout": 9999}});
    ft.agents.start(
        &ft.ctx(&ft.root),
        json!({"task": hang.to_string(), "timeout": 600}),
    )?;
    let ts = ft.children(2).await;
    let tl = ts
        .iter()
        .find(|s| s.parent_session_id.as_deref() != Some(&ft.root))
        .unwrap();
    assert!(ft.controls(&tl.id)["timeout"].as_u64().unwrap() <= 600);
    assert_eq!(
        ft.wait(tl.parent_session_id.as_deref().unwrap(), &tl.id)
            .await?["status"],
        "timed_out"
    );
    ft.agents.shutdown().await?;

    let fw = Fixture::new(true)?;
    let _dw = fw.agents.wake_coordinator().start_driver();
    let mut prof = fw.agents.profile("read-only").unwrap().clone();
    prof.name = "custom-internal-worker".into();
    let w_task = json!({"spawn": {"task": json!({"delay": 100}).to_string()}}).to_string();
    let w = fw
        .agents
        .start_worker(&fw.ctx(&fw.root), prof, json!({"task": w_task}))?;
    let wid = sid(&w);
    assert!(fw.children(2).await.iter().all(|s| s.hidden));
    eventually(Duration::from_secs(4), || {
        fw.store.runs(wid).unwrap().len() == 2
    })
    .await;
    fw.wait(&fw.root, wid).await?;
    assert!(fw.agents.take_reminders(&fw.root).is_empty());
    assert!(
        fw.store.messages(wid)?.iter().any(
            |m| m.origin == Some(MessageOrigin::Generated) && m.text().starts_with("<harness ")
        )
    );
    assert!(
        fw.agents
            .send(
                &fw.ctx(&fw.root),
                json!({"sessionId": wid, "text": "again"})
            )
            .is_err()
    );
    drop(_dw);
    fw.agents.shutdown().await?;

    let fc = Fixture::new(false)?;
    let leaf = json!({"spawn": {"task": json!({"hang": true}).to_string()}}).to_string();
    let nested = json!({"spawn": {"task": leaf}}).to_string();
    let cfirst = fc
        .agents
        .start(&fc.ctx(&fc.root), json!({"task": nested}))?;
    let csessions = fc.children(3).await;
    let cfirst_id = sid(&cfirst);
    fc.wait(&fc.root, cfirst_id).await?;
    let cmid = csessions
        .iter()
        .find(|s| s.parent_session_id.as_deref() == Some(cfirst_id))
        .unwrap();
    eventually(Duration::from_secs(4), || {
        fc.agents.status(cfirst_id, &json!({})).unwrap()["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["sessionId"] == cmid.id && c["state"] == "idle")
    })
    .await;
    assert!(fc.agents.take_reminders(&fc.root).is_empty());
    assert!(
        fc.agents
            .take_reminders(cfirst_id)
            .iter()
            .any(|n| n.text.contains(&cmid.id))
    );
    fc.agents.cancel(&fc.root, cfirst_id).await?;
    for s in csessions {
        assert_eq!(
            fc.agents.status(
                s.parent_session_id.as_deref().unwrap(),
                &json!({"sessionId": s.id})
            )?["state"],
            "cancelled"
        );
    }

    let widen =
        json!({"spawn": {"task": json!({}).to_string(), "profile": "workspace"}}).to_string();
    let child = fc.agents.start(&fc.ctx(&fc.root), json!({"task": widen}))?;
    fc.wait(&fc.root, sid(&child)).await?;
    assert!(
        fc.store
            .messages(sid(&child))?
            .iter()
            .any(|m| m.role == Role::Tool && m.text().contains("cannot broaden"))
    );
    fc.agents.shutdown().await
}
