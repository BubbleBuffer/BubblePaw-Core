use super::*;

#[tokio::test]
async fn job_caps_spool_bounds_and_live_reload() {
    let capped = Fixture::new(ExecConfig {
        max_jobs_per_session: Some(1),
        max_jobs: Some(2),
        ..ExecConfig::default()
    });
    let alice = capped
        .exec("alice", json!({"command":SLEEP,"background":true}))
        .await;
    assert!(
        capped
            .err("alice", "exec", json!({"command":ECHO,"background":true}))
            .await
            .contains("max_jobs_per_session")
    );
    capped
        .exec("bob", json!({"command":SLEEP,"background":true}))
        .await;
    assert!(
        capped
            .err("carol", "exec", json!({"command":ECHO,"background":true}))
            .await
            .contains("max_jobs limit")
    );
    capped
        .call("alice", "cancel", json!({"handle":alice["handle"]}))
        .await;
    assert_eq!(
        capped.exec("alice", json!({"command":ECHO})).await["status"],
        "exited"
    );
    capped.processes.shutdown().await;

    let f = Fixture::new(ExecConfig {
        max_output_bytes: 12_345,
        ..ExecConfig::default()
    });
    #[cfg(windows)]
    let chatty = windows_command::powershell_file(
        f._ws.path(),
        "chatty.ps1",
        "[Console]::Out.Write(('a' * 90000)); [Console]::Error.Write(('b' * 90000))",
    );
    #[cfg(not(windows))]
    let chatty =
        r"head -c 90000 /dev/zero | tr '\000' a; head -c 90000 /dev/zero | tr '\000' b >&2";
    let res = f
        .exec("owner", json!({"command":chatty,"background":true}))
        .await;
    let h = res["handle"].as_str().unwrap();
    assert_eq!(f.wait("owner", h, 60000).await["status"], "exited");
    assert_eq!(spool_size(&f.data.path().join("jobs")), 12_345);
    let poll = f
        .call(
            "owner",
            "poll",
            json!({"handle":h,"cursor":{"stdout":0,"stderr":0}}),
        )
        .await;
    assert!(
        poll["stdout"].as_str().unwrap().contains("omitted bytes")
            && spool_size(&f.data.path().join("jobs")) == 0
    );

    f.processes.apply_config(ExecConfig {
        max_output_bytes: 20,
        ..ExecConfig::default()
    });
    assert_eq!(
        f.exec("owner", json!({"command":ECHO})).await["status"],
        "exited"
    );
    f.processes.shutdown().await;

    std::fs::create_dir_all(f.data.path().join("jobs/stale")).unwrap();
    std::fs::write(f.data.path().join("jobs/stale/old.out"), "stale").unwrap();
    ProcessTools::with_config(
        WorkspaceTools::new(f._ws.path()).unwrap(),
        ExecConfig::default(),
        f.data.path(),
    )
    .unwrap()
    .shutdown()
    .await;
    assert_eq!(spool_size(&f.data.path().join("jobs")), 0);
}
