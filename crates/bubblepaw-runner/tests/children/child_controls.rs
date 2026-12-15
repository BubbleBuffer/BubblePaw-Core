//! Scripted child API acceptance. No live providers or external web access.
use crate::common::{
    SyncProvider, allow_policy as allow, js_call, js_config, js_host_tools, owner_ctx, sid,
    text_resp, wait_child,
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, ModelRequest, ModelResponse, Provider, Role, RunOptions, Store,
    StreamCallback, StreamEvent, ToolContext, ToolRegistry,
};
use bubblepaw_runner::{
    agents::AgentTools, codemode::CodeMode, config::Agents, tools::ProcessTools,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc};

enum Step {
    Text(String),
    Js(String, String),
    Hang(Option<String>),
}
struct Probe {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<ModelRequest>>,
    entered: mpsc::UnboundedSender<()>,
    dropped: Arc<AtomicUsize>,
    release: Notify,
}
struct Inflight(Arc<AtomicUsize>);
impl Drop for Inflight {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Provider for Probe {
    async fn generate(
        &self,
        req: ModelRequest,
        on_text: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(req);
        let step = {
            self.steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("script exhausted")
        };
        match step {
            Step::Text(t) => Ok(text_resp(t)),
            Step::Js(t, code) => Ok(ModelResponse {
                text: t,
                ..js_call(&code)
            }),
            Step::Hang(stream) => {
                let _i = Inflight(self.dropped.clone());
                if let Some(t) = &stream {
                    on_text(StreamEvent::TextDelta(t));
                }
                self.entered.send(())?;
                self.release.notified().await;
                Ok(text_resp(stream.unwrap_or_else(|| "released".into())))
            }
        }
    }
}
struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    manager: Arc<AgentTools>,
    owner: ToolContext,
    probe: Arc<Probe>,
    entered: mpsc::UnboundedReceiver<()>,
    repl: Arc<CodeMode>,
    processes: Arc<ProcessTools>,
}
impl Fixture {
    fn new(steps: Vec<Step>, limits: Agents) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("parent")?;
        let (tx, entered) = mpsc::unbounded_channel();
        let probe = Arc::new(Probe {
            steps: Mutex::new(steps.into()),
            requests: Mutex::default(),
            entered: tx,
            dropped: Arc::new(AtomicUsize::new(0)),
            release: Notify::new(),
        });
        let (tools, processes, repl) = js_host_tools(dir.path(), &store, false)?;
        let harness = Harness::new(store.clone(), probe.clone(), tools, js_config());
        let manager = Arc::new(
            AgentTools::new(store.clone(), harness, None)
                .with_limits(limits)
                .with_repl(repl.clone())
                .with_processes(processes.clone()),
        );
        let mut owner = owner_ctx(&parent.id);
        owner.extensions = allow().into_extensions();
        Ok(Self {
            _dir: dir,
            store,
            manager,
            owner,
            probe,
            entered,
            repl,
            processes,
        })
    }
    fn start(&self, input: Value) -> Result<Value> {
        self.manager.start(&self.owner, input)
    }
    fn send(&self, input: Value) -> Result<Value> {
        self.manager.send(&self.owner, input)
    }
    async fn wait(&self, child: &Value) -> Result<Value> {
        wait_child(&self.manager, &self.owner.session_id, sid(child)).await
    }
    async fn entered(&mut self) -> Result<()> {
        tokio::time::timeout(
            crate::eventually::WAIT_TIMEOUT.max(Duration::from_secs(8)),
            self.entered.recv(),
        )
        .await?
        .unwrap();
        Ok(())
    }
    async fn shutdown(&self) -> Result<()> {
        self.manager.shutdown().await?;
        self.repl.shutdown().await;
        self.processes.shutdown().await;
        Ok(())
    }
}

#[tokio::test]
async fn timeout_drops_inflight_keeps_stream_incomplete_and_cleans_child_tools() -> Result<()> {
    #[cfg(windows)]
    let cmd = "ping -n 31 127.0.0.1 >nul";
    #[cfg(not(windows))]
    let cmd = "sleep 30";
    let code = format!(
        "const p=await tools.exec({}); text(p.handle);",
        json!({"command": cmd, "background": true})
    );
    let steps = vec![
        Step::Js("last partial".into(), code),
        Step::Hang(Some("unfinished streamed".into())),
        Step::Hang(None),
    ];
    let mut f = Fixture::new(steps, Default::default())?;
    let c = f.start(json!({"task": "work then stream-hang", "timeout": 3000}))?;
    f.entered().await?;
    let csid = sid(&c);
    let entries = |st: Value| st["entries"].as_array().unwrap().clone();
    assert!(
        entries(f.processes.continuation_status(csid))
            .iter()
            .any(|p| p["status"] == "running")
    );
    let rs = f.wait(&c).await?;
    assert!(rs["status"] == "timed_out" && rs["text"] == "unfinished streamed");
    assert!(
        f.probe.dropped.load(Ordering::SeqCst) == 1 && f.store.runs(csid)?[0].status == "cancelled"
    );
    assert!(
        !f.store
            .messages(csid)?
            .iter()
            .any(|m| m.text() == "unfinished streamed" && m.incomplete.is_none())
    );
    assert!(
        entries(f.processes.continuation_status(csid))
            .iter()
            .all(|p| p["status"] != "running")
    );
    assert!(
        f.repl.status(csid)["environments"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let run = f.store.runs(csid)?.into_iter().last().unwrap();
    let (meta, bytes) = f
        .store
        .attachment(csid, &format!("bubblepaw-agent-failure-v1:{}", run.id))?
        .unwrap();
    assert!(!meta.contains("unfinished streamed") && bytes.is_empty());
    f.send(json!({"sessionId": csid, "text": "continue"}))?;
    f.entered().await?;
    let resumed = f.store.runs(csid)?.into_iter().last().unwrap();
    let (controls_meta, _) = f
        .store
        .attachment(csid, &format!("bubblepaw-agent-controls-v1:{}", resumed.id))?
        .unwrap();
    assert!(
        serde_json::from_str::<Value>(&controls_meta)?["timeout"].is_null(),
        "resumed turn must not inherit previous timeout: {controls_meta}"
    );
    assert_eq!(
        f.manager
            .status(&f.owner.session_id, &json!({"sessionId": csid}))?["status"],
        "running"
    );
    f.probe.release.notify_one();
    assert_eq!(f.wait(&c).await?["status"], "completed");
    f.shutdown().await
}

#[tokio::test]
async fn configured_short_reminders_reach_parent_once_per_interval_for_untouched_children()
-> Result<()> {
    let mut f = Fixture::new(
        vec![Step::Hang(None), Step::Hang(None)],
        Agents {
            stale_reminder_secs: 1,
            ..Default::default()
        },
    )?;
    let untouched = f.start(json!({"task": "untouched"}))?;
    f.entered().await?;
    let touched = f.start(json!({"task": "touched"}))?;
    f.entered().await?;
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let seen = reqs.clone();
    let provider = Arc::new(SyncProvider(move |req| {
        seen.lock().unwrap().push(req);
        Ok(text_resp("parent answer"))
    }));
    let mut tools = ToolRegistry::new();
    f.manager.register(&mut tools)?;
    let parent = Harness::new(f.store.clone(), provider, tools, Default::default());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    f.manager
        .status(&f.owner.session_id, &json!({"sessionId": sid(&touched)}))?;
    parent
        .prompt(&f.owner.session_id, "first poll", RunOptions::default())
        .await?;
    parent
        .prompt(&f.owner.session_id, "second poll", RunOptions::default())
        .await?;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    f.send(json!({"sessionId": sid(&touched), "text": "fresh guidance"}))?;
    parent
        .prompt(&f.owner.session_id, "next interval", RunOptions::default())
        .await?;
    {
        let guard = reqs.lock().unwrap();
        assert_eq!(guard.len(), 3);
        let (uh, th) = (
            untouched["handle"].as_str().unwrap(),
            touched["handle"].as_str().unwrap(),
        );
        for (idx, req) in guard.iter().enumerate() {
            let s = serde_json::to_string(req)?;
            assert_eq!(s.matches(uh).count(), 1 + usize::from(idx == 2));
            assert!(!s.contains(th));
        }
    }
    f.shutdown().await
}

#[path = "child_controls/structured.rs"]
mod structured;
