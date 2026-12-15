use bubblepaw_core::ToolRegistry;
use serde_json::{Value, json};
use std::time::Duration;

#[allow(unused_imports)]
use crate::checkpoint_write;
#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;

async fn call(reg: &ToolRegistry, name: &str, input: Value) -> Value {
    crate::test_support::invoke_json(reg, "owner", name, input).await
}
const SLEEP: &str = if cfg!(windows) {
    "ping -n 31 127.0.0.1 >nul"
} else {
    "sleep 30"
};

#[tokio::test]
async fn command_diagnostics_isolation_search_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let store = bubblepaw_core::Store::in_memory().unwrap();
    let mut reg = ToolRegistry::new();
    let procs = checkpoint_write::native_pack(&mut reg, dir.path(), false, &store).unwrap();

    for name in ["z.txt", "b.txt", "a.txt"] {
        checkpoint_write::invoke(
            &store,
            &reg,
            "write",
            json!({"path":name,"content":"one\n"}),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        call(&reg, "search", json!({"maxResults":1})).await["files"][0]["path"],
        "a.txt"
    );

    let nonzero = if cfg!(windows) {
        "<nul set /p=unknown option --bogus>&2& exit 3"
    } else {
        "printf 'unknown option --bogus' >&2; exit 3"
    };
    let res = call(&reg, "exec", json!({"command":nonzero})).await;
    assert!(res["exitCode"] == 3 && res.to_string().matches("unknown option --bogus").count() == 1);
    assert!(res["diagnostic"].as_str().unwrap().contains("code 3"));

    let timed = call(
        &reg,
        "exec",
        json!({"command":SLEEP,"yieldMs":0,"timeoutMs":20}),
    )
    .await;
    let done = call(&reg, "wait", json!({"handle":timed["handle"]})).await;
    assert!(
        done["status"] == "timed_out"
            && done["diagnostic"].as_str().unwrap().contains("terminated")
    );

    #[cfg(windows)]
    let invalid = windows_command::powershell_file(
        dir.path(),
        "invalid.ps1",
        "[Console]::OpenStandardOutput().Write([byte[]]@(255,254),0,2)",
    );
    #[cfg(not(windows))]
    let invalid = json!("printf '\\377\\376'");
    let s = call(&reg, "exec", json!({"command":invalid,"yieldMs":0})).await;
    call(&reg, "wait", json!({"handle":s["handle"]})).await;
    let out = call(&reg, "poll", json!({"handle":s["handle"]})).await;
    assert!(out["exitCode"] == 0 && out["capture"]["stdout"]["lossyUtf8"] == true);
    assert!(
        out["diagnostic"]
            .as_str()
            .unwrap()
            .contains("decoding is lossy")
    );

    let running = call(&reg, "exec", json!({"command":SLEEP,"yieldMs":0})).await;
    assert_eq!(
        call(
            &reg,
            "wait",
            json!({"handle":running["handle"],"timeoutMs":5})
        )
        .await["status"],
        "timeout"
    );
    let wait_t = reg.get("wait").unwrap();
    assert!(
        wait_t
            .invoke(
                crate::test_support::ctx("alien"),
                json!({"handle":running["handle"]})
            )
            .await
            .is_err()
    );
    let bad = wait_t
        .invoke(
            crate::test_support::ctx("owner"),
            json!({"handle":"cell:other"}),
        )
        .await
        .unwrap_err();
    assert!(bad.to_string().contains("unsupported handle"));
    let exec_t = reg.get("exec").unwrap();
    assert!(reg.get("process_run").is_none() && exec_t.cancel_session("alien") == 0);
    assert!(exec_t.cancel_session("owner") == 1 && exec_t.cancel_session("owner") == 0);
    assert_eq!(
        call(&reg, "wait", json!({"handle":running["handle"]})).await["status"],
        "cancelled"
    );

    let run = crate::test_support::ctx("owner");
    let tok = run.cancellation.clone();
    let res = exec_t
        .invoke(run, json!({"command":SLEEP,"yieldMs":0}))
        .await
        .unwrap();
    let started: Value = serde_json::from_str(&res.body()).unwrap();
    tok.cancel();
    assert_eq!(
        call(&reg, "wait", json!({"handle":started["handle"]})).await["status"],
        "cancelled"
    );

    let run2 = crate::test_support::ctx("owner");
    let tok2 = run2.cancellation.clone();
    let waiter = reg.get("wait").unwrap();
    let task = tokio::spawn(async move { waiter.invoke(run2, json!({"ms":86400000})).await });
    tokio::task::yield_now().await;
    tok2.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    procs.shutdown().await;
}
