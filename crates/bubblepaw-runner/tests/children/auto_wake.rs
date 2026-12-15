//! Scripted runner/library acceptance. No paid or live model requests.
use crate::common::{
    BridgeTool, CounterTool, eventually as wait_until, owner_ctx, ro_profile, sid, text_resp,
};
#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Approval, CancellationToken, Harness, MessageOrigin, ModelRequest, ModelResponse, Provider,
    Role, RunOptions, Store, StreamCallback, StreamEvent, ToolCall, ToolRegistry,
};
use bubblepaw_runner::{
    agents::{AgentRegistry, AgentTools},
    config::Agents,
    tools::{ProcessTools, WorkspaceTools},
    wake::{WakeCoordinator, WakeDriver},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, atomic::AtomicUsize},
    time::Duration,
};
use tokio::sync::{Notify, mpsc};

struct Probe(mpsc::UnboundedSender<String>, Notify);
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        on_text: StreamCallback,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let input = req
            .messages
            .iter()
            .rfind(|m| m.role == Role::User)
            .map(|m| m.text().into_owned())
            .unwrap_or_default();
        let has_tool = req.messages.iter().any(|m| m.role == Role::Tool);
        if input == "stream-timeout" {
            on_text(StreamEvent::TextDelta("transient child fragment"));
            self.0.send(req.session_id)?;
            cancel.cancelled().await;
            anyhow::bail!("synthetic streaming cancellation");
        }
        if matches!(input.as_str(), "gate" | "leaf") || (input == "busy-tools" && !has_tool) {
            self.0.send(req.session_id)?;
            tokio::select! { _ = cancel.cancelled() => anyhow::bail!("cancelled"), _ = self.1.notified() => {} }
        }
        let tool = match (input.as_str(), has_tool) {
            ("nested", false) => Some((
                "bridge",
                json!({"tool": "agent", "input": {"task": "leaf"}}),
            )),
            ("busy-tools", false) => Some(("noop", json!({}))),
            _ => None,
        };
        Ok(match tool {
            Some((name, arguments)) => ModelResponse {
                tool_calls: vec![ToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: name.into(),
                    arguments,
                }],
                ..Default::default()
            },
            None => text_resp(format!("answer:{input}")),
        })
    }
}
struct Fixture {
    store: Store,
    root: Arc<Harness>,
    tools: ToolRegistry,
    parent: String,
    agents: Arc<AgentTools>,
    probe: Arc<Probe>,
    entered: mpsc::UnboundedReceiver<String>,
    wake: Arc<WakeCoordinator>,
}
impl Fixture {
    fn new(
        debounce: u64,
        max_retained: Option<usize>,
        procs: Option<&Arc<ProcessTools>>,
    ) -> Result<Self> {
        let store = Store::in_memory()?;
        let parent = store.create_session("parent")?.id;
        let (tx, entered) = mpsc::unbounded_channel();
        let probe = Arc::new(Probe(tx, Notify::new()));
        let wake = Arc::new(WakeCoordinator::new(true, Duration::from_millis(debounce)));
        let registry = Arc::new(AgentRegistry::default().with_wake(wake.clone()));
        let config = Agents {
            auto_wake: true,
            wake_debounce_ms: debounce,
            max_retained,
            ..Default::default()
        };
        let agents =
            AgentTools::new_recursive(store.clone(), config, registry, None, None, |mgr| {
                let mut tools = ToolRegistry::new();
                mgr.register_weak(&mut tools)?;
                tools.register(Arc::new(BridgeTool))?;
                let h = Arc::new(Harness::new(
                    store.clone(),
                    probe.clone(),
                    tools,
                    Default::default(),
                ));
                Ok(vec![ro_profile("read-only", h, Some(12), None)])
            })?;
        let mut tools = ToolRegistry::new();
        agents.register(&mut tools)?;
        tools.register(Arc::new(CounterTool {
            name: "noop",
            approval: Approval::None,
            calls: Arc::new(AtomicUsize::new(0)),
        }))?;
        if let Some(p) = procs {
            p.set_wake(wake.clone());
            p.set_store(store.clone());
            p.register(&mut tools, &store)?;
        }
        let root = Arc::new(Harness::new(
            store.clone(),
            probe.clone(),
            tools.clone(),
            Default::default(),
        ));
        Ok(Self {
            store,
            root,
            tools,
            parent,
            agents,
            probe,
            entered,
            wake,
        })
    }
    fn drive(&self) -> (impl Drop + use<>, WakeDriver) {
        (
            self.wake.register_harness(self.root.clone()),
            self.wake.start_driver(),
        )
    }
    fn start(&self, task: &str) -> Result<Value> {
        self.agents
            .start(&owner_ctx(&self.parent), json!({"task": task}))
    }
    async fn entered(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(3), self.entered.recv())
            .await
            .unwrap()
            .unwrap()
    }
    fn notices(&self, session: &str) -> Vec<String> {
        self.store
            .messages(session)
            .unwrap()
            .into_iter()
            .filter(|m| {
                m.origin == Some(MessageOrigin::Generated) && m.text().starts_with("<harness ")
            })
            .map(|m| m.text().into_owned())
            .collect()
    }
    fn child_idle(&self, id: &str) -> bool {
        let val = self.agents.status(&self.parent, &json!({})).unwrap();
        val["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["sessionId"] == id && c["status"] == "idle")
    }
}
fn timeout() -> Duration {
    Duration::from_secs(if cfg!(windows) { 15 } else { 4 })
}
async fn eventually(predicate: impl FnMut() -> bool) {
    wait_until(timeout(), predicate).await;
}
async fn wake_barrier(store: &Store, wake: &WakeCoordinator) -> Result<()> {
    let sentinel = store.create_session("wake barrier")?.id;
    wake.publish_required(&sentinel, "barrier", "barrier".into());
    eventually(|| !store.runs(&sentinel).unwrap().is_empty()).await;
    Ok(())
}
fn gated_cmd(_root: &Path) -> Value {
    #[cfg(windows)]
    return windows_command::powershell_file(
        _root,
        "gated-completion.ps1",
        "$watcher = New-Object IO.FileSystemWatcher ((Get-Location).Path), 'release'; $watcher.EnableRaisingEvents = $true; Set-Content -LiteralPath ready -Value ready -NoNewline; while (!(Test-Path -LiteralPath release)) { $null = $watcher.WaitForChanged([IO.WatcherChangeTypes]::Created, 1000) }; $watcher.Dispose(); [Console]::Write('completed')",
    );
    #[cfg(not(windows))]
    json!(": > ready; while [ ! -f release ]; do sleep 0.02; done; printf completed")
}

#[tokio::test]
async fn idle_batching_busy_consume_and_direct_read_cancels_wake() -> Result<()> {
    let mut f = Fixture::new(60, None, None)?;
    let _g = f.drive();
    let (c1, c2) = (f.start("first")?, f.start("second")?);
    eventually(|| f.notices(&f.parent).len() == 1).await;
    f.root.wait_for_idle(&f.parent).await?;
    let notices = f.notices(&f.parent);
    assert!(notices[0].contains(sid(&c1)) && notices[0].contains(sid(&c2)));
    assert!(f.store.runs(&f.parent)?.len() == 1 && f.agents.take_reminders(&f.parent).is_empty());

    let direct = f.start("direct")?;
    f.agents
        .wait(&f.parent, direct["handle"].as_str().unwrap(), Some(3000))
        .await?;
    wake_barrier(&f.store, &f.wake).await?;
    assert_eq!(f.store.runs(&f.parent)?.len(), 1);

    f.root
        .start(&f.parent, "busy-tools", RunOptions::default())?;
    assert_eq!(f.entered().await, f.parent);
    let c3 = f.start("child")?;
    eventually(|| f.child_idle(sid(&c3))).await;
    wake_barrier(&f.store, &f.wake).await?;
    f.probe.1.notify_waiters();
    f.root.wait_for_idle(&f.parent).await?;
    wake_barrier(&f.store, &f.wake).await?;
    assert!(
        f.store.runs(&f.parent)?.len() == 2
            && f.notices(&f.parent).len() == 2
            && f.notices(&f.parent)[1].contains(sid(&c3))
    );
    Ok(())
}

#[tokio::test]
async fn nested_visible_parent_eviction_and_terminal_mixed_wakes() -> Result<()> {
    let mut f = Fixture::new(20, Some(2), None)?;
    let _g = f.drive();
    let parent = f.start("nested")?;
    let leaf_id = f.entered().await;
    let cid = sid(&parent);
    eventually(|| f.child_idle(cid)).await;
    f.start("replacement")?;
    let st = f.agents.status(&f.parent, &json!({}))?;
    assert!(
        st["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["sessionId"] == cid && e["handle"].is_null())
    );
    f.probe.1.notify_waiters();
    eventually(|| f.store.runs(cid).unwrap().len() == 2 && f.child_idle(cid)).await;
    assert!(f.notices(cid).len() == 1 && f.notices(cid)[0].contains(&leaf_id));

    let mut fs = Fixture::new(10, None, None)?;
    let _gs = fs.drive();
    let c = fs.start("gate")?;
    fs.entered().await;
    fs.agents
        .cancel(&fs.parent, c["handle"].as_str().unwrap())
        .await?;
    eventually(|| fs.notices(&fs.parent).len() == 1).await;
    assert!(fs.notices(&fs.parent)[0].contains("status cancelled"));
    let st = fs.agents.start(
        &owner_ctx(&fs.parent),
        json!({"task": "stream-timeout", "timeout": 200}),
    )?;
    assert_eq!(fs.entered().await, sid(&st));
    eventually(|| fs.notices(&fs.parent).len() == 2).await;
    fs.root.wait_for_idle(&fs.parent).await?;
    let n1 = &fs.notices(&fs.parent)[1];
    assert!(n1.contains("status timed_out") && !n1.contains("transient child fragment"));
    assert_eq!(
        fs.agents.wait(&fs.parent, sid(&st), Some(3000)).await?["text"],
        "transient child fragment"
    );

    let ws = tempfile::tempdir()?;
    let procs = Arc::new(ProcessTools::new(WorkspaceTools::new(ws.path())?));
    let mut fm = Fixture::new(100, None, Some(&procs))?;
    let _gm = fm.drive();
    let exec_in = json!({"command": gated_cmd(ws.path()), "background": true, "timeoutMs": timeout().as_millis()});
    let rec: Value = serde_json::from_str(
        &fm.tools
            .get("exec")
            .unwrap()
            .invoke(owner_ctx(&fm.parent), exec_in)
            .await?
            .body(),
    )?;
    eventually(|| ws.path().join("ready").exists()).await;
    let child = fm.start("gate")?;
    assert_eq!(fm.entered().await, sid(&child));
    std::fs::write(ws.path().join("release"), b"release\n")?;
    let poll_in = json!({"handle": rec["handle"], "yieldMs": timeout().as_millis(), "cursor": {"stdout": 0, "stderr": 0}});
    let polled: Value = serde_json::from_str(
        &fm.tools
            .get("poll")
            .unwrap()
            .invoke(owner_ctx(&fm.parent), poll_in)
            .await?
            .body(),
    )?;
    assert!(
        polled["status"] == "exited" && polled["exitCode"] == 0 && polled["stdout"] == "completed",
        "{polled}"
    );
    fm.probe.1.notify_waiters();
    eventually(|| fm.notices(&fm.parent).len() == 1).await;
    fm.root.wait_for_idle(&fm.parent).await?;
    let m0 = &fm.notices(&fm.parent)[0];
    assert!(m0.contains(sid(&child)) && m0.contains(rec["handle"].as_str().unwrap()));
    procs.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn unfinished_exec_is_not_replayed_or_claimed_complete_on_recovery() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let procs = Arc::new(ProcessTools::new(WorkspaceTools::new(workspace.path())?));
    let fm = Fixture::new(10, None, Some(&procs))?;
    fm.tools
        .get("exec")
        .unwrap()
        .invoke(
            owner_ctx(&fm.parent),
            json!({"command": gated_cmd(workspace.path()), "background": true}),
        )
        .await?;
    let restored = ProcessTools::new(WorkspaceTools::new(workspace.path())?);
    restored.set_store(fm.store.clone());
    assert!(restored.take_reminders(&fm.parent).is_empty());
    assert!(
        restored.jobs(&fm.parent)?["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    procs.shutdown().await;
    Ok(())
}
