//! Scripted CLI transport acceptance; no live model calls.
use crate::test_support::Rpc;
use serde_json::json;
use std::{process::Stdio, time::Duration};
use tokio::io::BufReader;

#[allow(unused_imports)]
use crate::fixture_binary;

#[tokio::test]
async fn stdio_background_releases_sync_exec_and_cancel_removes_spool() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let bin = fixture_binary::resolve(env!("CARGO_BIN_EXE_bubblepaw"), "bubblepaw");
    let mut cmd = crate::test_support::cli_js(&bin.to_string_lossy(), root.path());
    cmd.args([
        "--set",
        &format!("storage.data_dir={}", data.display()),
        "--set",
        "exec.max_output_bytes=64",
        "stdio",
    ]);
    let mut child = tokio::process::Command::from(cmd)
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
    let session = rpc
        .call(1, "session.open", json!({"title":"exec stdio"}))
        .await["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let command = if cfg!(windows) {
        "<nul set /p=ready& ping -n 31 127.0.0.1 >nul"
    } else {
        "printf ready; sleep 30"
    };
    let script = format!("return await tools.exec({});", json!({"command":command}));
    assert!(
        rpc.call(
            2,
            "run.start",
            json!({"session_id":session,"text":"cmd","script":script})
        )
        .await
        .get("error")
        .is_none()
    );

    let mut id = 3;
    let handle = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let listed = rpc
                .call(id, "process.list", json!({"session_id":session}))
                .await;
            id += 1;
            if let Some(j) = listed["result"]["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|j| j["foreground"] == true)
            {
                return j["handle"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let bg = rpc
        .call(
            id,
            "process.background",
            json!({"session_id":session,"handle":handle}),
        )
        .await;
    id += 1;
    assert!(bg["result"]["status"] == "backgrounded" && bg["result"]["reason"] == "user");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let st = rpc
                .call(id, "session.state", json!({"session_id":session}))
                .await;
            id += 1;
            if st["result"]["runs"][0]["status"] == "completed" {
                let msgs = st["result"]["messages"].as_array().unwrap();
                assert!(msgs.iter().any(|m| {
                    m["content"][0]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("backgrounded"))
                }));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        rpc.call(id, "run.cancel", json!({"session_id":session}))
            .await["result"]["requested"],
        true
    );
    assert_eq!(
        std::fs::read_dir(data.join("jobs").join(&session))
            .map(|e| e.count())
            .unwrap_or(0),
        0
    );
    assert!(
        rpc.call(id + 1, "shutdown", json!({}))
            .await
            .get("error")
            .is_none()
    );
    drop(rpc);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
