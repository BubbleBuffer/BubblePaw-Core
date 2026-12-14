//! Exercise the actual JSON-RPC dispatcher with isolated, offline hosts.
use crate::common::StdioHost;
#[allow(unused_imports)]
use crate::fixture_binary;
use bubblepaw_core::{ContextStrategy, Store};
use bubblepaw_runner::{
    host_client::HostClient,
    host_config::{ConfigOptions, HostConfig, prepare_store},
    host_lifetime::HostLifetime,
    session_host::host_context::HostContext,
};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path, time::Duration};

const SECRET: &str = "synthetic-private-stdio-key";
const CONFIG: &str = "[model]\nprovider='demo'\nmain='demo/first'\n[providers.demo]\nkind='scripted'\nkey_env='BP_STDIO_TEST_API_KEY'\nmodels=[{id='first'},{id='second'}]\n[roles]\nsummary=['demo/second','main']\n[context]\nauto_summarize=false\n[agents]\nauto_wake=false\n";

fn start_host(root: &Path, extra: &[&str]) -> StdioHost {
    let bin = fixture_binary::resolve(env!("CARGO_BIN_EXE_bubblepaw"), "bubblepaw");
    let mut cmd = tokio::process::Command::new(bin);
    cmd.env_clear().env("BP_STDIO_TEST_API_KEY", SECRET);
    #[cfg(windows)]
    if let Some(sr) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", sr);
    }
    cmd.arg("--config")
        .arg(root.join("config.toml"))
        .arg("--workspace")
        .arg(root)
        .arg("--data-dir")
        .arg(root.join("data"))
        .args(extra)
        .arg("stdio");
    StdioHost::spawn(cmd)
}

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("config.toml"), CONFIG).unwrap();
    root
}

#[path = "stdio_host_parity/children.rs"]
mod children;
#[path = "stdio_host_parity/mcp.rs"]
mod mcp;

#[tokio::test]
async fn initialize_providers_and_sessions_parity_over_stdio() {
    let root = fixture();
    let root_path = root.path().canonicalize().unwrap();
    let file = root_path.join("config.toml");
    Store::open_data_dir(root_path.join("data"))
        .unwrap()
        .create_session_with_visibility("hidden", ContextStrategy::Lcm, None, true)
        .unwrap();
    let mut host = start_host(&root_path, &[]);
    let init = host.ok("initialize", json!({})).await;
    let features = init["features"].as_array().unwrap();
    assert!(
        init["protocol_version"] == "0.1"
            && [
                "providers.list",
                "roles.set_main",
                "session.list.pagination",
                "child.cancel"
            ]
            .iter()
            .all(|f| features.contains(&json!(f)))
    );

    let initial = host.ok("providers.list", json!({})).await;
    assert!(
        initial["main"] == "demo/first"
            && initial["active_main"] == "demo/first"
            && initial["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "demo" && p["key_present"] == true)
            && !initial.to_string().contains(SECRET)
    );
    assert!(
        host.call("roles.set_main", json!({"model": "missing/model"}))
            .await
            .get("error")
            .is_some()
            && std::fs::read_to_string(&file).unwrap() == CONFIG
    );
    let applied = host
        .ok("roles.set_main", json!({"model": "demo/second"}))
        .await;
    assert!(
        applied["main"] == "demo/second"
            && applied["active_main"] == "demo/second"
            && applied["reload_needed"] == false
            && !applied.to_string().contains(SECRET)
    );

    for i in 0..3 {
        host.open(json!({"title": format!("session {i}")})).await;
    }
    let legacy = host.ok("session.list", json!({})).await;
    let arr = legacy.as_array().unwrap();
    assert!(
        arr.len() == 3
            && arr
                .iter()
                .all(|s| s["usage"].is_object() && s["hidden"] == false)
    );

    let (mut cursor, mut ids) = (Value::Null, Vec::new());
    loop {
        let page = host
            .ok("session.list", json!({"limit": 2, "cursor": cursor}))
            .await;
        let sessions = page["sessions"].as_array().unwrap();
        assert!(sessions.len() <= 2);
        ids.extend(
            sessions
                .iter()
                .map(|s| s["id"].as_str().unwrap().to_owned()),
        );
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len());

    let deleted = ids[1].clone();
    assert_eq!(
        host.ok("session.delete", json!({"session_id": deleted}))
            .await,
        json!({"deleted": deleted, "worktrees": []})
    );
    assert_eq!(
        host.call("session.delete", json!({"session_id": "unknown"}))
            .await["error"]["code"],
        -32000
    );
    assert!(
        host.call("session.list", json!({"limit": 0}))
            .await
            .get("error")
            .is_some()
    );
    host.stop().await;

    let mut reopened = start_host(&root_path, &[]);
    let snap = (
        reopened.ok("providers.list", json!({})).await,
        reopened.ok("config.get", json!({})).await,
    );
    assert_eq!(snap.0["active_main"], "demo/second");
    reopened.stop().await;

    let mut overridden = start_host(&root_path, &["--model", "demo/first"]);
    assert!(
        overridden
            .call("roles.set_main", json!({"model": "demo/second"}))
            .await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("overrides")
    );
    overridden.stop().await;

    let hc = HostConfig::load(ConfigOptions {
        workspace: Some(root_path.clone()),
        data_dir: Some(root_path.join("data")),
        config_file: Some(file),
        env: Some(vec![("BP_STDIO_TEST_API_KEY".into(), SECRET.into())]),
        ..ConfigOptions::default()
    })
    .unwrap();
    assert_eq!(hc.settings().roles.summary.models, ["demo/second"]);
    let store = hc.open_store().unwrap();
    prepare_store(&store, hc.data_dir(), hc.settings()).unwrap();
    let lifetime = HostLifetime::default();
    let context = HostContext::start(hc.into_request(), store, lifetime.clone(), None)
        .await
        .unwrap();
    let client = HostClient::in_process(context.ctx().clone());
    assert_eq!(
        (
            client.call("providers.list", json!({})).await.unwrap(),
            client.call("config.get", json!({})).await.unwrap()
        ),
        snap
    );
    client.close().await;
    lifetime.shutdown().await.unwrap();
    context.shutdown().await.unwrap();
}
