//! Scripted transport checks; no provider network requests.
use crate::runner::{next, open_stdio, response, send, wait_exit};
use serde_json::{Value, json};
use std::{path::Path, process::Command, time::Duration};
use tokio::{
    io::BufReader,
    process::{ChildStdin, ChildStdout},
};

fn host(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_bubblepaw"));
    let args = [
        "--set",
        "agent.execution_mode='js'",
        "--provider",
        "demo",
        "--no-auto-summarize",
        "--approve-all",
        "--workspace",
    ];
    c.args(args)
        .arg(root)
        .arg("--data-dir")
        .arg(root.join("state"));
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("BUBBLEPAW_")) {
        c.env_remove(k);
    }
    c
}

struct Rpc(ChildStdin, BufReader<ChildStdout>, i32);
impl Rpc {
    async fn call(&mut self, m: &str, p: Value) -> Value {
        let id = self.2;
        self.2 += 1;
        send(&mut self.0, id, m, p).await;
        response(&mut self.1, id).await
    }
    async fn turn(&mut self, sid: &str, s: &str) -> Value {
        let p = json!({"session_id": sid, "text": "f", "script": s});
        self.call("run.start", p).await;
        while {
            let ev = next(&mut self.1).await;
            !(ev["params"]["type"] == "session_settled" && ev["params"]["session_id"] == sid)
        } {}
        self.call("session.state", json!({"session_id": sid})).await
    }
}

#[tokio::test]
async fn stdio_and_cli_rewind_restore_files_fork_and_report_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let mut c = host(root.path());
    c.arg("stdio");
    let (child, i, o, _) = open_stdio(c).await;
    let mut rpc = Rpc(i, o, 2);
    let init = rpc.call("initialize", json!({})).await;
    let feats = init["features"].as_array().unwrap();
    assert!(
        ["todo", "question", "rewind"]
            .iter()
            .all(|f| feats.contains(&json!(f)))
    );

    let note = root.path().join("note.txt");
    std::fs::write(&note, "before\n").unwrap();
    let sid = rpc.call("session.open", json!({"title":"rw"})).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pfx = rpc
        .turn(
            &sid,
            "await tools.todo({items:[{text:'b',status:'pending'}]}); return 'b';",
        )
        .await;
    let after = rpc.turn(&sid, "await tools.todo({items:[{text:'a',status:'done'}]}); return await tools.edit({path:'note.txt',old_string:'before',new_string:'after'});").await;
    let msgs = after["messages"].as_array().unwrap();
    let idx = msgs.iter().rposition(|m| m["role"] == "user").unwrap();
    let cutoff = msgs[idx]["id"].as_str().unwrap();

    let res = rpc
        .call(
            "session.rewind",
            json!({"session_id": sid, "message_id": cutoff}),
        )
        .await;
    let f_id = res["session_id"].as_str().unwrap();
    let fork = rpc.call("session.state", json!({"session_id": f_id})).await;
    assert!(f_id != sid && fork["todo"] == pfx["todo"] && fork["question"].is_null());
    let copied = fork["messages"].as_array().unwrap();
    assert_eq!(copied.len(), idx + 1);
    assert!(
        copied
            .iter()
            .zip(&msgs[..=idx])
            .all(|(c, o)| c["id"] != o["id"] && c["content"] == o["content"])
    );
    assert!(
        fork["runs"].as_array().unwrap().is_empty()
            && std::fs::read_to_string(&note).unwrap() == "before\n"
    );
    let src_msgs = rpc.call("session.state", json!({"session_id": sid})).await;
    assert_eq!(src_msgs["messages"], after["messages"]);

    std::fs::write(&note, "outside\n").unwrap();
    let res2 = rpc
        .call(
            "session.rewind",
            json!({"session_id": sid, "message_id": cutoff}),
        )
        .await;
    assert!(res2["session_id"] != sid && res2["conflicts"][0]["path"] == "note.txt");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "outside\n");

    rpc.call("shutdown", json!({})).await;
    drop(rpc);
    wait_exit(child).await;

    std::fs::write(&note, "after\n").unwrap();
    let mut cli_c = host(root.path());
    cli_c.args(["run", &format!("/rewind {cutoff}"), "--session", &sid]);
    let fut = tokio::process::Command::from(cli_c).output();
    let out = tokio::time::timeout(Duration::from_secs(20), fut)
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res3: Value = serde_json::from_slice(&out.stdout).unwrap();
    let store = bubblepaw_core::Store::open_data_dir(root.path().join("state")).unwrap();
    let f3 = res3["session_id"].as_str().unwrap();
    assert!(f3 != sid && std::fs::read_to_string(&note).unwrap() == "before\n");
    assert!(
        store.messages(f3).unwrap().len() == idx + 1
            && store.messages(&sid).unwrap().len() == msgs.len()
    );
}
