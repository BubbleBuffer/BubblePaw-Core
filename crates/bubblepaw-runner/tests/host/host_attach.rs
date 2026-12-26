//! Attach integration: real `bubblepaw` processes share one data directory.

use crate::common::proc::{Proc, WAIT, host_json, result_record};
use crate::common::wait_until;
#[cfg(unix)]
use crate::proc_sockets;
use bubblepaw_runner::{host_transport::connect, rpc_session::read_record_async};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt, process::Command};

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
        ])
        .args(sub)
        .env("BP_FAKE_STEP_LOG", r.join("steps.jsonl"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
        cmd
    }
    fn spawn(&self, data: &Path, ws: &Path, name: &'static str, model: &str, sub: &[&str]) -> Proc {
        Proc::spawn(self.0.path(), name, self.cmd(data, ws, model, sub))
    }
    fn steps(&self, prompt: &str) -> Vec<Value> {
        std::fs::read_to_string(self.0.path().join("steps.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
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
    async fn start_host(&self, data: &Path, ws: &Path, prompt: &str) -> Proc {
        let mut cmd = self.cmd(data, ws, "fake/code-model", &["run", prompt]);
        cmd.arg("--set").arg(format!(
            "extensions.fake.env.BP_FAKE_EXIT_MARKER={}",
            toml::Value::String(
                self.0
                    .path()
                    .join("extension-exited")
                    .to_str()
                    .unwrap()
                    .into()
            )
        ));
        let mut host = Proc::spawn(self.0.path(), "host", cmd);
        host.until("ready", || {
            host_json(data).is_some() && !self.steps(prompt).is_empty()
        })
        .await;
        host
    }
}

#[tokio::test]
async fn attach_enforces_private_endpoint_protocol_9_profiles_and_clean_exit() {
    let lab = Lab::new();
    let (data, a) = (lab.0.path().join("data"), lab.dir("a"));
    let mut cmd = lab.cmd(&data, &a, "fake/code-model", &["stdio"]);
    cmd.stdin(Stdio::piped());
    let mut host = Proc::spawn(lab.0.path(), "stdio-host", cmd);
    host.until("host.json", || host_json(&data).is_some()).await;

    let meta = host_json(&data).unwrap();
    let endpoint = meta["endpoint"].as_str().unwrap();
    assert!(
        meta.as_object().unwrap().len() == 3
            && meta["pid"].is_u64()
            && meta["protocol_version"] == 9
    );
    #[cfg(unix)]
    {
        let ep = Path::new(endpoint);
        let sock = std::fs::metadata(ep).unwrap();
        assert!(
            ep.file_name().unwrap() == "host.sock"
                && sock.file_type().is_socket()
                && proc_sockets::tcp_listeners(host.pid).is_empty()
                && (sock.permissions().mode() & 0o777) == 0o600
                && (std::fs::metadata(&data).unwrap().permissions().mode() & 0o777) == 0o700
        );
    }
    #[cfg(windows)]
    {
        assert!(
            endpoint.starts_with(r"\\.\pipe\bubblepaw-host-")
                && endpoint
                    .strip_prefix(r"\\.\pipe\bubblepaw-host-")
                    .unwrap()
                    .len()
                    == 32
                && !data.join("host.sock").exists()
        );
    }

    let raw = |profile: &'static str| {
        let data = &data;
        async move {
            let (r, mut w) = tokio::io::split(connect(data, WAIT).await.unwrap());
            let mut lines = tokio::io::BufReader::new(r);
            let msg = json!({"jsonrpc":"2.0","id":0,"method":"attach.session","params":{"profile":profile}});
            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
            let reply: Value =
                serde_json::from_slice(&read_record_async(&mut lines).await.unwrap().unwrap())
                    .unwrap();
            (reply, lines, w)
        }
    };
    assert_eq!(raw("owner").await.0["error"]["code"], -32602);
    let (reply, mut lines, mut w) = raw("read").await;
    assert_eq!(reply["result"]["protocol_version"], 9);
    w.write_all(format!("{}\n", json!({"jsonrpc":"2.0","id":1,"method":"config.set","params":{"key":"agents.wake_debounce_ms","value":77}})).as_bytes()).await.unwrap();
    let refused = loop {
        let rec: Value =
            serde_json::from_slice(&read_record_async(&mut lines).await.unwrap().unwrap()).unwrap();
        if rec["id"] == 1 {
            break rec;
        }
    };
    assert_eq!(refused["error"]["code"], -32003);
    drop((w, lines));

    host.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown\",\"params\":{}}\n")
        .await
        .unwrap();
    let out = host.out.clone();
    host.until("stdio shutdown response", || {
        std::fs::read_to_string(&out)
            .unwrap_or_default()
            .contains("\"stopped\":true")
    })
    .await;
    drop(host.child.stdin.take());
    assert!(host.finish().await.success());
    assert!(!data.join("host.json").exists());
    #[cfg(unix)]
    assert!(!data.join("host.sock").exists());
}

#[tokio::test]
async fn lock_owner_pid_error_and_forced_kill_interrupts_without_replay() {
    let lab = Lab::new();
    let (data, a) = (lab.0.path().join("data"), lab.dir("a"));
    let mut host = lab.start_host(&data, &a, "hang").await;

    let mut sessions = lab.spawn(&data, &a, "sessions", "fake/code-model", &["sessions"]);
    assert!(
        !sessions.finish().await.success()
            && sessions
                .stderr()
                .contains(&format!("owned by host pid {}", host.pid))
    );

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
    host.kill();
    host.finish().await;
    wait_until(WAIT, || lab.0.path().join("extension-exited").exists()).await;
    assert!(
        !victim.finish().await.success()
            && result_record(&victim.stdout())["run"]["status"] == "interrupted"
            && lab.steps("hang victim").len() == 1
    );
}
