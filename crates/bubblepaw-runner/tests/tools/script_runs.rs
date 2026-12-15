use crate::test_support::Rpc;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    RunOptions, SCRIPT_MODEL, Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::io::BufReader;

struct Host(&'static str, Arc<tokio::sync::Notify>);
#[async_trait]
impl Tool for Host {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.0.into(),
            description: "Test".into(),
            read_only: true,
            approval: Default::default(),
            input_schema: json!({"type":"object"}),
        }
    }
    async fn invoke(&self, _: ToolContext, input: Value) -> Result<ToolResult> {
        if self.0 == "echo" {
            Ok(ToolResult::text(
                json!({"echo": input["value"]}).to_string(),
            ))
        } else {
            self.1.notify_one();
            std::future::pending().await
        }
    }
}

#[tokio::test]
async fn script_runs_host_tools_errors_shared_state_and_cancel() {
    let (root, stalled, mut tools, store) = (
        tempfile::tempdir().unwrap(),
        Arc::new(tokio::sync::Notify::new()),
        ToolRegistry::new(),
        Store::in_memory().unwrap(),
    );
    for name in ["echo", "stall"] {
        tools
            .register_host(Arc::new(Host(name, stalled.clone())))
            .unwrap();
    }
    let _repl = crate::test_support::codemode(root.path(), &mut tools, &store);
    let s = store.create_session("scripts").unwrap().id;
    let model = crate::test_support::JsCells::new(false);
    let h = crate::test_support::js_harness(store.clone(), model.clone(), tools);
    let opts = |c: &str| RunOptions {
        script: Some(c.into()),
        ..Default::default()
    };

    let run = h
        .prompt(
            &s,
            "[auto] Echo",
            opts("return await tools.echo({value:'hi'});"),
        )
        .await
        .unwrap();
    assert!(run.status == "completed" && run.model == SCRIPT_MODEL);
    assert_eq!(
        serde_json::from_str::<Value>(run.text.as_deref().unwrap()).unwrap(),
        json!({"echo":"hi"})
    );
    assert!(
        model.requests.lock().unwrap().is_empty() && store.pending_effects(&s).unwrap().is_empty()
    );
    assert_eq!(
        store.messages(&s).unwrap()[1].provider_state,
        Some(json!({"script":true}))
    );
    let err = h
        .prompt(&s, "[auto] Throw", opts("throw Error('script broke');"))
        .await
        .unwrap();
    assert!(
        err.status == "failed"
            && err.error.as_deref().unwrap().contains("script broke")
            && model.requests.lock().unwrap().is_empty()
    );

    assert_eq!(
        h.prompt(&s, "[auto] Seed", opts("state.seed = 41; return 'seeded';"))
            .await
            .unwrap()
            .status,
        "completed"
    );
    let mr = h
        .prompt(
            &s,
            &json!({"code":"return state.seed + 1;"}).to_string(),
            RunOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        mr.text.as_deref() == Some("finished")
            && crate::test_support::last_tool(&store, &s)
                .text()
                .starts_with("42")
    );
    h.start(&s, "[auto] Stall", opts("await tools.stall({});"))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), stalled.notified())
        .await
        .unwrap();
    assert!(h.cancel(&s));
    let cancelled = tokio::time::timeout(Duration::from_secs(10), h.wait_for_idle(&s))
        .await
        .unwrap()
        .unwrap();
    let pending = store.pending_effects(&s).unwrap();
    assert!(
        cancelled.status == "cancelled" && pending.len() == 1 && pending[0]["state"] == "unknown"
    );
}

#[tokio::test]
async fn cli_and_stdio_script_execution() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("note.txt"), "from the workspace").unwrap();
    let file = temp.path().join("digest.js");
    std::fs::write(&file, "return {read:(await tools.read({path:'note.txt'})).content.includes('from the workspace')};").unwrap();
    let mut cmd = crate::test_support::cli_js(env!("CARGO_BIN_EXE_bubblepaw"), temp.path());
    cmd.arg("--db").arg(temp.path().join("archive.sqlite"));
    let ok = {
        let mut c = crate::test_support::cli_js(env!("CARGO_BIN_EXE_bubblepaw"), temp.path());
        c.arg("--db")
            .arg(temp.path().join("archive.sqlite"))
            .arg("script")
            .arg(&file)
            .output()
            .unwrap()
    };
    assert!(
        ok.status.success()
            && String::from_utf8(ok.stdout)
                .unwrap()
                .starts_with("{\"read\":true}")
    );

    let mut child = tokio::process::Command::from(cmd)
        .arg("stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut rpc = Rpc(
        child.stdin.take().unwrap(),
        BufReader::new(child.stdout.take().unwrap()),
    );
    let session = rpc.call(1, "session.open", json!({"title":"script"})).await["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = rpc
        .call(
            2,
            "run.start",
            json!({"session_id":session,"text":"[auto] Seven","script":"return 3 + 4;"}),
        )
        .await;
    assert!(started.get("error").is_none() && started["result"]["model"] == SCRIPT_MODEL);
    rpc.call(3, "shutdown", json!({})).await;
    drop(rpc);
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}
