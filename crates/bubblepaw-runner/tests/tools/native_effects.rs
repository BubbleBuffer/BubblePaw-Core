#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;

use bubblepaw_core::{
    ExecutionMode, Harness, HarnessConfig, Role, RunOptions, Store, ToolCall, ToolRegistry,
};
use bubblepaw_runner::{
    provider::{ScriptedProvider, ScriptedStep},
    tools::register_native_tools,
};
use serde_json::{Value, json};
use std::sync::Arc;

const SLEEP: &str = if cfg!(windows) {
    "ping -n 31 127.0.0.1 >nul"
} else {
    "sleep 30"
};

fn provider(name: &str, arguments: Value) -> Arc<ScriptedProvider> {
    let args = if name == "js" {
        arguments
    } else {
        json!({
            "code": format!("const r = await tools.{name}({arguments}); text(JSON.stringify(r));")
        })
    };
    let calls = vec![ToolCall {
        id: "c1".into(),
        name: "js".into(),
        arguments: args,
    }];
    Arc::new(ScriptedProvider::with_steps(
        vec![ScriptedStep::Calls { calls }],
        "finished",
    ))
}

#[tokio::test]
async fn shared_dispatch_preserves_json_cursors_and_full_exec_objects() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("control.txt"), vec![0; 20000]).unwrap();
    let (store, mut tools) = (Store::in_memory().unwrap(), ToolRegistry::new());
    let s1 = store.create_session("bounded JSON").unwrap().id;
    let procs = register_native_tools(&mut tools, root.path(), false, &store).unwrap();
    let repl = crate::test_support::codemode(root.path(), &mut tools, &store);

    #[cfg(windows)]
    let command = windows_command::powershell_file(
        root.path(),
        "zero.ps1",
        concat!(
            "$b = New-Object byte[] 180000; ",
            "[Console]::OpenStandardOutput().Write($b, 0, 180000); ",
            "[Console]::OpenStandardError().Write($b, 0, 180000)",
        ),
    );
    #[cfg(not(windows))]
    let command = "head -c 180000 /dev/zero; head -c 180000 /dev/zero >&2";
    let code = format!(
        concat!(
            "const p=await tools.exec({}); await wait({{handle:p.handle}}); ",
            "const out=await tools.poll({{handle:p.handle}}); ",
            "if(typeof out!=='object'||out.cursor.stdout!==180000) throw Error('lost'); ",
            "const next=await tools.poll({{handle:p.handle,cursor:out.cursor}}); ",
            "if(next.stdout!=='') throw Error('dup'); ",
            "const r=await tools.read({{path:'control.txt'}}); ",
            "if(r.content.length!==4096||!r.truncated) throw Error('read'); ",
            "text(JSON.stringify({{stdout:out.stdout.length,stderr:out.stderr.length,",
            "m:out.stdout.includes('omitted bytes'),gaps:out.capture.stdout.gaps,",
            "read:r.content.length}}));",
        ),
        json!({"command":command,"yieldMs":0})
    );
    let cfg = HarnessConfig {
        execution_mode: ExecutionMode::Js,
        max_tool_result_bytes: 256 * 1024,
        ..Default::default()
    };
    let h1 = Harness::new(
        store.clone(),
        provider("js", json!({"code":code})),
        tools,
        cfg,
    );
    assert_eq!(
        h1.prompt(&s1, "start", RunOptions::default())
            .await
            .unwrap()
            .status,
        "completed"
    );
    let text = store
        .outputs(&s1, 10)
        .unwrap()
        .into_iter()
        .find_map(|o| o.output["text"].as_str().map(str::to_owned))
        .unwrap();
    let out: Value = serde_json::from_str(&text).unwrap();
    assert!(
        out["stdout"].as_u64().unwrap() <= 16 * 1024
            && out["stderr"].as_u64().unwrap() <= 16 * 1024
    );
    assert!(
        out["m"] == true
            && out["read"] == 4096
            && out["gaps"] == json!([{"from":8064,"to":171936}])
    );
    repl.shutdown().await;
    procs.shutdown().await;
}

#[test]
fn pending_completed_run_recovers_unknown_without_replaying_process() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("archive.sqlite");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (session, repl) = rt.block_on(async {
        let (store, mut tools) = (Store::open(&path).unwrap(), ToolRegistry::new());
        let session = store.create_session("crash").unwrap().id;
        let _procs = register_native_tools(&mut tools, root.path(), false, &store).unwrap();
        let repl = crate::test_support::codemode(root.path(), &mut tools, &store);
        let h = crate::test_support::js_harness(
            store.clone(),
            provider("exec", json!({"command":SLEEP,"yieldMs":0})),
            tools,
        );
        assert_eq!(
            h.prompt(&session, "launch", RunOptions::default())
                .await
                .unwrap()
                .status,
            "completed"
        );
        assert_eq!(
            store.pending_effects(&session).unwrap()[0]["state"],
            "dispatched"
        );
        assert!(store.fork(&session, "blocked").is_err());
        (session, repl)
    });
    drop(rt);
    let rt2 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt2.block_on(async {
        repl.shutdown().await;
        drop(repl);
        let (store, mut tools) = (Store::in_memory().unwrap(), ToolRegistry::new());
        let sid = store.create_session("active").unwrap().id;
        let procs = register_native_tools(&mut tools, root.path(), false, &store).unwrap();
        let repl2 = crate::test_support::codemode(root.path(), &mut tools, &store);
        let h = crate::test_support::js_harness(
            store.clone(),
            provider("exec", json!({"command":SLEEP,"yieldMs":0})),
            tools,
        );
        assert_eq!(
            h.prompt(&sid, "launch", RunOptions::default())
                .await
                .unwrap()
                .status,
            "completed"
        );
        assert!(store.fork(&sid, "blocked").is_err() && h.cancel(&sid));
        procs.shutdown().await;
        crate::test_support::wait_until(|| store.pending_effects(&sid).unwrap().is_empty()).await;
        assert!(store.fork(&sid, "terminal").is_ok());
        repl2.shutdown().await;
    });
    let recovered = Store::open(&path).unwrap();
    let pending = recovered.pending_effects(&session).unwrap();
    assert!(pending.len() == 1 && pending[0]["state"] == "unknown");
    assert_eq!(
        recovered
            .messages(&session)
            .unwrap()
            .iter()
            .filter(|m| m.role == Role::Tool)
            .count(),
        1
    );
}
