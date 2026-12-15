use super::*;

#[tokio::test]
async fn isolated_children_share_exec_admission_and_background_job_lifetime() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    initialize(&repo)?;
    let host = Host::start(
        dir.path(),
        &repo,
        "[agents]\nauto_wake=false\n[exec]\nsync_timeout_secs=0\nmax_jobs=1\n",
    )
    .await?;
    let owner = host.store.create_session("parent")?.id;
    let marker = "cwd-a.txt";
    let probe_body = format!(
        "{OUTCOME} const refusal=await outcome(()=>tools.exec({{command:{}}})); const foreign=await outcome(()=>tools.poll({{handle:handle}})); return {{refusal,foreign}};",
        json!(quick_command())
    );
    let a = host.spawn(&owner, &format!(
        "const job=await tools.exec({{command:{long}}}); const probeCode='const handle='+JSON.stringify(job.handle)+';'+{probe}; const spawned=await tools.agent({{task:JSON.stringify({{code:probeCode}}),profile:'workspace',worktree:true}}); await wait({{handle:spawned.handle}}); const polled=await tools.poll({{handle:job.handle}}); const cancelled=await tools.cancel({{handle:job.handle}}); const admitted=await tools.exec({{command:{quick}}}); return {{status:job.status,handle:job.handle,polled:polled.status,cancelled:cancelled.status,admittedHandle:admitted.handle}};",
        long = json!(long_command(marker)), probe = json!(probe_body), quick = json!(quick_command())
    ))?;
    host.finish(&owner, &a).await?;
    let a_path = worktrees::get(&host.store, &a)?.unwrap().path;
    let b = host
        .store
        .list_sessions()?
        .into_iter()
        .find(|s| s.parent_session_id.as_deref() == Some(a.as_str()))
        .unwrap()
        .id;
    assert_eq!(
        worktrees::get(&host.store, &b)?.unwrap().parent_workspace,
        a_path
    );
    let started = host.result(&a)?;
    assert!(started["status"] == "backgrounded" && started["cancelled"] == "cancelled");
    assert!(
        matches!(started["polled"].as_str(), Some("running" | "backgrounded"))
            && started["admittedHandle"].is_string()
    );
    let written = a_path.join(marker);
    eventually(&format!("{} to be written", written.display()), || {
        written.exists()
    })
    .await;
    assert!(!repo.join(marker).exists());
    let probe = host.result(&b)?;
    assert!(probe["refusal"]["ok"] == false && probe["foreign"]["ok"] == false);
    assert!(
        probe["refusal"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("max_jobs"))
            && probe["foreign"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("another conversation"))
    );
    host.stop().await
}
