use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Capabilities, ExecutionMode, Harness, HarnessConfig, Message, ModelRequest,
    ModelResponse, Provider, Role, RunOptions, Store, StreamCallback, ToolCall, ToolContext,
    ToolRegistry, ToolResult,
};
use bubblepaw_runner::{
    artifacts::ArtifactStore,
    codemode::CodeMode,
    provider::{ScriptedProvider, ScriptedStep},
};
use serde_json::Value;
use std::{
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub struct Rpc(
    pub tokio::process::ChildStdin,
    pub BufReader<tokio::process::ChildStdout>,
);
impl Rpc {
    pub async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        let req = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.0
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        self.0.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut line = String::new();
                assert!(self.1.read_line(&mut line).await.unwrap() > 0, "eof");
                let reply: Value = serde_json::from_str(&line).unwrap();
                if reply["id"] == id {
                    return reply;
                }
            }
        })
        .await
        .unwrap()
    }
}

pub fn cli_js(bin: &str, ws: &Path) -> Command {
    let mut cmd = Command::new(bin);
    let flags = [
        "--set",
        "agent.execution_mode='js'",
        "--provider",
        "demo",
        "--no-auto-summarize",
    ];
    cmd.args(flags).arg("--workspace").arg(ws);
    cmd
}

pub async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

pub fn ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: "run".into(),
        invocation_id: "inv".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}

pub fn codemode(root: &Path, tools: &mut ToolRegistry, store: &Store) -> Arc<CodeMode> {
    let art = Arc::new(ArtifactStore::new(root, root.join("artifacts")).unwrap());
    let mode = Arc::new(CodeMode::new(root.to_owned(), art).unwrap());
    mode.register(tools, store).unwrap();
    mode
}

pub async fn invoke_json(reg: &ToolRegistry, sess: &str, name: &str, input: Value) -> Value {
    let res = reg
        .get(name)
        .unwrap()
        .invoke(ctx(sess), input)
        .await
        .unwrap();
    assert!(!res.is_error, "{}", res.body());
    serde_json::from_str(&res.body()).unwrap()
}

pub async fn dispatch_one(
    store: &Store,
    tools: ToolRegistry,
    sess: &str,
    name: &str,
    args: Value,
    cfg: HarnessConfig,
) -> anyhow::Result<ToolResult> {
    let cid = uuid::Uuid::new_v4().to_string();
    let calls = vec![ToolCall {
        id: cid.clone(),
        name: name.into(),
        arguments: args,
    }];
    let prov = Arc::new(ScriptedProvider::with_steps(
        vec![ScriptedStep::Calls { calls }],
        "done",
    ));
    let run = Harness::new(store.clone(), prov, tools, cfg)
        .prompt(sess, "run", RunOptions::default())
        .await?;
    anyhow::ensure!(run.status == "completed", "run failed: {:?}", run.error);
    let msg = store
        .messages(sess)?
        .into_iter()
        .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(&cid))
        .unwrap();
    anyhow::ensure!(store.pending_effects(sess)?.is_empty());
    Ok(if msg.is_error {
        ToolResult::error(msg.text())
    } else {
        ToolResult::text(msg.text())
    })
}

pub fn last_tool(store: &Store, sess: &str) -> Message {
    store
        .messages(sess)
        .unwrap()
        .into_iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .unwrap()
}

pub fn js_harness(store: Store, provider: Arc<dyn Provider>, tools: ToolRegistry) -> Harness {
    Harness::new(
        store,
        provider,
        tools,
        HarnessConfig {
            execution_mode: ExecutionMode::Js,
            ..Default::default()
        },
    )
}

pub fn assert_budget(content: &str, max_tokens: usize) {
    assert!(
        content.len() <= 60 * 1024
            && tiktoken_rs::o200k_base_singleton()
                .encode_ordinary(content)
                .len()
                <= max_tokens
    );
}

pub struct NoProvider;
#[async_trait]
impl Provider for NoProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> anyhow::Result<ModelResponse> {
        panic!("no model")
    }
}

pub struct JsCells {
    pub requests: Mutex<Vec<ModelRequest>>,
    pub vision: bool,
}
impl JsCells {
    pub fn new(vision: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::default(),
            vision,
        })
    }
}
#[async_trait]
impl Provider for JsCells {
    fn capabilities(&self, _: &str) -> Capabilities {
        Capabilities {
            image_input: self.vision,
            ..Default::default()
        }
    }
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> anyhow::Result<ModelResponse> {
        self.requests.lock().unwrap().push(req.clone());
        if let Some(i) = req
            .messages
            .iter()
            .rposition(|m| m.role == Role::User && !m.text().starts_with("<harness "))
            && !req.messages[i + 1..].iter().any(|m| m.role == Role::Tool)
            && let Ok(args) = serde_json::from_str::<Value>(&req.messages[i].text())
            && args.get("code").is_some()
        {
            let tc = ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: "js".into(),
                arguments: args,
            };
            return Ok(ModelResponse {
                tool_calls: vec![tc],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            text: "finished".into(),
            ..Default::default()
        })
    }
}
