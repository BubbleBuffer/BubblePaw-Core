//! `config.set`: validate, write in place, apply through reload, and baseline tracking.
use super::*;
use bubblepaw_runner::{
    config::LoadOptions,
    config_set::Applied,
    host_api::{HostCtx, Profile, dispatch, rpc},
    provider_setup::ProviderSetup,
};

pub(super) fn setup(f: &Fixture) -> ProviderSetup {
    let opts = LoadOptions {
        workspace: f._root.path().to_owned(),
        home: None,
        custom_file: Some(f.file.clone()),
        env: vec![],
        cli: vec![],
    };
    ProviderSetup::new(opts, f.providers.startup_config())
        .unwrap()
        .with_live(f.providers.clone())
        .with_host_config(f.live.clone())
}

#[tokio::test]
async fn live_restart_keys_provider_baseline_and_host_methods_preserve_comments() {
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let text = config(&format!(
        "# top\n[agents]\nwake_debounce_ms = 13 # trailing\nauto_wake = false\n[mcp.servers.late]\ncommand={cmd}\napproval='none'\n"
    ));
    let f = Fixture::new(&text).await;
    let setup = setup(&f);

    let live = setup
        .config_set("agents.wake_debounce_ms", Some(&json!(77)))
        .await
        .unwrap();
    assert!(
        live.applied == Applied::Live
            && std::fs::read_to_string(&f.file).unwrap() == text.replace("= 13", "= 77")
    );
    setup
        .config_set("agents.wake_debounce_ms", None)
        .await
        .unwrap();
    let rem = std::fs::read_to_string(&f.file).unwrap();
    assert!(!rem.contains("wake_debounce_ms") && rem.contains("# top"));

    let restart = setup
        .config_set("storage.archive_after_days", Some(&json!(42)))
        .await
        .unwrap();
    assert_eq!(restart.applied, Applied::RestartRequired);
    assert_eq!(
        restart.reload.unwrap().restart_keys,
        ["storage.archive_after_days"]
    );

    assert!(
        setup
            .config_set("mcp.servers.late", None)
            .await
            .unwrap()
            .reload
            .is_some_and(|r| r.applied)
    );
    assert!(f.mcp.servers().is_empty() && f.live.main_registry().get("mcp__late__echo").is_none());

    let mut ctx = HostCtx::for_store(f.store.clone(), f._root.path().to_owned());
    (ctx.providers, ctx.live_config, ctx.provider_config) =
        (Some(setup), Some(f.live.clone()), Some(f.providers.clone()));
    assert_eq!(
        dispatch(
            &ctx,
            Profile::Full,
            "config.set",
            json!({"key":"agents.auto_wake","value":false})
        )
        .await
        .unwrap()["applied"],
        "live"
    );
    let got = dispatch(&ctx, Profile::Read, "config.get", json!({}))
        .await
        .unwrap();
    let find = |k: &str| {
        got["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["key"] == k)
            .unwrap()
            .clone()
    };
    assert!(
        find("agents.auto_wake")["value"] == false
            && find("storage.archive_after_days")["pending_restart"] == true
    );

    for (key, val, code, data) in [
        (
            "agents.max_depth",
            json!("x"),
            -32011,
            Some(json!({"key":"agents.max_depth"})),
        ),
        (
            "mcp.servers.late",
            json!({"url":"http://example.com/mcp"}),
            -32012,
            Some(json!({"key":"mcp.servers.late.url"})),
        ),
        ("no.such", json!(1), -32010, None),
    ] {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"config.set","params":{"key": key, "value": val}});
        let res = rpc::handle(&ctx, Profile::Full, req).await.unwrap();
        assert!(res["error"]["code"] == code && res["error"].get("data") == data.as_ref());
    }
    f.shutdown().await;
}
