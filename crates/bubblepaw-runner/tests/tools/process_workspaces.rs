//! Workspace views retain one host-wide process registry and lifetime.
use anyhow::Result;
use bubblepaw_core::ToolRegistry;
use bubblepaw_runner::{
    config::ExecConfig,
    tools::{ProcessTools, WorkspaceTools},
    wake::WakeCoordinator,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const SLEEP: &str = if cfg!(windows) {
    "ping -n 31 127.0.0.1 >nul"
} else {
    "sleep 30"
};
const WRITE: &str = if cfg!(windows) {
    "<nul set /p=child workspace>view.txt& cmd /c exit 0"
} else {
    "printf 'child workspace' > view.txt"
};

fn registry(processes: &Arc<ProcessTools>) -> Result<ToolRegistry> {
    let mut tools = ToolRegistry::new();
    processes.register_without_store(&mut tools)?;
    processes.register_wait(&mut tools)?;
    Ok(tools)
}
async fn call(tools: &ToolRegistry, owner: &str, command: &str, background: bool) -> Result<Value> {
    let r = tools
        .get("exec")
        .unwrap()
        .invoke(
            crate::test_support::ctx(owner),
            json!({"command":command,"background":background}),
        )
        .await?;
    assert!(!r.is_error, "{}", r.body());
    Ok(serde_json::from_str(&r.body())?)
}

#[tokio::test]
async fn views_share_caps_visibility_wake_and_scoped_shutdown() -> Result<()> {
    let (root_ws, child_ws, data) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let root = Arc::new(ProcessTools::with_config(
        WorkspaceTools::new(root_ws.path())?,
        ExecConfig::default(),
        data.path(),
    )?);
    let view = Arc::new(root.for_workspace(WorkspaceTools::new(child_ws.path())?));
    let (rt, ct) = (registry(&root)?, registry(&view)?);
    let wake = Arc::new(WakeCoordinator::new(false, Duration::ZERO));
    root.set_wake(wake.clone());
    assert!(Arc::ptr_eq(&view.wake_coordinator(), &wake));
    root.apply_config(ExecConfig {
        max_jobs: Some(1),
        ..Default::default()
    });
    call(&rt, "parent", SLEEP, true).await?;
    assert!(
        call(&ct, "child", WRITE, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("max_jobs limit")
            && !child_ws.path().join("view.txt").exists()
    );
    root.cancel_owner("parent").await;
    assert_eq!(call(&ct, "child", WRITE, false).await?["exitCode"], 0);
    assert!(
        std::fs::read_to_string(child_ws.path().join("view.txt"))? == "child workspace"
            && !root_ws.path().join("view.txt").exists()
    );
    assert_eq!(root.jobs("child")?["jobs"].as_array().unwrap().len(), 1);
    root.shutdown().await;

    let (r2_ws, c2_ws) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let r2 = Arc::new(ProcessTools::new(WorkspaceTools::new(r2_ws.path())?));
    let v2 = Arc::new(r2.for_workspace(WorkspaceTools::new(c2_ws.path())?));
    let (rt2, ct2) = (registry(&r2)?, registry(&v2)?);
    call(&rt2, "parent", SLEEP, true).await?;
    call(&ct2, "child", SLEEP, true).await?;
    v2.shutdown().await;
    drop((ct2, v2));
    assert!(
        r2.jobs("parent")?["jobs"][0]["status"] == "running"
            && r2.jobs("child")?["jobs"][0]["status"] == "running"
    );
    r2.cancel_owner("child").await;
    assert!(
        r2.jobs("child")?["jobs"].as_array().unwrap().is_empty()
            && r2.jobs("parent")?["jobs"][0]["status"] == "running"
    );
    r2.shutdown().await;
    assert!(r2.jobs("parent")?["jobs"].as_array().unwrap().is_empty());
    Ok(())
}
