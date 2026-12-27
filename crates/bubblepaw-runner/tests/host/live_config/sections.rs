//! Section owners, toolsets, declared tools, MCP deferral and `config.set` RPC/comment preservation.
use super::*;
use bubblepaw_runner::{
    config::LoadOptions,
    config_set::Applied,
    host_api::{HostCtx, Profile, dispatch, rpc},
    provider_setup::ProviderSetup,
};

fn setup(f: &Fixture) -> ProviderSetup {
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
async fn live_restart_sections_and_toolsets_follow_ownership() {
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let extra = "[toolsets.looker]\ntools=['category:files','history_search']\n";
    let f = Fixture::new(&config(extra)).await;
    let hub = f.providers.hub();
    let (mut sub, mut ctx, mut mcp) = (f.providers.subscribe(), hub.context(), hub.mcp());

    let edited = config(extra).replace("demo/first", "alternate/second")
        + "[providers.alternate]\nkind='scripted'\n[context]\nwindow_tokens=64000\n\
           [mcp.servers.later]\ncommand='unused'\nenabled=false\n";
    f.write(&edited);
    let r = f.live.reload(None).await;
    assert!(
        r.applied
            && !r.restart_needed
            && sub.borrow_and_update().settings.main_model == "alternate/second"
            && ctx.borrow_and_update().window_tokens == Some(64000)
            && mcp.borrow_and_update().servers.contains_key("later")
    );

    let ps = setup(&f);
    assert!(
        !ps.config_set("agent.toolset", Some(&json!("looker")))
            .await
            .unwrap()
            .reload
            .unwrap()
            .restart_needed
    );
    let main = f.live.main_registry();
    assert!(
        main.get("read").is_some()
            && main.get("exec").is_none()
            && main.is_unavailable("exec")
            && f.live.registry().get("exec").is_some()
    );
    assert!(
        ps.config_set("agent.toolset", Some(&json!("missing")))
            .await
            .is_err()
    );

    f.write(&config(&format!(
        "[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['echo','pid']\n"
    )));
    f.live.reload(None).await;
    assert!(f.live.registry().is_deferred("mcp__late__echo"));

    f.write(&config(&format!(
        "[mcp.servers.late]\ncommand={cmd}\napproval='none'\ninclude_tools=['echo','pid']\ndefer=false\n"
    )));
    let report = f.live.reload(None).await;
    let reg = f.live.registry();
    assert!(
        report.applied
            && !reg.is_deferred("mcp__late__echo")
            && reg
                .with_execution_mode(ExecutionMode::Native)
                .definitions()
                .iter()
                .any(|t| t.name == "mcp__late__echo")
            && report
                .changed
                .iter()
                .any(|c| c.contains("visibility settings updated"))
            && !report.changed.iter().any(|c| c.contains("restarted"))
    );
    f.shutdown().await;
}

#[tokio::test]
async fn declared_tools_hide_the_other_built_ins_behind_lookup() {
    let f = Fixture::boot(
        tempfile::tempdir().unwrap(),
        &config("[agent]\ndeclared_tools=['category:files','exec']\n[agents]\nauto_wake=false\n"),
        None,
        ExecutionMode::Native,
        None,
    )
    .await;
    let template = f.harness.request_template(&f.session).unwrap();
    let mut declared: Vec<_> = template.tools.iter().map(|t| t.name.as_str()).collect();
    declared.sort_unstable();
    assert_eq!(
        declared,
        [
            "call_tool",
            "edit",
            "exec",
            "read",
            "search",
            "tool_search",
            "write"
        ]
    );
    let main = f.live.main_registry();
    let hidden: Vec<_> = main
        .capabilities()
        .into_iter()
        .map(|tool| tool.name)
        .filter(|name| main.is_deferred(name))
        .collect();
    assert!(hidden.contains(&"agent".into()) && hidden.contains(&"reload".into()));
    assert!(
        template
            .system_prompt
            .contains(&format!("run them with call_tool): {}.", hidden.join(", "))),
        "{}",
        template.system_prompt
    );
    // Children and JS chats keep every tool as it was.
    assert!(!f.live.registry().is_deferred("agent"));
    assert!(
        !main
            .with_execution_mode(ExecutionMode::Js)
            .is_deferred("agent")
    );

    let call = |name: &'static str, arguments: serde_json::Value| {
        f.harness.call_tool(
            &f.session,
            name,
            arguments,
            RunOptions::default(),
            CancellationToken::new(),
        )
    };
    let query = format!("select:{}", hidden.join(","));
    let found = call("tool_search", json!({"query":query})).await.unwrap();
    let found: serde_json::Value = serde_json::from_str(&found.body()).unwrap();
    assert_eq!(found["tools"].as_array().unwrap().len(), hidden.len());
    for (name, arguments) in [
        ("reload", json!({})),
        ("jobs", json!({})),
        ("agent", json!({"task":"look around"})),
    ] {
        let result = call("call_tool", json!({"name":name,"arguments":arguments}))
            .await
            .unwrap();
        assert!(!result.is_error, "{name}: {}", result.body());
    }
    // The child runs in the background; neither its effect nor the wrapper's stays open.
    crate::common::wait_until(Duration::from_secs(20), || {
        f.store.pending_effects(&f.session).unwrap().is_empty()
    })
    .await;
    f.shutdown().await;
}

#[tokio::test]
async fn config_set_preserves_comments_classifies_restart_and_reports_rpc_errors() {
    let cmd = toml::Value::String(env!("CARGO_BIN_EXE_bubblepaw-runner-fake-mcp").into());
    let text = config(&format!(
        "# top\n[agents]\nwake_debounce_ms = 13 # trailing\nauto_wake = false\n\
         [toolsets.looker]\ntools=['category:files']\n\
         [mcp.servers.late]\ncommand={cmd}\napproval='none'\n"
    ));
    let f = Fixture::new(&text).await;
    let ps = setup(&f);

    let live = ps
        .config_set("agents.wake_debounce_ms", Some(&json!(77)))
        .await
        .unwrap();
    assert_eq!(live.applied, Applied::Live);
    assert_eq!(
        std::fs::read_to_string(&f.file).unwrap(),
        text.replace("= 13", "= 77")
    );
    ps.config_set("agents.wake_debounce_ms", None)
        .await
        .unwrap();
    let rem = std::fs::read_to_string(&f.file).unwrap();
    assert!(!rem.contains("wake_debounce_ms") && rem.contains("# top"));

    assert_eq!(
        ps.config_set("agent.toolset", Some(&json!("looker")))
            .await
            .unwrap()
            .applied,
        Applied::Live
    );
    let restart = ps
        .config_set("storage.archive_after_days", Some(&json!(42)))
        .await
        .unwrap();
    assert_eq!(restart.applied, Applied::RestartRequired);
    assert_eq!(
        restart.reload.unwrap().restart_keys,
        ["storage.archive_after_days"]
    );
    assert!(
        ps.config_set("mcp.servers.late", None)
            .await
            .unwrap()
            .reload
            .is_some_and(|r| r.applied)
            && f.mcp.servers().is_empty()
    );

    let mut ctx = HostCtx::for_store(f.store.clone(), f._root.path().to_owned());
    (ctx.providers, ctx.live_config, ctx.provider_config) =
        (Some(ps), Some(f.live.clone()), Some(f.providers.clone()));
    assert_eq!(
        dispatch(
            &ctx,
            Profile::Full,
            "config.set",
            json!({"key": "agents.auto_wake", "value": false})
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
            Some(json!({"key": "agents.max_depth"})),
        ),
        (
            "mcp.servers.late",
            json!({"url": "http://example.com/mcp"}),
            -32012,
            Some(json!({"key": "mcp.servers.late.url"})),
        ),
        ("no.such", json!(1), -32010, None),
    ] {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"config.set","params":{"key": key, "value": val}});
        let res = rpc::handle(&ctx, Profile::Full, req).await.unwrap();
        assert!(res["error"]["code"] == code && res["error"].get("data") == data.as_ref());
    }
    f.shutdown().await;
}
