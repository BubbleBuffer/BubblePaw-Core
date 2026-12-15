//! Workspace trust through the host API.
use crate::common::{live_stack, write_file};
use bubblepaw_core::{Store, ToolRegistry};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions},
    host_api::{HostCtx, Profile, dispatch},
};
use serde_json::json;
use std::time::Duration;

const USER: &str = "[model]\nmain='demo/first'\n[approvals]\nconfirm='allow'\n[roles]\nsummary='main'\napprover='main'\n";

#[tokio::test]
async fn untrusted_workspace_emits_the_event_and_a_grant_applies_the_config_to_the_next_session() {
    let root = tempfile::tempdir().unwrap();
    let (workspace, home) = (root.path().join("workspace"), root.path().join("home"));
    write_file(home.join(".bubblepaw/config.toml"), USER);
    write_file(
        workspace.join(".bubblepaw/config.toml"),
        "[agents]\nwake_debounce_ms=77\n",
    );

    let effective = EffectiveConfig::load(LoadOptions {
        workspace: workspace.clone(),
        home: Some(home),
        custom_file: None,
        env: vec![],
        cli: vec![],
    })
    .unwrap();
    let store = Store::open(root.path().join("archive.db")).unwrap();
    let mut tools = ToolRegistry::new();
    let (processes, mcp, providers, live) =
        live_stack(effective, root.path(), &store, &mut tools).await;
    let mut ctx = HostCtx::for_store(store.clone(), workspace.clone());
    (ctx.live_config, ctx.provider_config) = (Some(live), Some(providers.clone()));
    let call = |m: &'static str, p| dispatch(&ctx, Profile::Full, m, p);

    let first = call("session.open", json!({})).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = call("events.after", json!({"session_id": first}))
        .await
        .unwrap();
    let notices: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "host_state_changed" && e["key"] == "workspace_trust")
        .collect();
    let v = &notices[0]["value"];
    assert!(
        notices.len() == 1
            && v["status"] == "untrusted"
            && v["sections"] == json!(["agents"])
            && v["config_file"].as_str().unwrap().ends_with("config.toml")
            && v["workspace"].as_str().unwrap().ends_with("workspace")
            && providers.snapshot().settings.agents.wake_debounce_ms != 77
    );

    assert_eq!(
        call("workspace_trust.trust", json!({"path": workspace}))
            .await
            .unwrap()["reload"]["applied"],
        true
    );
    let second = call("session.open", json!({})).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        providers.snapshot().settings.agents.wake_debounce_ms == 77
            && store
                .host_state(&second, "workspace_trust")
                .unwrap()
                .is_none()
    );
    let listed = call("workspace_trust.list", json!({})).await.unwrap();
    assert!(
        listed["workspaces"].as_array().unwrap().len() == 1
            && listed["workspace"]["status"] == "trusted"
    );

    processes.shutdown().await;
    mcp.shutdown(Duration::from_secs(2)).await;
}
