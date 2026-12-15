use super::*;

#[tokio::test]
async fn cmd_shell_syntax_exit_codes_and_cwd_reset_notes() {
    let f = Fixture::new(ExecConfig::default());
    let start = std::fs::canonicalize(f._ws.path()).unwrap();
    std::fs::create_dir(f._ws.path().join("sub")).unwrap();
    let comspec = std::env::var("ComSpec").unwrap();

    let ps_fail = f
        .exec("owner", json!({"command":"Write-Output bp-default-shell"}))
        .await;
    assert!(ps_fail["exitCode"] != 0 && ps_fail["stdout"] == "" && ps_fail.get("note").is_none());

    let joined = f
        .exec(
            "owner",
            json!({"command":r#"cd sub && echo "a && b" && echo %ComSpec%"#}),
        )
        .await;
    assert_eq!(
        joined["stdout"].as_str().unwrap().replace("\r\n", "\n"),
        format!("\"a && b\" \n{comspec}\n")
    );
    assert_eq!(joined["note"], cwd_reset_note(&start));

    let elsewhere = tempfile::tempdir().unwrap();
    let cmd = format!(
        "cd /d \"{}\" && <nul set /p=now& <nul set /p=err>&2& cmd /c exit 3",
        elsewhere.path().display()
    );
    let started = f
        .exec("owner", json!({"command":cmd,"background":true}))
        .await;
    let waited = f
        .wait("owner", started["handle"].as_str().unwrap(), 60_000)
        .await;
    assert!(waited["exitCode"] == 3 && waited["note"] == cwd_reset_note(&start));
    f.processes.shutdown().await;
}
