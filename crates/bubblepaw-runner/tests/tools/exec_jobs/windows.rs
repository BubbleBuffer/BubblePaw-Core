use super::*;
use crate::test_support::wait_until;
use std::path::PathBuf;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    },
};

#[path = "windows_bash.rs"]
mod bash;
#[path = "windows_cmd.rs"]
mod cmd_tests;

fn plit(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "''"))
}

struct OwnedProcess(HANDLE);
impl OwnedProcess {
    fn open(pid: u32) -> Self {
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        assert!(!h.is_null(), "open pid {pid}");
        Self(h)
    }
    async fn assert_stopped(&self) {
        wait_until(|| unsafe { WaitForSingleObject(self.0, 0) } != WAIT_TIMEOUT).await;
    }
}
impl Drop for OwnedProcess {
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

async fn start_tree(f: &Fixture, timeout_ms: Option<u64>) -> (String, [OwnedProcess; 3]) {
    let root = f._ws.path();
    let pids: [PathBuf; 3] = [
        root.join("root.pid"),
        root.join("child.pid"),
        root.join("grandchild.pid"),
    ];
    let ready = root.join("grandchild.ready");
    let (gc_ps1, ch_ps1) = (root.join("grandchild.ps1"), root.join("child.ps1"));
    std::fs::write(
        &gc_ps1,
        format!(
            "[IO.File]::WriteAllText({}, 'ready'); Start-Sleep -Seconds 60",
            plit(&ready)
        ),
    )
    .unwrap();
    let gc_args = format!(
        "'-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"'",
        gc_ps1.display().to_string().replace('\'', "''")
    );
    let ch_body = format!(
        "[IO.File]::WriteAllText({}, [string]$PID); $s=New-Object System.Diagnostics.ProcessStartInfo; $s.FileName=Join-Path $PSHOME 'powershell.exe'; $s.Arguments={gc_args}; $s.UseShellExecute=$false; $s.CreateNoWindow=$true; $g=[Diagnostics.Process]::Start($s); [IO.File]::WriteAllText({}, [string]$g.Id); Start-Sleep -Seconds 60",
        plit(&pids[1]),
        plit(&pids[2])
    );
    std::fs::write(&ch_ps1, ch_body).unwrap();
    let body = format!(
        "[IO.File]::WriteAllText({}, [string]$PID); & (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {}; exit $LASTEXITCODE",
        plit(&pids[0]),
        plit(&ch_ps1)
    );
    let mut input = json!({"command": windows_command::powershell_file(root, "root.ps1", &body), "background": true});
    if let Some(ms) = timeout_ms {
        input["timeoutMs"] = json!(ms);
    }
    let started = f.exec("owner", input).await;
    assert_eq!(started["status"], "running");
    let mut owned = Vec::with_capacity(3);
    for p in &pids {
        wait_until(|| {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok())
                .is_some()
        })
        .await;
        owned.push(OwnedProcess::open(
            std::fs::read_to_string(p).unwrap().trim().parse().unwrap(),
        ));
    }
    let owned: [OwnedProcess; 3] = owned.try_into().unwrap_or_else(|_| unreachable!());
    wait_until(|| ready.exists()).await;
    assert!(
        owned
            .iter()
            .all(|p| (unsafe { WaitForSingleObject(p.0, 0) }) == WAIT_TIMEOUT)
    );
    (started["handle"].as_str().unwrap().to_owned(), owned)
}

#[tokio::test]
async fn tree_cancel_shutdown_and_deadline_stop_descendants() {
    for mode in ["cancel", "shutdown", "deadline"] {
        let f = Fixture::new(ExecConfig::default());
        let (h, owned) = start_tree(&f, (mode == "deadline").then_some(45_000)).await;
        match mode {
            "cancel" => {
                f.call("owner", "cancel", json!({"handle":h})).await;
                assert_eq!(f.wait("owner", &h, 60_000).await["status"], "cancelled");
            }
            "shutdown" => {
                f.processes.shutdown().await;
                assert!(
                    f.processes.jobs("owner").unwrap()["jobs"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
            }
            _ => assert_eq!(f.wait("owner", &h, 90_000).await["status"], "timed_out"),
        }
        for p in &owned {
            p.assert_stopped().await;
        }
        if mode != "shutdown" {
            f.processes.shutdown().await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_last_host_owner_terminates_the_tree_without_executor_progress() {
    let f = Fixture::new(ExecConfig::default());
    let (_, owned) = start_tree(&f, None).await;
    let Fixture {
        _ws: ws,
        data,
        processes,
        registry,
    } = f;
    drop(registry);
    assert_eq!(Arc::strong_count(&processes), 1);
    drop(processes);
    for p in &owned {
        assert_eq!(unsafe { WaitForSingleObject(p.0, 5000) }, WAIT_OBJECT_0);
    }
    drop((data, ws));
}
