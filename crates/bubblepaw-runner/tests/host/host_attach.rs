//! Attach integration: real `bubblepaw` processes share one data directory.
#![cfg(unix)]

use crate::common::unix_proc::{Proc, WAIT, host_json, result_record};
use crate::common::wait_until;
#[allow(unused_imports)]
use crate::proc_sockets;
use serde_json::{Value, json};
use std::{
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

#[path = "host_attach/delegations.rs"]
mod delegations;
#[path = "host_attach/sessions.rs"]
mod sessions;

struct Lab(tempfile::TempDir);
impl Lab {
    fn new() -> Self {
        let lab = Self(tempfile::tempdir().unwrap());
        let r = lab.0.path();
        let caps = r#"--capabilities={"output_schema":true,"reasoning_effort":true}"#;
        let ext = json!([{"id":"fake","command":env!("CARGO_BIN_EXE_bubblepaw-fake-extension"),"args":[caps],"cwd":r,"env":{"BP_FAKE_STEP_LOG":r.join("steps.jsonl")}}]);
        std::fs::write(r.join("extensions.json"), ext.to_string()).unwrap();
        std::fs::write(r.join("js.toml"), "[agent]\nexecution_mode=\"js\"\n").unwrap();
        lab
    }
    fn dir(&self, n: &str) -> PathBuf {
        let p = self.0.path().join(n);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
    fn cmd(&self, data: &Path, ws: &Path, model: &str, sub: &[&str]) -> Command {
        let r = self.0.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bubblepaw"));
        let (cfg, ext) = (r.join("js.toml"), r.join("extensions.json"));
        cmd.args([
            "--provider",
            "demo",
            "--model",
            model,
            "--approve-all",
            "--json",
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--extensions",
            ext.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
        ]);
        if model == "fake/direct-model" {
            cmd.args(["--set", "agent.execution_mode='native'"]);
        }
        cmd.args(sub)
            .env("BP_FAKE_STEP_LOG", r.join("steps.jsonl"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }
    fn spawn(&self, data: &Path, ws: &Path, name: &'static str, model: &str, sub: &[&str]) -> Proc {
        Proc::spawn(self.0.path(), name, self.cmd(data, ws, model, sub))
    }
    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.0.path().join("steps.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
    fn steps(&self, prompt: &str) -> Vec<Value> {
        self.records()
            .into_iter()
            .filter(|r| {
                r["params"]["messages"].as_array().and_then(|ms| {
                    ms.iter()
                        .rev()
                        .filter(|m| m["role"] == "user")
                        .filter_map(|m| m["content"].as_str())
                        .find(|c| !c.starts_with("[host notice]") && !c.starts_with("<harness "))
                }) == Some(prompt)
            })
            .collect()
    }
    async fn start_host(&self, data: &Path, ws: &Path, prompt: &str, env: &[(&str, &str)]) -> Proc {
        let mut cmd = self.cmd(data, ws, "fake/code-model", &["run", prompt]);
        ext_env(
            &mut cmd,
            "BP_FAKE_EXIT_MARKER",
            self.0.path().join("extension-exited").to_str().unwrap(),
        );
        for (k, v) in env {
            ext_env(&mut cmd, k, v);
        }
        let mut host = Proc::spawn(self.0.path(), "host", cmd);
        host.until("ready", || {
            host_json(data).is_some() && !self.steps(prompt).is_empty()
        })
        .await;
        host
    }
}

fn ext_env(cmd: &mut Command, name: &str, value: &str) {
    cmd.arg("--set").arg(format!(
        "extensions.fake.env.{name}={}",
        toml::Value::String(value.into())
    ));
}

#[tokio::test]
async fn second_run_attaches_with_own_config_workspace_and_permissions() {
    let lab = Lab::new();
    let (data, a, b) = (lab.0.path().join("data"), lab.dir("a"), lab.dir("b"));
    let mut host = lab
        .start_host(
            &data,
            &a,
            "sleep 8000",
            &[
                ("BP_FAKE_REPLY", "host-reply"),
                ("BP_FAKE_REPLY_DELAY_MS", "8000"),
            ],
        )
        .await;

    let meta = host_json(&data).unwrap();
    let ep = PathBuf::from(meta["endpoint"].as_str().unwrap());
    let sock = std::fs::metadata(&ep).unwrap();
    assert!(
        meta.as_object().unwrap().len() == 3
            && meta["pid"].is_u64()
            && meta["protocol_version"].is_u64()
    );
    assert!(ep.file_name().unwrap() == "host.sock" && sock.file_type().is_socket());
    assert!(
        proc_sockets::tcp_listeners(host.pid).is_empty()
            && (sock.permissions().mode() & 0o777) == 0o600
            && (std::fs::metadata(&data).unwrap().permissions().mode() & 0o777) == 0o700
    );

    let mut with_reply = lab.cmd(&data, &a, "fake/code-model", &["run", "ask"]);
    ext_env(&mut with_reply, "BP_FAKE_REPLY", "client-reply");
    with_reply.env("BP_FAKE_REPLY", "unreferenced-client-value");
    let mut rc = Proc::spawn(lab.0.path(), "reply", with_reply);
    let mut ro = lab.spawn(
        &data,
        &b,
        "ro",
        "fake/direct-model",
        &["--read-only", "run", "probe"],
    );
    assert!(
        rc.finish().await.success() && result_record(&rc.stdout())["run"]["text"] == "client-reply"
    );
    assert!(
        ro.finish().await.success()
            && host.running()
            && !result_record(&ro.stdout())["run"]["text"]
                .as_str()
                .unwrap()
                .contains(",write")
    );

    let wr = "js await tools.exec({command:\"sleep 2; echo first > first.txt\"})";
    let mut client = lab.spawn(&data, &b, "client", "fake/code-model", &["run", wr]);
    client
        .until("client step", || !lab.steps(wr).is_empty())
        .await;
    // The host is still serving its own delayed run here; its endpoint goes away with it.
    assert!(data.join("host.sock").exists(), "host endpoint is gone");
    let host_out = host.out.clone();
    host.until("host result", || {
        std::fs::read_to_string(&host_out)
            .unwrap_or_default()
            .contains("\"type\":\"result\"")
    })
    .await;
    let client_status = client.finish().await;
    assert!(
        client_status.success(),
        "client {client_status}: {}",
        client.stderr()
    );
    let host_status = host.finish().await;
    assert!(
        host_status.success(),
        "host {host_status}: {}",
        host.stderr()
    );
    assert!(
        result_record(&host.stdout())["run"]["text"] == "host-reply"
            && !data.join("host.json").exists()
            && !data.join("host.sock").exists()
    );

    let session = result_record(&client.stdout())["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let resume_js = "js await tools.exec({command:\"echo again > again.txt\"})";
    let mut resume = lab.spawn(
        &data,
        &b,
        "resume",
        "fake/code-model",
        &["run", "--session", &session, resume_js],
    );
    assert!(
        resume.finish().await.success()
            && b.join("first.txt").exists()
            && b.join("again.txt").exists()
            && !a.join("again.txt").exists()
    );
}

#[tokio::test]
async fn ctrl_c_and_host_kill_isolate_and_clean_sessions() {
    let lab = Lab::new();
    let (data, a) = (lab.0.path().join("data"), lab.dir("a"));
    let mut host = lab.start_host(&data, &a, "sleep 60000", &[]).await;

    let mut sessions = lab.spawn(&data, &a, "sessions", "fake/code-model", &["sessions"]);
    assert!(
        !sessions.finish().await.success()
            && sessions
                .stderr()
                .contains(&format!("owned by host pid {}", host.pid))
    );

    let mut p = lab.spawn(&data, &a, "int", "fake/code-model", &["run", "hang one"]);
    p.until("hang one", || lab.steps("hang one").len() == 1)
        .await;
    let s0 = &lab.steps("hang one")[0];
    let id = (s0["pid"].as_u64(), s0["id"].as_u64());
    p.signal(libc::SIGINT);
    assert!(
        !p.finish().await.success() && result_record(&p.stdout())["run"]["status"] == "cancelled"
    );
    host.until("cancel", || {
        lab.records()
            .iter()
            .any(|x| (x["pid"].as_u64(), x["cancel"].as_u64()) == id)
    })
    .await;

    let mut victim = lab.spawn(
        &data,
        &a,
        "victim",
        "fake/code-model",
        &["run", "hang victim"],
    );
    victim
        .until("victim step", || lab.steps("hang victim").len() == 1)
        .await;
    host.signal(libc::SIGKILL);
    host.finish().await;
    wait_until(WAIT, || lab.0.path().join("extension-exited").exists()).await;
    assert!(
        !victim.finish().await.success()
            && result_record(&victim.stdout())["run"]["status"] == "interrupted"
            && lab.steps("hang victim").len() == 1
    );
}
