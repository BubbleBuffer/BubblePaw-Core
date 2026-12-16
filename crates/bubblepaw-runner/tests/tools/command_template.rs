use bubblepaw_core::ToolRegistry;
use bubblepaw_runner::command_template::{CommandExecution, prepare};
use serde_json::json;

#[allow(unused_imports)]
use crate::fixture_binary;

#[test]
fn structure_rendering_and_unsupported_contexts() {
    let tpl = json!({"parts":["rg --glob "," -e ",""],"values":["*.rs","a'\"$()`\n雪"]});
    let p = prepare(&tpl).unwrap();
    assert_eq!(p.original, tpl);
    assert!(
        matches!(&p.execution, CommandExecution::NativeArgv { executable, args } if executable == "rg" && args == &["--glob", "*.rs", "-e", "a'\"$()`\n雪"])
    );
    assert!(
        p.metadata()["execution_mode"] == "native_argv" && !p.metadata().to_string().contains("雪")
    );
    #[cfg(windows)]
    assert!(
        p.rendered.contains("\"a'\\\"$()`\n雪\"")
            && !p.rendered.starts_with("& ")
            && bubblepaw_runner::command_template::shell_name() == "cmd.exe"
    );
    #[cfg(not(windows))]
    assert!(p.rendered.contains("'a'\"'\"'\"$()`\n雪'"));

    let raw = "first\nsecond\n\"already quoted\"; $literal `literal";
    assert!(
        matches!(prepare(&json!(raw)).unwrap().execution, CommandExecution::Shell { script } if script == raw)
    );

    for bad in [
        json!({"parts":["rg --glob=", ""],"values":["x"]}),
        json!({"parts":["rg '","'"],"values":["x"]}),
        json!({"parts":["", " arg"],"values":["rg"]}),
        json!({"parts":["rg "," | other"],"values":["x"]}),
        json!({"parts":["rg ",""],"values":[3]}),
        json!({"parts":["rg"],"values":[],"raw":true}),
    ] {
        assert!(prepare(&bad).is_err(), "{bad}");
    }
    #[cfg(windows)]
    for exe in ["echo", "script.cmd"] {
        assert!(prepare(&json!({"parts":[exe],"values":[]})).is_err());
    }
    assert!(prepare(&json!({"parts":["python -c ",""],"values":["print('ok')"]})).is_ok());
}

#[cfg(windows)]
#[tokio::test]
async fn native_name_lookup_does_not_fall_back_to_a_batch_script() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("only_batch.cmd"),
        "@echo started > escaped.txt\r\n",
    )
    .unwrap();
    let store = bubblepaw_core::Store::in_memory().unwrap();
    let mut reg = ToolRegistry::new();
    let procs = crate::checkpoint_write::native_pack(&mut reg, dir.path(), false, &store).unwrap();
    let cmd = json!({"command":{"parts":["./only_batch ",""],"values":["v"]}});
    let err = reg
        .get("exec")
        .unwrap()
        .invoke(crate::test_support::ctx("owner"), cmd)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("native executable") && !dir.path().join("escaped.txt").exists()
    );
    procs.shutdown().await;
}

#[tokio::test]
async fn native_arguments_roundtrip_and_invalid_template_has_no_effect() {
    let dir = tempfile::tempdir().unwrap();
    let name = if cfg!(windows) {
        "argv_probe.exe"
    } else {
        "argv_probe"
    };
    let bin = fixture_binary::resolve(
        env!("CARGO_BIN_EXE_bubblepaw-argv-probe"),
        "bubblepaw-argv-probe",
    );
    std::fs::copy(bin, dir.path().join(name)).unwrap();
    let store = bubblepaw_core::Store::in_memory().unwrap();
    let mut reg = ToolRegistry::new();
    let procs = crate::checkpoint_write::native_pack(&mut reg, dir.path(), false, &store).unwrap();
    let vals = vec![
        "space value",
        "O'Brien",
        "$(effect)",
        "",
        "line\nnext",
        "雪🐾",
        "; echo effect > escaped.txt",
    ];
    let mut parts = vec![format!("./{name} ")];
    parts.extend((1..vals.len()).map(|_| " ".to_owned()));
    parts.push(String::new());
    let started = crate::test_support::invoke_json(
        &reg,
        "owner",
        "exec",
        json!({"command":{"parts":parts,"values":vals},"yieldMs":0}),
    )
    .await;
    let done = crate::test_support::invoke_json(
        &reg,
        "owner",
        "wait",
        json!({"handle":started["handle"],"timeoutMs":5000}),
    )
    .await;
    assert!(done["status"] == "exited" && done["exitCode"] == 0);
    let polled = crate::test_support::invoke_json(
        &reg,
        "owner",
        "poll",
        json!({"handle":started["handle"]}),
    )
    .await;
    assert!(polled["stdout"] == format!("{vals:?}\n") && !dir.path().join("escaped.txt").exists());
    let invalid =
        json!({"command":{"parts":["echo started > escaped.txt; rg --glob=", ""],"values":["x"]}});
    assert!(
        reg.get("exec")
            .unwrap()
            .invoke(crate::test_support::ctx("owner"), invalid)
            .await
            .is_err()
    );
    assert!(!dir.path().join("escaped.txt").exists());
    let sid = store.create_session("hardline").unwrap().id;
    let allow = bubblepaw_core::HarnessConfig {
        approval: bubblepaw_core::ApprovalPolicy {
            confirm: bubblepaw_core::ApprovalMode::Allow,
            ..Default::default()
        },
        ..Default::default()
    };
    for command in [
        json!({"parts": ["rm -rf ", ""], "values": ["/"]}),
        json!({"parts": ["git reset --hard"], "values": []}),
    ] {
        let res = crate::test_support::dispatch_one(
            &store,
            reg.clone(),
            &sid,
            "exec",
            json!({"command": command}),
            allow.clone(),
        )
        .await
        .unwrap();
        assert!(
            res.is_error && res.text_has("Blocked by hardline rule"),
            "{command}"
        );
    }
    procs.shutdown().await;
}
