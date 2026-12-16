use anyhow::Result;
use bubblepaw_core::{
    CancellationToken, ContextStrategy, ExecutionMode, Harness, HarnessConfig, RunOptions, Store,
    ToolRegistry,
};
use bubblepaw_runner::{
    config::ExecConfig,
    execution_mode::configure_prompts,
    plain_path::plain_path,
    register_native_tools_with_exec,
    root_prompt::{configure_scratchpads, root_system_prompt},
    scratchpads::ScratchpadStore,
    tools::WorkspaceTools,
};
use serde_json::{Value, json};
use std::{fs, sync::Arc};

#[test]
fn scratchpad_lifecycle_grants_and_prompts() -> Result<()> {
    let (data, ws, other) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let store = Store::open_data_dir(data.path())?;
    let root = store.create_session("root")?;
    let child =
        store.create_session_with_parent("child", ContextStrategy::default(), Some(&root.id))?;
    let grand = store.create_session_with_parent(
        "grandchild",
        ContextStrategy::default(),
        Some(&child.id),
    )?;
    let svc = ScratchpadStore::new(data.path())?;
    let roots = svc.for_session(&store, &root.id, ws.path())?;
    let nested = svc.for_session(&store, &grand.id, ws.path())?;
    assert_eq!(
        (&roots.chat, &roots.workspace),
        (&nested.chat, &nested.workspace)
    );
    fs::write(roots.chat.join("script.txt"), "shared")?;
    store.delete_session_preserving_effects(&child.id)?;
    assert_eq!(fs::read_to_string(roots.chat.join("script.txt"))?, "shared");
    store.delete_session(&root.id)?;
    assert!(!roots.chat.exists() && roots.workspace.exists());

    let (one, two) = (store.create_session("one")?, store.create_session("two")?);
    let first = svc.for_session(&store, &one.id, ws.path())?;
    let second = svc.for_session(&store, &two.id, ws.path().join("."))?;
    assert!(first.workspace == second.workspace && first.chat != second.chat);
    assert!(first.resolve(&second.chat.join("p.txt"), true).is_err());
    assert!(first.resolve(&first.chat.join("../file"), true).is_err());
    assert_eq!(first.resolve(&ws.path().join("ordinary"), true)?, None);

    #[cfg(windows)]
    {
        let target = first.chat.join("win.txt");
        fs::write(&target, "windows")?;
        let ord = plain_path(&target);
        assert_eq!(
            first.resolve_from(ws.path(), &ord, false)?,
            Some(target.clone())
        );
        assert_eq!(
            first.resolve_from(ws.path(), &ord.to_ascii_uppercase(), false)?,
            Some(target)
        );
        let trav = format!(
            r"{}\..\{}\win.txt",
            first.chat.display(),
            first.chat.file_name().unwrap().to_string_lossy()
        );
        assert!(first.resolve_from(ws.path(), &trav, false).is_err());
    }

    let (rid, rpath) = {
        let s = store.create_session("reopen")?;
        let p = svc.for_session(&store, &s.id, ws.path())?;
        fs::write(p.chat.join("file"), "survives")?;
        (s.id, p.chat)
    };
    drop(store);
    let svc2 = ScratchpadStore::new(data.path())?;
    let st2 = Store::open_data_dir(data.path())?;
    svc2.register_cleanup(&st2);
    st2.delete_session(&rid)?;
    assert!(!rpath.exists());

    let wt = WorkspaceTools::new(ws.path())?;
    wt.prepare_scratchpads(data.path())?;
    assert!(
        wt.scratchpads(&st2, &one.id)?
            .chat
            .starts_with(data.path().canonicalize()?)
    );
    let canonical = fs::canonicalize(ws.path())?;
    let sub = st2.create_session_with_parent("sub", ContextStrategy::default(), Some(&one.id))?;
    let ppaths = wt.scratchpads(&st2, &one.id)?;
    for mode in [ExecutionMode::Native, ExecutionMode::Js] {
        let mut cfg = HarnessConfig {
            execution_mode: mode,
            ..Default::default()
        };
        configure_prompts(
            &mut cfg,
            st2.clone(),
            root_system_prompt(&canonical, None, ExecutionMode::Native),
            root_system_prompt(&canonical, None, ExecutionMode::Js),
        );
        configure_scratchpads(&mut cfg, st2.clone(), wt.clone());
        let p = cfg.system_prompt_resolver.as_ref().unwrap()(&one.id, &cfg.system_prompt)?;
        assert!(
            p.contains(&plain_path(&ppaths.chat))
                && p.contains(&plain_path(&ppaths.workspace))
                && !p.contains(r"\\?\")
        );
        assert!(p.contains("file tool paths are relative to it") && !p.contains("python -c"));
        if mode == ExecutionMode::Native {
            assert!(p.contains("exec({command:\"python script.py\"})"));
        }
        let cp = cfg.system_prompt_resolver.as_ref().unwrap()(&sub.id, "Custom child.")?;
        assert!(
            cp.contains("Custom child.") && cp.contains(&plain_path(&ppaths.chat.join(&sub.id)))
        );
        let cws = WorkspaceTools::new(other.path())?;
        cws.prepare_scratchpads(data.path())?;
        let cpaths = cws.scratchpads(&st2, &sub.id)?;
        configure_scratchpads(&mut cfg, st2.clone(), cws);
        let cwp = cfg.system_prompt_resolver.as_ref().unwrap()(&sub.id, "Child.")?;
        assert!(
            cwp.matches("<scratchpads>").count() == 1
                && cwp.contains(&plain_path(&cpaths.workspace))
                && !cwp.contains(&plain_path(&ppaths.workspace))
        );
    }
    Ok(())
}

#[tokio::test]
async fn scratchpad_file_tools_and_exec_enforce_isolation_and_links() -> Result<()> {
    let (data, root, outside) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let store = Store::in_memory()?;
    let session = store.create_session("scratch tools")?.id;
    let mut tools = ToolRegistry::new();
    let procs = register_native_tools_with_exec(
        &mut tools,
        root.path(),
        false,
        ExecConfig::default(),
        data.path(),
        &store,
    )?;
    let ws = WorkspaceTools::new(root.path())?;
    ws.prepare_scratchpads(data.path())?;
    let paths = ws.scratchpads(&store, &session)?;
    let h = Harness::new(
        store.clone(),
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

    for pad in [&paths.chat, &paths.workspace] {
        let p = pad.join("nested/script.txt");
        let w: Value = serde_json::from_str(
            &call("write", json!({"path":p,"content":"old\r\n"}))
                .await?
                .body(),
        )?;
        assert_eq!(w, json!({"path":p,"bytes":5,"created":true}));
        assert!(
            !call(
                "edit",
                json!({"path":p,"old_string":"old","new_string":"new"})
            )
            .await?
            .is_error
        );
        assert_eq!(call("read", json!({"path":p})).await?.body(), "new\r\n");
    }
    assert!(
        store
            .checkpoint_records_page(&session, None, 100)?
            .is_empty()
    );
    assert!(
        !call("write", json!({"path":"workspace.txt","content":"ws"}))
            .await?
            .is_error
    );
    assert_eq!(store.checkpoint_records_page(&session, None, 100)?.len(), 1);

    let other = store.create_session("another")?;
    let other_p = ws.scratchpads(&store, &other.id)?;
    fs::write(other_p.chat.join("private.txt"), "private")?;
    let out_f = outside.path().join("outside.txt");
    for (tool, args) in [
        ("read", json!({"path":other_p.chat.join("private.txt")})),
        ("read", json!({"path":paths.chat.join("../outside.txt")})),
        ("write", json!({"path":&out_f,"content":"x"})),
    ] {
        assert!(call(tool, args).await?.is_error, "{tool}");
    }
    assert!(!out_f.exists());

    let (sname, sbody, prefix) = if cfg!(windows) {
        (
            "script.ps1",
            "param([string]$v)\r\n[IO.File]::WriteAllText((Join-Path (Get-Location) 'executed.txt'), $v)\r\n[Console]::Write($v)\r\n",
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ",
        )
    } else {
        (
            "script.sh",
            "printf '%s' \"$1\" > executed.txt\nprintf '%s' \"$1\"\n",
            "sh ",
        )
    };
    let script = paths.chat.join(sname);
    assert!(
        !call("write", json!({"path":script,"content":sbody}))
            .await?
            .is_error
    );
    let arg = "literal & no-shell-effect";
    let exec = call(
        "exec",
        json!({
            "command": {"parts":[prefix," ",""],"values":[plain_path(&script),arg]},
            "workdir": plain_path(&paths.chat),
            "timeoutMs": 10_000
        }),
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

    fs::write(root.path().join("target.txt"), "original")?;
    for pad in [&paths.chat, &paths.workspace] {
        let escape = pad.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path(), &escape)?;
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(plain_path(&escape))
                .arg(plain_path(root.path()))
                .output()?
                .status
                .success()
        );
        let esc_f = escape.join("target.txt");
        for (tool, args) in [
            ("read", json!({"path":&esc_f})),
            ("write", json!({"path":&esc_f,"content":"x"})),
            (
                "edit",
                json!({"path":&esc_f,"old_string":"original","new_string":"x"}),
            ),
            (
                "exec",
                json!({"command":"echo bad > escaped.txt","workdir":escape,"timeoutMs":1000}),
            ),
        ] {
            assert!(call(tool, args).await?.is_error, "{tool}");
        }
    }
    assert!(
        fs::read_to_string(root.path().join("target.txt"))? == "original"
            && !root.path().join("escaped.txt").exists()
    );
    procs.shutdown().await;
    Ok(())
}
