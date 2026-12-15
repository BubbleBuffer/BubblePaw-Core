//! Exercise the actual JSON-RPC dispatcher with isolated, offline hosts.
use crate::common::StdioHost;
use crate::fixture_binary;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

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
async fn stdio_binary_smoke_frames_rpc_redacts_secrets_and_exits_cleanly() {
    let root = fixture();
    let root_path = root.path().canonicalize().unwrap();
    let mut host = start_host(&root_path, &[]);

    let init = host.ok("initialize", json!({})).await;
    let features = init["features"].as_array().unwrap();
    assert_eq!(init["protocol_version"], "0.1");
    for f in [
        "providers.list",
        "roles.set_main",
        "session.list.pagination",
        "child.cancel",
    ] {
        assert!(features.contains(&json!(f)), "missing feature {f}");
    }

    let providers = host.ok("providers.list", json!({})).await;
    assert_eq!(providers["active_main"], "demo/first");
    assert!(
        providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "demo" && p["key_present"] == true)
    );
    assert!(!providers.to_string().contains(SECRET));

    let session = host.open(json!({"title": "smoke"})).await;
    let listed = host.ok("session.list", json!({})).await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == session)
    );
    assert_eq!(
        host.ok("session.delete", json!({"session_id": session}))
            .await,
        json!({"deleted": session, "worktrees": []})
    );
    host.stop().await;
}
