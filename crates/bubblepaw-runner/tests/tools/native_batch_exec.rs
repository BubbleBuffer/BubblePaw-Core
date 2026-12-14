//! Native batches run in provider order; background jobs join later; failures don't stop later calls.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    ApprovalMode, ApprovalPolicy, CancellationToken, Harness, HarnessConfig, Message, ModelRequest,
    ModelResponse, Provider, Role, RunOptions, Store, StreamCallback, ToolCall, ToolRegistry,
};
use bubblepaw_runner::tools::register_native_tools;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

type Round = Box<dyn Fn(&ModelRequest) -> ModelResponse + Send + Sync>;
struct Rounds(Vec<Round>, Mutex<Vec<ModelRequest>>);
#[async_trait]
impl Provider for Rounds {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let i = self.1.lock().unwrap().len();
        let resp = self.0[i](&req);
        self.1.lock().unwrap().push(req);
        Ok(resp)
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}
fn calls(c: Vec<ToolCall>) -> Round {
    Box::new(move |_| ModelResponse {
        tool_calls: c.clone(),
        ..Default::default()
    })
}

async fn run(root: &std::path::Path, rounds: Vec<Round>) -> Vec<ModelRequest> {
    let (store, mut tools) = (Store::in_memory().unwrap(), ToolRegistry::new());
    let session = store.create_session("batch").unwrap().id;
    let procs = register_native_tools(&mut tools, root, false, &store).unwrap();
    let provider = Arc::new(Rounds(rounds, Mutex::default()));
    let cfg = HarnessConfig {
        approval: ApprovalPolicy {
            confirm: ApprovalMode::Allow,
            ..Default::default()
        },
        ..Default::default()
    };
    let out = Harness::new(store.clone(), provider.clone(), tools, cfg)
        .prompt(&session, "Run", RunOptions::default())
        .await
        .unwrap();
    procs.shutdown().await;
    assert!(
        out.status == "completed" && store.pending_effects(&session).unwrap().is_empty(),
        "{:?}",
        out.error
    );
    provider.1.lock().unwrap().clone()
}

fn res_of<'a>(req: &'a ModelRequest, id: &str) -> &'a Message {
    req.messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some(id))
        .unwrap()
}
fn json_of(m: &Message) -> Value {
    serde_json::from_str(&m.text()).unwrap()
}
const ECHO_CMD: &str = if cfg!(windows) {
    "echo script-ran"
} else {
    "printf script-ran"
};
fn bg_cmd(n: &str, c: u8) -> String {
    if cfg!(windows) {
        format!("ping -n 2 127.0.0.1 >nul & echo {n} & exit {c}")
    } else {
        format!("sleep 1; printf '{n}'; exit {c}")
    }
}

#[tokio::test]
async fn batch_reads_background_joins_and_mid_batch_failures() {
    let r1 = tempfile::tempdir().unwrap();
    for n in ["one", "two", "three"] {
        std::fs::write(r1.path().join(n), n).unwrap();
    }
    let done = || -> Round {
        Box::new(|_| ModelResponse {
            text: "Done".into(),
            ..Default::default()
        })
    };
    let reads = ["one", "two", "three"]
        .map(|n| call(n, "read", json!({"path":n})))
        .to_vec();
    let reqs = run(r1.path(), vec![calls(reads), done()]).await;
    let texts: Vec<_> = reqs[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.text().into_owned())
        .collect();
    assert_eq!(texts, ["one", "two", "three"]);

    let spawn = vec![
        call(
            "sa",
            "exec",
            json!({"command": bg_cmd("a", 0), "background": true}),
        ),
        call(
            "sb",
            "exec",
            json!({"command": bg_cmd("b", 3), "background": true}),
        ),
    ];
    let join: Round = Box::new(|req| {
        let h = |id: &str| {
            json_of(res_of(req, id))["handle"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        ModelResponse {
            tool_calls: vec![
                call("ja", "wait", json!({"handle": h("sa")})),
                call("jb", "wait", json!({"handle": h("sb")})),
            ],
            ..Default::default()
        }
    });
    let reqs2 = run(r1.path(), vec![calls(spawn), join, done()]).await;
    assert!(
        json_of(res_of(&reqs2[2], "ja"))["exitCode"] == 0
            && json_of(res_of(&reqs2[2], "jb"))["exitCode"] == 3
    );

    let mix = vec![
        call("w", "write", json!({"path": "out.txt", "content": "ok"})),
        call("m", "read", json!({"path":"missing.txt"})),
        call("e", "exec", json!({"command": ECHO_CMD})),
    ];
    let reqs3 = run(r1.path(), vec![calls(mix), done()]).await;
    let ids: Vec<_> = reqs3[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.tool_call_id.as_deref().unwrap())
        .collect();
    assert!(
        ids == ["w", "m", "e"]
            && res_of(&reqs3[1], "m").is_error
            && json_of(res_of(&reqs3[1], "e"))["stdout"]
                .as_str()
                .unwrap()
                .contains("script-ran")
    );
}
