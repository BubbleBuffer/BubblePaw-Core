//! Windows exec under Git for Windows' bash (docs/exec.md).
use super::*;
use bubblepaw_core::{HarnessConfig, Store};

#[tokio::test]
async fn forced_bash_runs_bash_and_refuses_hardline() {
    if bubblepaw_runner::exec_shell::resolve("bash").is_err() {
        return;
    }
    let f = Fixture::new(ExecConfig {
        shell: "bash".into(),
        ..ExecConfig::default()
    });
    let piped = f
        .exec("owner", json!({"command":"set -e; printf x | tail -c 1"}))
        .await;
    assert!(piped["exitCode"] == 0 && piped["stdout"] == "x");
    assert_eq!(
        f.exec("owner", json!({"command":r#"printf '%s' "x\"y" 'a\b' *"#}))
            .await["stdout"],
        r#"x"ya\b*"#
    );
    let moved = f
        .exec("owner", json!({"command":"mkdir sub && cd sub && pwd -W"}))
        .await;
    assert!(
        moved["stdout"].as_str().unwrap().contains("sub")
            && moved["note"]
                .as_str()
                .unwrap_or_default()
                .contains("Working directory reset")
    );

    let victim = f._ws.path().canonicalize().unwrap();
    let plain = victim
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let msys = format!("/{}{}", plain[..1].to_lowercase(), &plain[2..]);
    let store = Store::in_memory().unwrap();
    store.bind_workspace(victim.as_path()).unwrap();
    let session = store.create_session("hardline").unwrap().id;
    // The MSYS spelling, quoted drive-letter spelling, and PowerShell Remove-Item.
    for command in [
        format!("rm -rf '{msys}'"),
        format!("rm -rf \"{plain}\""),
        "powershell -Command \"Remove-Item -Recurse -Force .\"".into(),
    ] {
        let mut tools = ToolRegistry::new();
        f.processes.register_without_store(&mut tools).unwrap();
        let res = crate::test_support::dispatch_one(
            &store,
            tools,
            &session,
            "exec",
            json!({ "command": command }),
            HarnessConfig::default(),
        )
        .await
        .unwrap();
        assert!(
            res.is_error && res.text_has("hardline") && victim.exists(),
            "{command}"
        );
    }
    f.processes.shutdown().await;
}
