use bubblepaw_core::{
    Approval, CancellationToken, ExecutionMode, Tool, ToolContext, ToolRegistry, ToolResult,
};
use bubblepaw_mcp::{McpClientEnv, McpHost, McpServerSettings, McpSettings, McpToolSettings};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn config(args: Vec<String>) -> McpServerSettings {
    McpServerSettings {
        command: env!("CARGO_BIN_EXE_bubblepaw-fake-mcp").into(),
        args,
        startup_timeout_secs: 3,
        call_timeout_secs: 1,
        ..Default::default()
    }
}
async fn start(config: McpServerSettings, workspace: &Path) -> McpHost {
    McpHost::start(
        &McpSettings {
            servers: BTreeMap::from([("fixture".into(), config)]),
            ..Default::default()
        },
        workspace,
    )
    .await
}
fn tool(host: &McpHost, name: &str) -> Arc<dyn Tool> {
    host.tools()
        .into_iter()
        .find(|tool| tool.definition().name == format!("mcp__fixture__{name}"))
        .unwrap_or_else(|| panic!("missing {name}: {:?}", host.warnings()))
}
fn context() -> ToolContext {
    ToolContext {
        session_id: "test-session".into(),
        run_id: "test-run".into(),
        invocation_id: "test-invocation".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}
async fn invoke(host: &McpHost, name: &str, input: Value) -> ToolResult {
    tool(host, name).invoke(context(), input).await.unwrap()
}
fn requests(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
async fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !condition() {
        assert!(Instant::now() < deadline, "condition did not become true");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
fn settings(config: McpServerSettings) -> McpSettings {
    McpSettings {
        servers: BTreeMap::from([("fixture".into(), config)]),
        ..Default::default()
    }
}
fn write_tools(path: &Path, tools: Value) {
    std::fs::write(path, serde_json::to_vec(&tools).unwrap()).unwrap();
}
async fn start_with_client(
    config: McpServerSettings,
    workspace: &Path,
    client_env: McpClientEnv,
) -> McpHost {
    McpHost::start_with_client_env(
        &McpSettings {
            servers: BTreeMap::from([("fixture".into(), config)]),
            ..Default::default()
        },
        workspace,
        client_env,
    )
    .await
}

#[cfg(unix)]
fn running(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && stat
            .rsplit_once(") ")
            .is_some_and(|(_, state)| state.starts_with('Z'))
    {
        return false;
    }
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
#[cfg(unix)]
fn pid_file(path: &Path) -> u32 {
    std::fs::read_to_string(path).unwrap().parse().unwrap()
}

#[tokio::test]
async fn startup_isolation_version_checks_filters_and_collisions() {
    let root = tempfile::tempdir().unwrap();
    let host = start(
        config(vec!["--invalid-schema".into(), "--collision".into()]),
        root.path(),
    )
    .await;
    assert_eq!(host.warnings().len(), 2);
    assert!(
        host.warnings()
            .iter()
            .any(|w| w.contains("invalid input schema"))
    );
    assert!(host.warnings().iter().any(|w| w.contains("duplicate")));
    host.shutdown(Duration::ZERO).await;

    let mut filtered = config(Vec::new());
    filtered.include_tools = Some(vec!["echo".into(), "fail".into(), "image".into()]);
    filtered.exclude_tools = vec!["image".into()];
    filtered.approval = Approval::None;
    filtered.tools.insert(
        "fail".into(),
        McpToolSettings {
            approval: Some(Approval::Confirm),
        },
    );
    let host = start(filtered, root.path()).await;
    assert_eq!(host.tools().len(), 2);
    assert_eq!(tool(&host, "echo").definition().approval, Approval::None);
    assert_eq!(tool(&host, "fail").definition().approval, Approval::Confirm);
    host.shutdown(Duration::ZERO).await;

    let mut servers = BTreeMap::new();
    servers.insert("good".into(), config(Vec::new()));
    servers.insert(
        "old".into(),
        config(vec!["--version".into(), "2024-11-05".into()]),
    );
    servers.insert(
        "unsupported".into(),
        config(vec!["--version".into(), "future".into()]),
    );
    servers.insert(
        "malformed".into(),
        config(vec!["--malformed-initialize".into()]),
    );
    servers.insert("pages".into(), config(vec!["--repeat-cursor".into()]));
    servers.insert(
        "missing".into(),
        McpServerSettings {
            command: "bubblepaw-intentionally-missing-command".into(),
            ..Default::default()
        },
    );
    servers.insert(
        "disabled".into(),
        McpServerSettings {
            enabled: false,
            ..Default::default()
        },
    );
    let mut slow = config(vec!["--initialize-delay-ms".into(), "5000".into()]);
    slow.startup_timeout_secs = 1;
    servers.insert("slow1".into(), slow);

    let host = McpHost::start(
        &McpSettings {
            servers,
            ..Default::default()
        },
        root.path(),
    )
    .await;
    assert_eq!(host.tools().len(), 26);
    assert_eq!(host.warnings().len(), 5, "{:?}", host.warnings());
    assert!(host.warnings().iter().any(|w| w.contains("incompatible")));
    assert!(host.warnings().iter().any(|w| w.contains("cursor")));
    host.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn discovery_pagination_deferral_approval_and_result_conversion() {
    let root = tempfile::tempdir().unwrap();
    let server = "long_server_identity_that_cannot_fit_inside_a_single_registered_mcp_tool_name";
    let mut server_config = config(Vec::new());
    server_config.include_tools = Some(vec!["echo".into(), "pid".into()]);
    let mut cfg = McpSettings {
        servers: BTreeMap::from([(server.into(), server_config)]),
        ..Default::default()
    };
    let host = McpHost::start(&cfg, root.path()).await;
    assert!(host.warnings().is_empty(), "{:?}", host.warnings());
    let mut registry = ToolRegistry::new();
    host.register_tools(&mut registry).unwrap();
    let definitions = registry.capabilities();
    assert_eq!(definitions.len(), 2);
    for definition in &definitions {
        assert!(registry.is_deferred(&definition.name));
        assert_eq!(registry.tool_server(&definition.name), Some(server));
        assert!(definition.name.len() <= 64);
    }
    assert!(
        registry
            .with_execution_mode(ExecutionMode::Native)
            .definitions()
            .iter()
            .all(|t| !t.name.starts_with("mcp__"))
    );
    let pid_name = bubblepaw_mcp::tool_name(server, "pid");
    let pid_tool = registry.get_host(&pid_name).unwrap();
    let pid = pid_tool
        .invoke(context(), json!({}))
        .await
        .unwrap()
        .owned_text();

    cfg.servers.get_mut(server).unwrap().defer = false;
    let diff = host.reload(&cfg, None).await.unwrap();
    assert!(diff.restarted.is_empty() && diff.started.is_empty() && diff.filtered == [server]);
    let mut registry = ToolRegistry::new();
    host.register_tools(&mut registry).unwrap();
    for definition in &definitions {
        assert!(!registry.is_deferred(&definition.name));
        assert_eq!(registry.tool_server(&definition.name), Some(server));
    }
    assert_eq!(
        registry
            .with_execution_mode(ExecutionMode::Native)
            .definitions()
            .iter()
            .filter(|t| t.name.starts_with("mcp__"))
            .count(),
        2
    );
    assert_eq!(
        pid_tool.invoke(context(), json!({})).await.unwrap().body(),
        pid
    );
    host.shutdown(Duration::from_millis(100)).await;

    // Paginated discovery, approval overrides, and result conversion.
    let log = root.path().join("requests.jsonl");
    let mut paged = config(vec![
        "--log".into(),
        log.display().to_string(),
        "--paginate".into(),
    ]);
    paged.tools.insert(
        "echo".into(),
        McpToolSettings {
            approval: Some(Approval::None),
        },
    );
    let host = start(paged, root.path()).await;
    assert!(host.warnings().is_empty() && host.tools().len() == 13);
    for tool in host.tools() {
        let def = tool.definition();
        assert!(!def.read_only);
        assert_eq!(
            def.approval,
            if def.name.ends_with("__echo") {
                Approval::None
            } else {
                Approval::Confirm
            }
        );
    }
    assert_eq!(
        invoke(&host, "echo", json!({"text":"hello"})).await.body(),
        "hello"
    );
    assert!(invoke(&host, "fail", json!({})).await.is_error);
    let rpc = invoke(&host, "rpc_error", json!({})).await;
    assert!(rpc.is_error && rpc.text_has("fake RPC failure"));
    assert_eq!(
        invoke(&host, "structured", json!({})).await.body(),
        "{\"answer\":42}"
    );
    assert_eq!(
        invoke(&host, "image", json!({})).await.body(),
        "[MCP image: 4 bytes omitted]"
    );
    let binary = invoke(&host, "binary", json!({})).await.owned_text();
    assert!(
        binary.contains("audio: 1 bytes omitted")
            && binary.contains("resource:")
            && !binary.contains("YWJjZA")
    );
    let log = requests(&log);
    assert_eq!(log[0]["request"]["method"], "initialize");
    assert_eq!(log[0]["request"]["params"]["protocolVersion"], "2025-06-18");
    assert_eq!(log[1]["request"]["method"], "notifications/initialized");
    assert_eq!(
        log.iter()
            .filter(|l| l["request"]["method"] == "tools/list")
            .count(),
        2
    );
    host.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn timeout_cancel_drop_and_parallel_correlation() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("requests.jsonl");
    let host = start(
        config(vec!["--log".into(), log.display().to_string()]),
        root.path(),
    )
    .await;
    let slow = tool(&host, "slow");
    let pending =
        tokio::spawn(async move { slow.invoke(context(), json!({"ms":5000})).await.unwrap() });
    eventually(|| {
        requests(&log)
            .iter()
            .any(|line| line["request"]["method"] == "tools/call")
    })
    .await;
    assert_eq!(
        invoke(&host, "echo", json!({"text":"parallel"}))
            .await
            .body(),
        "parallel"
    );
    let timed_out = pending.await.unwrap();
    assert!(timed_out.is_error && !timed_out.pending && timed_out.text_has("outcome unknown"));
    eventually(|| {
        requests(&log)
            .iter()
            .any(|line| line["request"]["method"] == "notifications/cancelled")
    })
    .await;
    assert_eq!(
        requests(&log)
            .iter()
            .filter(|line| line["request"]["params"]["name"] == "slow")
            .count(),
        1
    );
    assert_eq!(
        invoke(&host, "echo", json!({"text":"still alive"}))
            .await
            .body(),
        "still alive"
    );

    // Dropping an in-flight call sends notifications/cancelled with matching requestId.
    let drop_slow = tool(&host, "slow");
    let before_count = requests(&log).len();
    let dropped =
        tokio::spawn(async move { drop_slow.invoke(context(), json!({"ms":5000})).await });
    eventually(|| {
        requests(&log)[before_count..]
            .iter()
            .any(|line| line["request"]["method"] == "tools/call")
    })
    .await;
    let id = requests(&log)[before_count..]
        .iter()
        .find(|line| line["request"]["method"] == "tools/call")
        .unwrap()["request"]["id"]
        .clone();
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    eventually(|| {
        requests(&log).iter().any(|line| {
            line["request"]["method"] == "notifications/cancelled"
                && line["request"]["params"]["requestId"] == id
        })
    })
    .await;
    let cancelled: Value =
        serde_json::from_str(&invoke(&host, "cancelled", json!({})).await.body()).unwrap();
    assert!(cancelled.as_array().unwrap().contains(&id));
    host.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn crash_fails_pending_call_and_next_call_reinitializes_and_relists() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("requests.jsonl");
    let host = start(
        config(vec!["--log".into(), log.display().to_string()]),
        root.path(),
    )
    .await;
    let first_pid = invoke(&host, "pid", json!({})).await.owned_text();
    let crash = invoke(&host, "crash", json!({})).await;
    assert!(crash.is_error && crash.text_has("server exited; outcome unknown"));
    let second_pid = invoke(&host, "pid", json!({})).await.owned_text();
    assert_ne!(first_pid, second_pid);
    let lines = requests(&log);
    assert_eq!(
        lines
            .iter()
            .filter(|l| l["request"]["method"] == "initialize")
            .count(),
        2
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l["request"]["method"] == "tools/list")
            .count(),
        2
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l["request"]["params"]["name"] == "crash")
            .count(),
        1
    );
    host.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn env_cwd_and_client_env_isolation_and_redaction() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("child")).unwrap();
    let mut cfg = config(Vec::new());
    cfg.cwd = Some("child".into());
    cfg.env.insert("PLAIN_VALUE".into(), "ordinary".into());
    cfg.env_from.insert("CHILD_SECRET".into(), "PATH".into());
    let host = start(cfg.clone(), root.path()).await;
    assert_eq!(
        invoke(&host, "env", json!({"name":"CHILD_SECRET"}))
            .await
            .body(),
        "[redacted]"
    );
    assert_eq!(
        invoke(&host, "env", json!({"name":"PLAIN_VALUE"}))
            .await
            .body(),
        "ordinary"
    );
    assert_eq!(
        Path::new(&invoke(&host, "cwd", json!({})).await.owned_text()),
        root.path().join("child")
    );
    host.shutdown(Duration::ZERO).await;

    cfg.args = vec![
        "--stderr-env".into(),
        "CHILD_SECRET".into(),
        "--version".into(),
        "unsupported".into(),
    ];
    let warn_host = start(cfg, root.path()).await;
    assert!(warn_host.tools().is_empty() && warn_host.warnings().len() == 1);
    assert!(warn_host.warnings()[0].contains("[redacted]"));
    assert!(!warn_host.warnings()[0].contains(&std::env::var("PATH").unwrap()));
    warn_host.shutdown(Duration::ZERO).await;

    // Client env overlays, config precedence, Debug redaction, and no host fallback.
    let mut snap_cfg = config(Vec::new());
    snap_cfg.env.insert("PLAIN_VALUE".into(), "ordinary".into());
    snap_cfg
        .env
        .insert("CLIENT_OVERRIDDEN".into(), "config-wins".into());
    snap_cfg
        .env_from
        .insert("CHILD_SECRET".into(), "CLIENT_SECRET".into());
    let client = McpClientEnv::new([
        ("CLIENT_SECRET", "client-secret-value"),
        ("CLIENT_FORWARDED", "forwarded-value"),
        ("CLIENT_OVERRIDDEN", "forwarded-loses"),
    ]);
    assert!(!format!("{client:?}").contains("client-secret-value"));
    let host = start_with_client(snap_cfg, root.path(), client).await;
    assert!(host.warnings().is_empty(), "{:?}", host.warnings());
    assert_eq!(
        invoke(&host, "env", json!({"name":"CHILD_SECRET"}))
            .await
            .body(),
        "[redacted]"
    );
    assert_eq!(
        invoke(&host, "env", json!({"name":"CLIENT_FORWARDED"}))
            .await
            .body(),
        ""
    );
    assert_eq!(
        invoke(&host, "env", json!({"name":"CLIENT_OVERRIDDEN"}))
            .await
            .body(),
        "config-wins"
    );
    assert_eq!(
        invoke(&host, "env", json!({"name":"PLAIN_VALUE"}))
            .await
            .body(),
        "ordinary"
    );
    host.shutdown(Duration::ZERO).await;

    let mut miss = config(Vec::new());
    miss.env_from.insert("CHILD_SECRET".into(), "PATH".into());
    let missing = start_with_client(
        miss,
        root.path(),
        McpClientEnv::new([("UNRELATED_CLIENT_VALUE", "unused")]),
    )
    .await;
    assert!(
        missing.tools().is_empty()
            && missing
                .warnings()
                .join("\n")
                .contains("required host environment variable is missing")
    );
    missing.shutdown(Duration::ZERO).await;

    // Snapshot survives forced reload & crash reconnect, and stays isolated per server.
    let mut a = config(Vec::new());
    a.env_from
        .insert("GITHUB_TOKEN".into(), "CLIENT_GITHUB_TOKEN".into());
    let b = config(Vec::new());
    let multi = McpSettings {
        servers: BTreeMap::from([("a".into(), a), ("b".into(), b)]),
        ..Default::default()
    };
    let mhost = McpHost::start_with_client_env(
        &multi,
        root.path(),
        McpClientEnv::new([("CLIENT_GITHUB_TOKEN", "client-github-value")]),
    )
    .await;
    assert!(mhost.warnings().is_empty(), "{:?}", mhost.warnings());
    let read_env = |server: &'static str, name: &'static str| {
        let t = mhost
            .tools()
            .into_iter()
            .find(|t| t.definition().name == format!("mcp__{server}__env"))
            .unwrap();
        async move {
            t.invoke(context(), json!({"name": name}))
                .await
                .unwrap()
                .owned_text()
        }
    };
    let pid_a = mhost
        .tools()
        .into_iter()
        .find(|t| t.definition().name == "mcp__a__pid")
        .unwrap();
    let first_pid = pid_a
        .invoke(context(), json!({}))
        .await
        .unwrap()
        .owned_text();
    assert_eq!(read_env("a", "GITHUB_TOKEN").await, "[redacted]");
    assert_eq!(read_env("b", "GITHUB_TOKEN").await, "");
    assert_eq!(read_env("b", "CLIENT_GITHUB_TOKEN").await, "");
    assert_eq!(
        mhost.reload(&multi, Some("a")).await.unwrap().restarted,
        ["a"]
    );
    assert_ne!(
        pid_a
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .owned_text(),
        first_pid
    );
    assert_eq!(read_env("a", "GITHUB_TOKEN").await, "[redacted]");
    let crash_a = mhost
        .tools()
        .into_iter()
        .find(|t| t.definition().name == "mcp__a__crash")
        .unwrap();
    assert!(crash_a.invoke(context(), json!({})).await.unwrap().is_error);
    assert_eq!(read_env("a", "GITHUB_TOKEN").await, "[redacted]");
    mhost.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn reload_filters_notifications_drain_and_cancel() {
    let root = tempfile::tempdir().unwrap();
    let tools_file = root.path().join("tools.json");
    let log = root.path().join("requests.jsonl");
    write_tools(
        &tools_file,
        json!([
            {"name":"echo","description":"old echo","inputSchema":{"type":"object"}},
            {"name":"pid","inputSchema":{"type":"object"}},
            {"name":"read_note","inputSchema":{"type":"object"}},
            {"name":"read_secret","inputSchema":{"type":"object"}},
            {"name":"other","inputSchema":{"type":"object"}}
        ]),
    );
    let mut base_cfg = settings(config(vec![
        "--tools-file".into(),
        tools_file.display().to_string(),
        "--log".into(),
        log.display().to_string(),
    ]));
    base_cfg.servers.get_mut("fixture").unwrap().include_tools = Some(vec![
        "echo".into(),
        "pid".into(),
        "read_*".into(),
        "bad".into(),
    ]);
    base_cfg.servers.get_mut("fixture").unwrap().exclude_tools = vec!["*_secret".into()];
    let host = Arc::new(McpHost::start(&base_cfg, root.path()).await);
    let names = |host: &McpHost| {
        host.tools()
            .iter()
            .map(|t| t.definition().name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&host),
        [
            "mcp__fixture__echo",
            "mcp__fixture__pid",
            "mcp__fixture__read_note"
        ]
    );
    let first_pid = invoke(&host, "pid", json!({})).await.owned_text();
    let old_echo = tool(&host, "echo");
    let old_pid = tool(&host, "pid");

    // Notification updates validated tools and filters without restarting the child process.
    write_tools(
        &tools_file,
        json!([
            {"name":"echo","description":"new echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}},
            {"name":"read_new","inputSchema":{"type":"object"}},
            {"name":"read_secret","inputSchema":{"type":"object"}},
            {"name":"bad","inputSchema":{"type":17}},
            {"name":"other","inputSchema":{"type":"object"}}
        ]),
    );
    old_echo
        .invoke(context(), json!({"notify_tools_changed":true}))
        .await
        .unwrap();
    let refreshed = host.refresh_tools().await;
    assert_eq!(refreshed.added, ["mcp__fixture__read_new"]);
    assert_eq!(
        refreshed.removed,
        ["mcp__fixture__pid", "mcp__fixture__read_note"]
    );
    assert_eq!(refreshed.changed, ["mcp__fixture__echo"]);
    assert!(
        refreshed
            .warnings
            .iter()
            .any(|w| w.contains("invalid input schema"))
    );
    assert_eq!(
        names(&host),
        ["mcp__fixture__echo", "mcp__fixture__read_new"]
    );
    assert!(
        old_pid
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .text_has("removed")
    );
    assert!(
        old_echo
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .text_has("definition changed")
    );
    assert_eq!(
        invoke(&host, "echo", json!({"text":"new schema"}))
            .await
            .body(),
        "new schema"
    );

    // Filter-only reloads adjust inventory without reconnect; invalid reload preserves state.
    let removed_new = tool(&host, "read_new");
    base_cfg.servers.get_mut("fixture").unwrap().include_tools =
        Some(vec!["echo".into(), "other".into()]);
    let changed = host.reload(&base_cfg, None).await.unwrap();
    assert_eq!(changed.filtered, ["fixture"]);
    assert!(changed.restarted.is_empty());
    assert_eq!(changed.added, ["mcp__fixture__other"]);
    assert_eq!(changed.removed, ["mcp__fixture__read_new"]);
    assert!(
        removed_new
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .text_has("not sent")
    );
    assert!(host.reload(&base_cfg, None).await.unwrap().is_empty());

    let mut invalid_cfg = base_cfg.clone();
    invalid_cfg.servers.get_mut("fixture").unwrap().url =
        Some("https://example.invalid/mcp".into());
    assert!(host.reload(&invalid_cfg, None).await.is_err());
    assert_eq!(names(&host), ["mcp__fixture__echo", "mcp__fixture__other"]);

    // Cancelling reload during candidate startup keeps current generation and kills candidate.
    let candidate_log = root.path().join("candidate.jsonl");
    let mut cancel_cfg = base_cfg.clone();
    cancel_cfg.servers.insert(
        "candidate".into(),
        McpServerSettings {
            args: vec![
                "--initialize-delay-ms".into(),
                "2000".into(),
                "--log".into(),
                candidate_log.display().to_string(),
            ],
            ..config(Vec::new())
        },
    );
    let reloading = host.clone();
    let pending = tokio::spawn(async move { reloading.reload(&cancel_cfg, None).await });
    eventually(|| {
        requests(&candidate_log)
            .iter()
            .any(|r| r["request"]["method"] == "initialize")
    })
    .await;
    #[cfg(unix)]
    let candidate_pid = requests(&candidate_log)[0]["pid"].as_u64().unwrap() as u32;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert!(
        host.tools()
            .iter()
            .all(|t| !t.definition().name.contains("candidate"))
    );
    #[cfg(unix)]
    eventually(|| !running(candidate_pid)).await;

    // Add, force restart, remove, and missing server error.
    let mut added_cfg = base_cfg.clone();
    added_cfg.servers.insert("extra".into(), config(Vec::new()));
    let added = host.reload(&added_cfg, None).await.unwrap();
    assert_eq!(added.started, ["extra"]);
    write_tools(
        &tools_file,
        json!([{"name":"pid","inputSchema":{"type":"object"}}]),
    );
    added_cfg.servers.get_mut("fixture").unwrap().include_tools = None;
    let forced = host.reload(&added_cfg, Some("fixture")).await.unwrap();
    assert_eq!(forced.restarted, ["fixture"]);
    assert!(host.reload(&added_cfg, Some("missing")).await.is_err());

    // Forced reload replaced the process cleanly and removal stops it.
    let pid_after_force = invoke(&host, "pid", json!({})).await.owned_text();
    assert_ne!(pid_after_force, first_pid);
    let retained_pid = tool(&host, "pid");
    added_cfg.servers.remove("fixture");
    let stopped = host.reload(&added_cfg, None).await.unwrap();
    assert_eq!(stopped.stopped, ["fixture"]);
    let err = retained_pid.invoke(context(), json!({})).await.unwrap();
    assert!(err.is_error && err.text_has("removed") && err.text_has("not sent"));
    host.shutdown(Duration::from_millis(100)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_and_drop_kill_owned_unix_process_groups_and_disable_retained_tools() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent.pid");
    let child = root.path().join("child.pid");
    let args = vec![
        "--pid-file".into(),
        parent.display().to_string(),
        "--child-pid-file".into(),
        child.display().to_string(),
        "--ignore-eof".into(),
    ];
    let host = start(config(args.clone()), root.path()).await;
    let parent_pid = pid_file(&parent);
    let child_pid = pid_file(&child);
    assert!(running(parent_pid) && running(child_pid));
    let retained = tool(&host, "echo");
    host.shutdown(Duration::from_millis(30)).await;
    eventually(|| !running(parent_pid) && !running(child_pid)).await;
    let result = retained
        .invoke(context(), json!({"text":"after shutdown"}))
        .await
        .unwrap();
    assert!(result.is_error && result.text_has("not sent"));

    let host = start(config(args), root.path()).await;
    let parent_pid = pid_file(&parent);
    let child_pid = pid_file(&child);
    let retained = tool(&host, "echo");
    drop(host);
    eventually(|| !running(parent_pid) && !running(child_pid)).await;
    assert!(
        retained
            .invoke(context(), json!({}))
            .await
            .unwrap()
            .is_error
    );
}
