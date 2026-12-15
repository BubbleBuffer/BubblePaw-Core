//! Approvals through `js` cells and runner surfaces (docs/approvals.md).
use crate::common::{
    CounterTool, SyncProvider, event_matching, eventually, js_call, js_config, make_repl_raw,
};
use bubblepaw_core::{
    Approval, ApprovalPolicy, ApprovalRecord, Decision, EventKind, Harness, HarnessConfig,
    HarnessEvent, ModelRequest, ModelResponse, Role, RunOptions, Store, ToolRegistry,
};
use bubblepaw_runner::codemode::CodeMode;
use serde_json::{Value, json};
use std::{
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::broadcast,
};

struct Fixture {
    _root: tempfile::TempDir,
    harness: Harness,
    _repl: Arc<CodeMode>,
    session: String,
    calls: Arc<AtomicUsize>,
}
impl Fixture {
    fn new(idle: Duration) -> Self {
        let root = tempfile::tempdir().unwrap();
        let repl = Arc::new(make_repl_raw(root.path()).unwrap().with_idle_limit(idle));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register_host(Arc::new(CounterTool {
                name: "effect",
                approval: Approval::Confirm,
                calls: calls.clone(),
            }))
            .unwrap();
        let store = Store::in_memory().unwrap();
        repl.register(&mut tools, &store).unwrap();
        let session = store.create_session("approvals").unwrap().id;
        let provider = Arc::new(SyncProvider(|req: ModelRequest| {
            if let Some(last) = req.messages.last().filter(|m| m.role == Role::User)
                && let Ok(args) = serde_json::from_str::<Value>(&last.text())
            {
                return Ok(js_call(args["code"].as_str().unwrap()));
            }
            Ok(ModelResponse {
                text: "finished".into(),
                ..Default::default()
            })
        }));
        let cfg = HarnessConfig {
            approval: ApprovalPolicy::default(),
            ..js_config()
        };
        Self {
            _root: root,
            harness: Harness::new(store, provider, tools, cfg),
            _repl: repl,
            session,
            calls,
        }
    }
    fn start(&self, code: &str) -> broadcast::Receiver<HarnessEvent> {
        let ev = self.harness.subscribe();
        self.harness
            .start(
                &self.session,
                json!({"code": code}).to_string(),
                RunOptions::default(),
            )
            .unwrap();
        ev
    }
    fn result(&self) -> String {
        let msgs = self.harness.store().messages(&self.session).unwrap();
        msgs.into_iter()
            .rev()
            .find(|m| m.role == Role::Tool)
            .unwrap()
            .text()
            .into_owned()
    }
}
async fn requested(events: &mut broadcast::Receiver<HarnessEvent>) -> ApprovalRecord {
    let ev = event_matching(events, |e| {
        matches!(e.kind, EventKind::ApprovalRequested { .. })
    })
    .await
    .unwrap();
    let EventKind::ApprovalRequested { approval } = ev.kind else {
        unreachable!()
    };
    approval
}
const CATCHING: &str = "try { const r = await tools.effect({}); return {ran: r.done}; } catch (e) { return {caught: e.message}; }";

#[tokio::test]
async fn js_approval_denial_cancel_and_idle_limit_immunity() {
    let f = Fixture::new(Duration::from_secs(1));
    let mut ev_deny = f.start(CATCHING);
    let deny = requested(&mut ev_deny).await;
    assert!(deny.tool == "effect" && f.calls.load(Ordering::SeqCst) == 0);
    f.harness
        .decide(
            &deny.id,
            Decision::Deny {
                reason: Some("not this file".into()),
            },
        )
        .unwrap();
    f.harness.wait_for_idle(&f.session).await.unwrap();
    assert!(
        f.calls.load(Ordering::SeqCst) == 0
            && f.result().contains("Denied by the user: not this file.")
    );

    let mut ev_cancel = f.start(CATCHING);
    let cancelled = requested(&mut ev_cancel).await;
    assert!(f.harness.cancel(&f.session));
    assert_eq!(
        f.harness.wait_for_idle(&f.session).await.unwrap().status,
        "cancelled"
    );
    eventually(Duration::from_secs(5), || {
        f.harness.pending_approvals(&f.session).unwrap().is_empty()
    })
    .await;
    assert!(
        f.harness
            .decide(&cancelled.id, Decision::Approve)
            .unwrap_err()
            .to_string()
            .contains("already cancelled")
    );

    let mut ev_approve = f.start(CATCHING);
    let approved = requested(&mut ev_approve).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    f.harness.decide(&approved.id, Decision::Approve).unwrap();
    assert_eq!(
        f.harness.wait_for_idle(&f.session).await.unwrap().status,
        "completed"
    );
    assert!(f.calls.load(Ordering::SeqCst) == 1 && f.result().contains("\"ran\":true"));
}

struct StdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i32,
}
impl StdioClient {
    fn spawn(dir: &std::path::Path) -> Self {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
            .args(["--provider", "demo", "--workspace"])
            .arg(dir)
            .arg("--db")
            .arg(dir.join("archive.sqlite"))
            .args(["--read-only", "--confirm", "search", "stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (stdin, stdout) = (
            child.stdin.take().unwrap(),
            BufReader::new(child.stdout.take().unwrap()),
        );
        Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }
    async fn recv(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                tokio::time::timeout(
                    crate::eventually::WAIT_TIMEOUT.max(Duration::from_secs(20)),
                    self.stdout.read_line(&mut line)
                )
                .await
                .unwrap()
                .unwrap()
                    > 0
            );
            let rec: Value = serde_json::from_str(&line).unwrap();
            if pred(&rec) {
                return rec;
            }
        }
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut bytes =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .unwrap();
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).await.unwrap();
        self.stdin.flush().await.unwrap();
        self.recv(|r| r["id"] == id).await
    }
}

#[tokio::test]
async fn stdio_approval_contract() {
    let temp = tempfile::tempdir().unwrap();
    let mut c = StdioClient::spawn(temp.path());
    let session = c.call("session.open", json!({"title":"approvals"})).await["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    c.call(
        "run.start",
        json!({"session_id":session,"text":"Run the demo"}),
    )
    .await;
    let ev = c
        .recv(|r| r["method"] == "event" && r["params"]["type"] == "approval_requested")
        .await;
    let req = &ev["params"];
    assert!(req["approval"]["tool"] == "search" && req["approval"]["state"] == "pending");
    let listed = c.call("approval.list", json!({"session_id":session})).await;
    let id = listed["result"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(id, req["approval"]["id"]);
    assert_eq!(
        c.call(
            "approval.decide",
            json!({"approval_id":id,"decision":"approve"})
        )
        .await["result"]["state"],
        "approved"
    );
    let late = c
        .call(
            "approval.decide",
            json!({"approval_id":id,"decision":"deny","reason":"late"}),
        )
        .await;
    assert!(
        late["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already approved")
    );
    let fin = c
        .recv(|r| r["method"] == "event" && r["params"]["type"] == "run_finished")
        .await;
    assert_eq!(fin["params"]["status"], "completed");
    assert_eq!(
        c.call("approval.list", json!({"session_id":session})).await["result"],
        json!([])
    );
    c.call("shutdown", json!({})).await;
    drop(c.stdin);
    let _ = tokio::time::timeout(Duration::from_secs(5), c.child.wait()).await;
}
