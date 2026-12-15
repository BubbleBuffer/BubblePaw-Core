//! Scripted host-only coverage: real local commands, no model/provider calls.
use bubblepaw_core::ToolRegistry;
use bubblepaw_runner::{
    config::ExecConfig,
    tools::{ProcessTools, WorkspaceTools},
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

#[allow(unused_imports)]
use crate::notice_provider;
#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;
use notice_provider::{NoticeProvider, chat_measure};

struct Fixture {
    _ws: tempfile::TempDir,
    data: tempfile::TempDir,
    processes: Arc<ProcessTools>,
    registry: ToolRegistry,
}
impl Fixture {
    fn new(config: ExecConfig) -> Self {
        let (_ws, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let processes = Arc::new(
            ProcessTools::with_config(
                WorkspaceTools::new(_ws.path()).unwrap(),
                config,
                data.path(),
            )
            .unwrap(),
        );
        let mut registry = ToolRegistry::new();
        processes.register_without_store(&mut registry).unwrap();
        processes.register_wait(&mut registry).unwrap();
        Self {
            _ws,
            data,
            processes,
            registry,
        }
    }
    async fn call(&self, owner: &str, name: &str, input: Value) -> Value {
        crate::test_support::invoke_json(&self.registry, owner, name, input).await
    }
    async fn exec(&self, owner: &str, input: Value) -> Value {
        self.call(owner, "exec", input).await
    }
    async fn wait(&self, owner: &str, h: &str, ms: u64) -> Value {
        self.call(owner, "wait", json!({"handle":h,"timeoutMs":ms}))
            .await
    }
    async fn err(&self, owner: &str, name: &str, input: Value) -> String {
        self.registry
            .get(name)
            .unwrap()
            .invoke(crate::test_support::ctx(owner), input)
            .await
            .unwrap_err()
            .to_string()
    }
}

const ECHO: &str = if cfg!(windows) {
    "<nul set /p=hello& <nul set /p=problem>&2& cmd /c exit 0"
} else {
    "printf hello; printf problem >&2"
};
const DELAYED: &str = if cfg!(windows) {
    "<nul set /p=first& ping -n 3 127.0.0.1 >nul& <nul set /p=last& cmd /c exit 0"
} else {
    "printf first; sleep 1.8; printf last"
};
const SLEEP: &str = if cfg!(windows) {
    "ping -n 31 127.0.0.1 >nul"
} else {
    "sleep 30"
};

fn spool_size(root: &Path) -> u64 {
    std::fs::read_dir(root)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            if p.is_dir() {
                spool_size(&p)
            } else {
                std::fs::metadata(p).unwrap().len()
            }
        })
        .sum()
}

fn cwd_reset_note(start: &Path) -> String {
    let p = bubblepaw_runner::plain_path::plain_path(start);
    format!("Working directory reset to {p}; each exec starts there. Pass `cwd` to run elsewhere.")
}

#[tokio::test]
async fn sync_workdir_bare_handles_and_sync_timeout() {
    let f = Fixture::new(ExecConfig::default());
    let r = f.exec("owner", json!({"command":ECHO})).await;
    assert!(
        r["status"] == "exited"
            && r["exitCode"] == 0
            && r["stdout"] == "hello"
            && r["stderr"] == "problem"
    );

    let sub = f._ws.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("m.txt"), "from sub").unwrap();
    let cmd = if cfg!(windows) {
        "type m.txt"
    } else {
        "cat m.txt"
    };
    assert_eq!(
        f.exec("owner", json!({"command":cmd,"workdir":"sub"}))
            .await["stdout"],
        "from sub"
    );

    let bg = f
        .exec("owner", json!({"command":SLEEP,"background":true}))
        .await;
    let bare = bg["handle"]
        .as_str()
        .unwrap()
        .strip_prefix("process:")
        .unwrap();
    assert!(
        f.err("other", "poll", json!({"handle":bare}))
            .await
            .contains("another conversation")
    );
    assert_eq!(
        f.call("owner", "cancel", json!({"handle":bare})).await["status"],
        "cancelled"
    );
    f.processes.shutdown().await;

    let f2 = Fixture::new(ExecConfig {
        sync_timeout_secs: 1,
        ..ExecConfig::default()
    });
    let timed = f2.exec("owner", json!({"command":DELAYED})).await;
    assert!(timed["status"] == "backgrounded" && timed["reason"] == "sync_timeout");
    assert_eq!(
        f2.wait("owner", timed["handle"].as_str().unwrap(), 60000)
            .await["status"],
        "exited"
    );
    let notice = f2.registry.get("exec").unwrap().take_reminders("owner");
    assert!(notice.len() == 1 && notice[0].text.contains("stdout 9 bytes"));
    f2.processes.shutdown().await;
}

#[tokio::test]
async fn user_background_releases_only_owned_sync_wait() {
    let f = Fixture::new(ExecConfig::default());
    let tool = f.registry.get("exec").unwrap();
    let pending = tokio::spawn(async move {
        tool.invoke(crate::test_support::ctx("owner"), json!({"command":SLEEP}))
            .await
    });
    crate::test_support::wait_until(|| {
        f.processes.jobs("owner").unwrap()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["foreground"] == true)
    })
    .await;
    let jobs = f.processes.jobs("owner").unwrap();
    let handle = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["foreground"] == true)
        .unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(f.processes.background("other", &handle).is_err());
    assert_eq!(
        f.processes.background("owner", &handle).unwrap()["reason"],
        "user"
    );
    let body: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(30), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .body(),
    )
    .unwrap();
    assert!(
        body["status"] == "backgrounded" && body["reason"] == "user" && body["handle"] == handle
    );
    f.call("owner", "cancel", json!({"handle":handle})).await;
    f.processes.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_cwd_reset_note_and_missing_marker() {
    let f = Fixture::new(ExecConfig::default());
    let start = std::fs::canonicalize(f._ws.path()).unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let other = std::fs::canonicalize(other_dir.path()).unwrap();
    let q = |p: &Path| format!("'{}'", p.display());
    let moved = f
        .exec(
            "owner",
            json!({"command": format!("cd {} && printf out && exit 7", q(&other))}),
        )
        .await;
    assert!(moved["exitCode"] == 7 && moved["note"] == cwd_reset_note(&start));
    assert!(
        f.exec(
            "owner",
            json!({"command": format!("cd {} && exec sh -c 'printf r'", q(&other))})
        )
        .await
        .get("note")
        .is_none()
    );
    f.processes.shutdown().await;
}

#[path = "exec_jobs/idle_notice.rs"]
mod idle_notice;
#[path = "exec_jobs/spool_and_caps.rs"]
mod spool_and_caps;
#[cfg(windows)]
#[path = "exec_jobs/windows.rs"]
mod windows;
