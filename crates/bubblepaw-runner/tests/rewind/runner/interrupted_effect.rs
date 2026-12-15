use super::*;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    },
};

struct OwnedProc(HANDLE, u32);
impl Drop for OwnedProc {
    fn drop(&mut self) {
        unsafe {
            if WaitForSingleObject(self.0, 0) == WAIT_TIMEOUT {
                TerminateProcess(self.0, 1);
                WaitForSingleObject(self.0, 2000);
            }
            CloseHandle(self.0);
        }
    }
}

#[tokio::test]
async fn killed_runner_recovers_unknown_effect_without_repeating_it() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("workspace");
    std::fs::create_dir(&ws).unwrap();
    let script = "[IO.File]::WriteAllText('effect-child.pid', [string]$PID); Add-Content counter.txt effect; Start-Sleep -Seconds 30; Set-Content effect-finished.txt done";
    let cmd_str = windows_command::powershell_file(&ws, "interrupted-effect.ps1", script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let handler = |axum::extract::State(c): axum::extract::State<Value>,
                       _: axum::Json<Value>| async move {
            let args = json!({"code": format!("await tools.exec({});", json!({"command":c,"yieldMs":30000,"timeoutMs":60000}))});
            let done = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"i","call_id":"crash-effect","name":"js","arguments":args.to_string()}]}});
            (
                [("content-type", "text/event-stream")],
                format!("data: {done}\n\n"),
            )
        };
        axum::serve(
            listener,
            axum::Router::new()
                .route("/responses", axum::routing::post(handler))
                .with_state(cmd_str),
        )
        .await
        .unwrap();
    });
    let db = temp.path().join("archive.sqlite");
    let mut cmd = Command::new(fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw"),
        "bubblepaw",
    ));
    let url = format!("http://{addr}");
    cmd.args([
        "--set",
        "agent.execution_mode='js'",
        "--provider",
        "api",
        "--base-url",
        &url,
        "--summary-model",
        "api/gpt-6-luna",
        "--workspace",
    ])
    .arg(&ws)
    .arg("--db")
    .arg(&db)
    .arg("stdio")
    .env("OPENAI_API_KEY", "synthetic-fixture");
    let (mut child, mut i, mut o, sid) = open_stdio(cmd).await;
    send(
        &mut i,
        2,
        "run.start",
        json!({"session_id":sid,"text":"Exercise interrupted effect"}),
    )
    .await;
    response(&mut o, 2).await;
    let (counter, finished) = (ws.join("counter.txt"), ws.join("effect-finished.txt"));
    wait_until(10, || {
        std::fs::read_to_string(&counter).is_ok_and(|t| t.trim() == "effect")
    })
    .await;
    let pid: u32 = std::fs::read_to_string(ws.join("effect-child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
    assert!(!h.is_null(), "open pid {pid}");
    let proc_handle = OwnedProc(h, pid);
    assert_eq!(
        unsafe { WaitForSingleObject(proc_handle.0, 0) },
        WAIT_TIMEOUT,
        "pid {}",
        proc_handle.1
    );
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    assert_eq!(
        unsafe { WaitForSingleObject(proc_handle.0, 5000) },
        WAIT_OBJECT_0,
        "pid {}",
        proc_handle.1
    );
    assert!(!finished.exists());

    let hist = cli(&ws, &db).args(["history", &sid]).output().unwrap();
    assert!(hist.status.success());
    let msgs: Vec<Value> = serde_json::from_slice(&hist.stdout).unwrap();
    assert!(msgs.iter().any(|m| m["role"] == "tool"
        && m["is_error"] == true
        && m["content"].as_str().unwrap().contains("unknown")));
    assert!(
        cli(&ws, &db)
            .args(["--read-only", "resume", &sid])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(std::fs::read_to_string(counter).unwrap().lines().count() == 1 && !finished.exists());
    server.abort();
}
