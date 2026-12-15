#[allow(unused_imports)]
use crate::fixture_binary;
#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;

use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};

pub(super) fn cli(root: &Path, db: &Path) -> Command {
    let bin = fixture_binary::resolve(env!("CARGO_BIN_EXE_bubblepaw"), "bubblepaw");
    let mut c = Command::new(bin);
    c.args(["--provider", "demo", "--json", "--workspace"])
        .arg(root)
        .arg("--db")
        .arg(db);
    c
}

pub(super) async fn open_stdio(
    cmd: Command,
) -> (Child, ChildStdin, BufReader<ChildStdout>, String) {
    let mut ch = tokio::process::Command::from(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (mut i, mut o) = (
        ch.stdin.take().unwrap(),
        BufReader::new(ch.stdout.take().unwrap()),
    );
    send(&mut i, 1, "session.open", json!({})).await;
    let sid = response(&mut o, 1).await["id"].as_str().unwrap().to_owned();
    (ch, i, o, sid)
}

async fn wait_until<F: FnMut() -> bool>(secs: u64, mut pred: F) {
    tokio::time::timeout(Duration::from_secs(secs), async {
        while !pred() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

pub(super) async fn send(stdin: &mut ChildStdin, id: i32, method: &str, params: Value) {
    let line = format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    );
    stdin.write_all(line.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
}

pub(super) async fn next(o: &mut BufReader<ChildStdout>) -> Value {
    next_for(o, "event").await
}

async fn next_for(o: &mut BufReader<ChildStdout>, phase: &str) -> Value {
    let mut l = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), o.read_line(&mut l))
        .await
        .unwrap_or_else(|e| panic!("{phase}: {e}"))
        .unwrap();
    assert!(n > 0, "eof {phase}");
    serde_json::from_str(&l).unwrap()
}

pub(super) async fn response(o: &mut BufReader<ChildStdout>, id: i32) -> Value {
    loop {
        let r = next_for(o, &format!("rpc {id}")).await;
        if r["id"] == id {
            assert!(r.get("error").is_none(), "{r}");
            return r["result"].clone();
        }
    }
}

async fn try_next(o: &mut BufReader<ChildStdout>, wait: Duration) -> Option<Value> {
    let mut l = String::new();
    let n = tokio::time::timeout(wait, o.read_line(&mut l))
        .await
        .ok()?
        .ok()?;
    (n > 0).then(|| serde_json::from_str(&l).unwrap())
}

pub(super) async fn wait_exit(mut child: Child) {
    let st = tokio::time::timeout(Duration::from_secs(4), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st.success());
}

#[path = "runner/event_gap_recovery.rs"]
mod event_gap_recovery;
#[cfg(windows)]
#[path = "runner/interrupted_effect.rs"]
mod interrupted_effect;
#[path = "runner/provider_cancel.rs"]
mod provider_cancel;
#[path = "runner/storage.rs"]
mod storage;

#[cfg(unix)]
#[tokio::test]
async fn stdio_wakes_an_idle_parent_when_a_background_exec_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let mut cmd = cli(temp.path(), &temp.path().join("archive.sqlite"));
    let args = [
        "--no-auto-summarize",
        "--set",
        "agents.wake_debounce_ms=100",
        "--set",
        "agent.execution_mode='js'",
        "stdio",
    ];
    cmd.args(args);
    let (child, mut i, mut o, sid) = open_stdio(cmd).await;
    let script = "return await tools.exec({command:'sleep 0.2; printf wake',background:true});";
    send(
        &mut i,
        2,
        "run.start",
        json!({"session_id":sid,"text":"bg","script":script}),
    )
    .await;
    let orig = response(&mut o, 2).await["id"].as_str().unwrap().to_owned();
    let (mut wake, mut streamed) = (None, false);
    loop {
        let ev = next(&mut o).await;
        let p = &ev["params"];
        if p["session_id"] != sid || p["run_id"] == orig {
            continue;
        }
        if p["type"] == "run_started" {
            assert!(wake.is_none());
            wake = p["run_id"].as_str().map(str::to_owned);
        }
        streamed |= p["type"] == "paragraph";
        if p["type"] == "session_settled" {
            break;
        }
    }
    assert!(wake.is_some() && streamed);
    send(&mut i, 3, "session.state", json!({"session_id":sid})).await;
    let st = response(&mut o, 3).await;
    let msgs = st["messages"].as_array().unwrap();
    let notice = msgs.iter().find(|m| m["origin"] == "generated").unwrap();
    assert!(
        notice["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Job process:")
    );
    assert_eq!(st["runs"].as_array().unwrap().len(), 2);
    send(&mut i, 4, "shutdown", json!({})).await;
    response(&mut o, 4).await;
    wait_exit(child).await;
}

#[cfg(unix)]
#[tokio::test]
async fn killed_extension_runner_recovers_unknown_effect_and_blocks_reused_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("workspace");
    std::fs::create_dir(&ws).unwrap();
    let (data, ext, log, exit) = (
        temp.path().join("d"),
        temp.path().join("e.json"),
        temp.path().join("s.jsonl"),
        temp.path().join("x.txt"),
    );
    let bin = fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw-fake-extension"),
        "bubblepaw-fake-extension",
    );
    std::fs::write(
        &ext,
        serde_json::to_vec(&json!([{"id":"fake","command":bin,"args":[],"cwd":ws}])).unwrap(),
    )
    .unwrap();
    let effect = "await tools.exec({command:'echo effect >> counter.txt; sleep 5; printf done > effect-finished.txt',yieldMs:30000,timeoutMs:10000});";
    let mk = |extra: &[&str]| {
        let mut c = Command::new(fixture_binary::resolve(
            env!("CARGO_BIN_EXE_bubblepaw"),
            "bubblepaw",
        ));
        c.args([
            "--set",
            "agent.execution_mode='js'",
            "--provider",
            "demo",
            "--model",
            "fake/code-model",
            "--json",
            "--approve-all",
            "--workspace",
        ])
        .arg(&ws)
        .arg("--data-dir")
        .arg(&data)
        .arg("--extensions")
        .arg(&ext)
        .env("BP_FAKE_EFFECT_CODE", effect)
        .env("BP_FAKE_STEP_LOG", &log)
        .env("BP_FAKE_EXIT_MARKER", &exit)
        .args(extra);
        c
    };
    let (mut child, mut i, mut o, sid) = open_stdio(mk(&["stdio"])).await;
    send(
        &mut i,
        2,
        "run.start",
        json!({"session_id":sid,"text":"Exercise effect"}),
    )
    .await;
    let run_id = response(&mut o, 2).await["id"].as_str().unwrap().to_owned();
    let (counter, finished) = (ws.join("counter.txt"), ws.join("effect-finished.txt"));
    wait_until(10, || counter.exists()).await;
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    drop(i);
    wait_until(10, || finished.exists() && exit.exists()).await;

    let store = bubblepaw_core::Store::open(&data).unwrap();
    let recovered = store.messages(&sid).unwrap();
    assert_eq!(store.run(&run_id).unwrap().status, "interrupted");
    assert!(
        recovered.iter().any(
            |m| m.tool_call_id.as_deref() == Some("interrupted-extension-effect") && m.is_error
        )
    );
    let conn = rusqlite::Connection::open(store.chat_path(&sid).unwrap().unwrap()).unwrap();
    let sql = "SELECT count(*) FROM effects WHERE session_id=?1 AND run_id=?2 AND call_id=?3 AND state='unknown'";
    let unk: i64 = conn
        .query_row(
            sql,
            rusqlite::params![sid, run_id, "interrupted-extension-effect"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unk, 1);
    drop((conn, store));

    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::from(mk(&["resume", &sid]))
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let recs: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let res = recs.iter().find(|r| r["type"] == "result").unwrap();
    assert!(
        res["run"]["status"] == "failed"
            && res["run"]["error"].as_str().unwrap().contains("reused")
    );
    assert!(
        std::fs::read_to_string(&counter)
            .unwrap()
            .matches("effect")
            .count()
            == 1
            && !recs.iter().any(|r| r["type"] == "tool_started")
    );
    assert_eq!(
        bubblepaw_core::Store::open(&data)
            .unwrap()
            .messages(&sid)
            .unwrap(),
        recovered
    );
}
