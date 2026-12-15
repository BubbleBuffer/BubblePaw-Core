use anyhow::Result;
use bubblepaw_core::{CancellationToken, Harness, HarnessConfig, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::{
    config::ExecConfig, register_native_tools_with_exec, tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};

fn plain(p: &Path) -> String {
    p.to_string_lossy().trim_start_matches(r"\\?\").to_owned()
}

#[tokio::test]
async fn scratch_scripts_execute_and_refuse_traversal_conflicts_and_links() -> Result<()> {
    let (_data, root, store) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        Store::in_memory()?,
    );
    let session = store.create_session("scratch exec")?.id;
    let mut tools = ToolRegistry::new();
    let procs = register_native_tools_with_exec(
        &mut tools,
        root.path(),
        false,
        ExecConfig::default(),
        _data.path(),
        &store,
    )?;
    let ws = WorkspaceTools::new(root.path())?;
    ws.prepare_scratchpads(_data.path())?;
    let paths = ws.scratchpads(&store, &session)?;
    let h = Harness::new(
        store,
        Arc::new(crate::test_support::NoProvider),
        tools,
        HarnessConfig::default(),
    );
    let call = |tool: &'static str, input: Value| {
        h.call_tool(
            &session,
            tool,
            input,
            RunOptions::default(),
            CancellationToken::new(),
        )
    };

    let (sname, sbody) = if cfg!(windows) {
        (
            "script.ps1",
            "param([string]$v)\r\n[IO.File]::WriteAllText((Join-Path (Get-Location) 'executed.txt'), $v)\r\n[Console]::Write($v)\r\n",
        )
    } else {
        (
            "script.sh",
            "printf '%s' \"$1\" > executed.txt\nprintf '%s' \"$1\"\n",
        )
    };
    let script = paths.chat.join(sname);
    assert!(
        !call("write", json!({"path":script,"content":sbody}))
            .await?
            .is_error
    );
    let prefix = if cfg!(windows) {
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "
    } else {
        "sh "
    };
    let arg = "literal & no-shell-effect";
    let cmd = json!({"parts":[prefix," ",""],"values":[plain(&script),arg]});
    let exec = call(
        "exec",
        json!({"command":cmd,"workdir":plain(&paths.chat),"timeoutMs":10_000}),
    )
    .await?;
    let val: Value = serde_json::from_str(&exec.body())?;
    assert!(val["status"] == "exited" && val["exitCode"] == 0 && val["stdout"] == arg);
    assert!(
        fs::read_to_string(paths.chat.join("executed.txt"))? == arg
            && !root.path().join("executed.txt").exists()
    );

    let trav = format!(
        "{}/../{}",
        paths.chat.display(),
        paths.chat.file_name().unwrap().to_string_lossy()
    );
    for bad in [
        json!({"command":"echo bad > e.txt","cwd":&trav,"timeoutMs":1000}),
        json!({"command":"echo bad > e.txt","workdir":trav,"timeoutMs":1000}),
        json!({"command":"echo refused","cwd":paths.chat,"workdir":paths.workspace}),
    ] {
        assert!(call("exec", bad).await?.is_error);
    }

    for pad in [&paths.chat, &paths.workspace] {
        let escape = pad.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path(), &escape)?;
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(plain(&escape))
                .arg(plain(root.path()))
                .output()?
                .status
                .success()
        );
        assert!(
            call(
                "exec",
                json!({"command":"echo bad > escaped.txt","workdir":escape,"timeoutMs":1000})
            )
            .await?
            .is_error
        );
        assert!(!root.path().join("escaped.txt").exists());
    }
    procs.shutdown().await;
    Ok(())
}
