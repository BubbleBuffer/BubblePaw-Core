//! Scripted local coverage for sync `exec` steering, cancel reset, and js tool contract.
use crate::test_support::wait_until;
use bubblepaw_core::{
    CancellationToken, Harness, ModelRequest, Role, RunOptions, Store, ToolRegistry,
};
use bubblepaw_runner::{
    codemode::CodeMode,
    config::ExecConfig,
    tools::{ProcessTools, WorkspaceTools},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const HOLD: &str = if cfg!(windows) {
    "<nul set /p=ready& ping -n 31 127.0.0.1 >nul"
} else {
    "printf ready; sleep 30"
};

struct Fixture {
    _ws: tempfile::TempDir,
    _data: tempfile::TempDir,
    session: String,
    harness: Harness,
    provider: Arc<crate::test_support::JsCells>,
    registry: ToolRegistry,
    processes: Arc<ProcessTools>,
    manager: Arc<CodeMode>,
}
impl Fixture {
    fn new(sync_secs: u64) -> Self {
        let (_ws, _data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cfg = ExecConfig {
            sync_timeout_secs: sync_secs,
            ..ExecConfig::default()
        };
        let processes = Arc::new(
            ProcessTools::with_config(WorkspaceTools::new(_ws.path()).unwrap(), cfg, _data.path())
                .unwrap(),
        );
        let (store, mut registry) = (Store::in_memory().unwrap(), ToolRegistry::new());
        processes.register(&mut registry, &store).unwrap();
        processes.register_wait(&mut registry).unwrap();
        registry.show_always(["exec", "poll", "wait", "jobs"]);
        let manager = crate::test_support::codemode(_ws.path(), &mut registry, &store);
        let session = store.create_session("exec steering").unwrap().id;
        let provider = crate::test_support::JsCells::new(false);
        let harness = crate::test_support::js_harness(store, provider.clone(), registry.clone());
        Self {
            _ws,
            _data,
            session,
            harness,
            provider,
            registry,
            processes,
            manager,
        }
    }
    fn start(&self, code: &str) {
        self.harness
            .start(
                &self.session,
                json!({"code": code}).to_string(),
                RunOptions::default(),
            )
            .unwrap();
    }
    async fn settle(&self) {
        tokio::time::timeout(
            Duration::from_secs(60),
            self.harness.wait_for_idle(&self.session),
        )
        .await
        .unwrap()
        .unwrap();
    }
    async fn until_env(&self, ready: impl Fn(&Value) -> bool) {
        wait_until(|| ready(&self.manager.status(&self.session)["environments"][0])).await;
    }
    fn ctrl(&self, action: &str) -> Value {
        self.manager
            .control(
                &self.session,
                json!({"action": action, "environment": "main"}),
            )
            .unwrap()
    }
    async fn fg_handle(&self) -> String {
        wait_until(|| {
            self.processes.jobs(&self.session).unwrap()["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["foreground"] == true && j["stdoutBytes"] == 5)
        })
        .await;
        let jobs = self.processes.jobs(&self.session).unwrap();
        jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["foreground"] == true && j["stdoutBytes"] == 5)
            .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    async fn invoke(&self, tool: &str, args: Value) -> Value {
        crate::test_support::invoke_json(&self.registry, &self.session, tool, args).await
    }
    async fn close(self) {
        self.harness.cancel(&self.session);
        let _ = tokio::time::timeout(
            Duration::from_secs(60),
            self.harness.wait_for_idle(&self.session),
        )
        .await;
        self.manager.shutdown().await;
        self.processes.shutdown().await;
    }
}

fn tool_reply(req: &ModelRequest) -> (usize, Value) {
    let (i, m) = req
        .messages
        .iter()
        .enumerate()
        .find(|(_, m)| m.role == Role::Tool)
        .unwrap();
    (
        i,
        serde_json::from_str(m.text().split("\n[---]\n").next().unwrap()).unwrap(),
    )
}

#[tokio::test]
async fn steer_cancel_reset_and_model_description() {
    let fc = Fixture::new(20);
    let js = fc
        .registry
        .get("js")
        .unwrap()
        .definition_in(&fc.registry)
        .description
        .to_lowercase();
    assert!(
        js.contains("background:true")
            && js.contains("wait({handle})")
            && js.contains("tools.poll({")
    );
    assert!(
        js.lines()
            .find(|l| l.starts_with("other tools"))
            .unwrap()
            .contains("cancel")
    );
    let cell = format!(
        "const [job, timed] = await Promise.all([tools.exec({{command:{}}}), wait({{ms:60000}})]); return {{job, timed}};",
        json!(HOLD)
    );
    fc.start(&cell);
    let hc = fc.fg_handle().await;
    fc.until_env(|e| e["time_waiting"] == 1).await;
    fc.harness.steer(&fc.session, "new input").unwrap();
    assert!(fc.registry.interrupt_waits(&fc.session) > 0);
    fc.settle().await;
    let exec_id = {
        let reqs = fc.provider.requests.lock().unwrap();
        let last = reqs.last().unwrap();
        let (pos, receipt) = tool_reply(last);
        let input_pos = last
            .messages
            .iter()
            .position(|m| m.role == Role::User && m.text() == "new input")
            .unwrap();
        assert!(
            receipt["status"] == "background" && receipt["time_waiting"] == 1 && pos < input_pos
        );
        receipt["execution_id"].clone()
    };
    fc.ctrl("wake");
    fc.until_env(|e| e["status"] == "idle").await;
    let insp = fc.ctrl("inspect");
    assert!(
        insp["result"]["timed"]["status"] == "woken" && insp["result"]["job"]["reason"] == "steer"
    );
    assert!(insp["result"]["job"]["stdout"] == "ready" && insp["result_execution_id"] == exec_id);
    fc.invoke("cancel", json!({"handle": &hc})).await;
    assert_eq!(
        fc.invoke("wait", json!({"handle": hc, "timeoutMs": 60000}))
            .await["status"],
        "cancelled"
    );

    fc.start(&cell);
    let h2 = fc.fg_handle().await;
    fc.until_env(|e| e["time_waiting"] == 1).await;
    fc.harness.cancel(&fc.session);
    fc.settle().await;
    fc.until_env(|e| {
        e["status"] == "idle" && e["time_waiting"] == 0 && e["generation"].as_u64().unwrap() > 1
    })
    .await;
    assert_eq!(
        fc.invoke("wait", json!({"handle": h2, "timeoutMs": 60000}))
            .await["status"],
        "cancelled"
    );
    let sc = json!({"code":"return await tools.$search('select:exec,poll,wait');"});
    let disc = fc
        .harness
        .call_tool(
            &fc.session,
            "js",
            sc,
            RunOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let defs = serde_json::from_str::<Value>(disc.body().split("\n[---]\n").next().unwrap())
        .unwrap()["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        defs[0]["description"]
            .as_str()
            .unwrap()
            .contains("reason:steer")
            && defs[2]["description"]
                .as_str()
                .unwrap()
                .contains("timeout without cancelling")
    );
    fc.close().await;
}
