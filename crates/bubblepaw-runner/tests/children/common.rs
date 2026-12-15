use anyhow::{Result, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    Approval, ApprovalMode, ApprovalPolicy, CancellationToken, ExecutionMode, Harness,
    HarnessConfig, HarnessEvent, Message, ModelRequest, ModelResponse, Provider, Role, Store,
    StreamCallback, Tool, ToolCall, ToolContext, ToolDefinition, ToolDispatcher, ToolRegistry,
    ToolResult,
};
use bubblepaw_runner::{
    agents::{AgentProfile, AgentTools},
    artifacts::ArtifactStore,
    codemode::CodeMode,
    tools::{ProcessTools, register_native_tools},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;

pub const DEADLINE: Duration = crate::eventually::WAIT_TIMEOUT;
pub fn allow_policy() -> ApprovalPolicy {
    ApprovalPolicy {
        confirm: ApprovalMode::Allow,
        ..Default::default()
    }
}
pub fn js_config() -> HarnessConfig {
    HarnessConfig {
        execution_mode: ExecutionMode::Js,
        ..Default::default()
    }
}
pub fn owner_ctx(session_id: &str) -> ToolContext {
    ToolContext {
        session_id: session_id.into(),
        run_id: "fixture-run".into(),
        invocation_id: uuid::Uuid::new_v4().to_string(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}
pub fn js_call(code: &str) -> ModelResponse {
    call_resp("js", json!({"code": code}))
}
pub fn call_resp(name: &str, arguments: Value) -> ModelResponse {
    let call = ToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.into(),
        arguments,
    };
    ModelResponse {
        tool_calls: vec![call],
        ..Default::default()
    }
}
pub fn text_resp(text: impl Into<String>) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        ..Default::default()
    }
}
pub fn last_user(req: &ModelRequest) -> Option<(usize, String)> {
    let idx = req.messages.iter().rposition(|m| m.role == Role::User)?;
    Some((idx, req.messages[idx].text().into_owned()))
}
pub fn has_tool_after(req: &ModelRequest, idx: usize) -> bool {
    req.messages[idx + 1..].iter().any(|m| m.role == Role::Tool)
}
pub fn sid(v: &Value) -> &str {
    v["sessionId"].as_str().unwrap()
}

pub struct SyncProvider<F>(pub F);
#[async_trait]
impl<F: Fn(ModelRequest) -> Result<ModelResponse> + Send + Sync> Provider for SyncProvider<F> {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        (self.0)(req)
    }
}

#[derive(Default)]
pub struct CodeScript(Mutex<HashSet<(String, String)>>);
#[async_trait]
impl Provider for CodeScript {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let task = req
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
        let first = self
            .0
            .lock()
            .unwrap()
            .insert((req.session_id.clone(), task.to_string()));
        Ok(match task["code"].as_str().filter(|_| first) {
            Some(code) => js_call(code),
            None => text_resp("script finished"),
        })
    }
}

pub async fn wait_child(mgr: &AgentTools, owner: &str, child: &str) -> Result<Value> {
    let r = mgr
        .wait(owner, child, Some(crate::eventually::wait_ms()))
        .await?;
    assert_ne!(r["status"], "timeout", "child failed to settle: {r}");
    Ok(r)
}
pub fn make_repl(dir: &Path) -> Result<Arc<CodeMode>> {
    Ok(Arc::new(CodeMode::new(
        dir.to_owned(),
        Arc::new(ArtifactStore::new(dir, dir.join("artifacts"))?),
    )?))
}
pub fn js_host_tools(
    dir: &Path,
    store: &Store,
    writable: bool,
) -> Result<(ToolRegistry, Arc<ProcessTools>, Arc<CodeMode>)> {
    let mut tools = ToolRegistry::new();
    let procs = register_native_tools(&mut tools, dir, writable, store)?;
    let repl = make_repl(dir)?;
    repl.register(&mut tools, store)?;
    Ok((tools, procs, repl))
}
pub fn ro_profile(
    name: &str,
    harness: Arc<Harness>,
    max_rounds: Option<usize>,
    approval: Option<ApprovalPolicy>,
) -> AgentProfile {
    AgentProfile {
        name: name.into(),
        description: "fixture".into(),
        harness,
        model: None,
        max_rounds,
        approval,
    }
}

pub struct CounterTool {
    pub name: &'static str,
    pub approval: Approval,
    pub calls: Arc<AtomicUsize>,
}
#[async_trait]
impl Tool for CounterTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: "fixture".into(),
            input_schema: json!({"type":"object"}),
            read_only: self.approval == Approval::None,
            approval: self.approval,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text(json!({"done": true}).to_string()))
    }
}

pub struct BridgeTool;
#[async_trait]
impl Tool for BridgeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bridge".into(),
            description: "scripted host call".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Approval::None,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        unreachable!()
    }
    async fn invoke_with_dispatcher(
        &self,
        context: ToolContext,
        input: Value,
        dispatcher: ToolDispatcher,
    ) -> Result<ToolResult> {
        let target = input["target"]
            .as_str()
            .or_else(|| input["tool"].as_str())
            .unwrap();
        let result = dispatcher
            .invoke(context, target, input["input"].clone())
            .await?;
        Ok(ToolResult {
            pending: false,
            ..result
        })
    }
}

pub async fn event_matching(
    events: &mut broadcast::Receiver<HarnessEvent>,
    pred: impl Fn(&HarnessEvent) -> bool,
) -> Result<HarnessEvent> {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let ev = events.recv().await?;
            if pred(&ev) {
                return Ok(ev);
            }
        }
    })
    .await?
}
pub async fn eventually(timeout: Duration, mut pred: impl FnMut() -> bool) {
    tokio::time::timeout(timeout, async {
        while !pred() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
pub fn last_tool_json(store: &Store, session: &str) -> Result<Value> {
    let msg = store
        .messages(session)?
        .into_iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .unwrap();
    ensure!(!msg.is_error, "{}", msg.text());
    Ok(serde_json::from_str(
        msg.text().split("\n[---]\n").next().unwrap(),
    )?)
}
pub fn insert_interrupted_effect(
    chat: &Path,
    session: &str,
    run_id: &str,
    call_id: &str,
    name: &str,
) -> Result<()> {
    let conn = rusqlite::Connection::open(chat)?;
    let run = json!({
        "id": run_id,
        "session_id": session,
        "model": "scripted",
        "status": "running",
        "text": null,
        "error": null,
        "started_at": "2026-10-15T00:00:00Z",
        "ended_at": null,
        "usage": null
    });
    conn.execute(
        "INSERT INTO runs(id,session_id,status,data) VALUES(?1,?2,'running',?3)",
        rusqlite::params![run_id, session, run.to_string()],
    )?;
    conn.execute(
        "INSERT INTO effects(id,session_id,run_id,call_id,state,detail) VALUES(?1,?2,?3,?1,'dispatched',?4)",
        rusqlite::params![
            call_id,
            session,
            run_id,
            json!({"id": call_id, "name": name, "arguments": {}}).to_string()
        ],
    )?;
    Ok(())
}
pub type ToolCallEntry<'a> = (&'a str, Vec<(&'a str, &'a str, Value)>);
pub fn append_tool_calls(store: &Store, entries: &[ToolCallEntry<'_>]) -> Result<()> {
    let batch: Vec<_> = entries
        .iter()
        .map(|(s, calls)| Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: (*s).into(),
            role: Role::Assistant,
            content: bubblepaw_core::text_blocks(String::new()),
            tool_calls: calls
                .iter()
                .map(|(id, name, args)| ToolCall {
                    id: (*id).into(),
                    name: (*name).into(),
                    arguments: args.clone(),
                })
                .collect(),
            created_at: "2026-10-15T00:00:00Z".into(),
            ..Default::default()
        })
        .collect();
    store.append_batch(&batch)
}
pub fn git(path: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
pub fn git_commit(path: &Path, paths: &[&str], message: &str) -> Result<()> {
    let mut add = vec!["add"];
    add.extend_from_slice(paths);
    git(path, &add)?;
    git(
        path,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        ],
    )?;
    Ok(())
}
