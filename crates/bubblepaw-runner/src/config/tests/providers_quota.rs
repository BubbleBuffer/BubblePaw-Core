//! Config secret/credential redaction across providers, extensions, MCP, attach and web/crawl.
use super::*;

#[test]
fn config_render_and_errors_redact_provider_extension_mcp_and_attach_secrets() {
    let root = tempfile::tempdir().unwrap();
    let mut opts = options_with_env(
        root.path(),
        vec![
            (
                "BUBBLEPAW_PRIVATE_KEY".into(),
                "secret-never-print-this".into(),
            ),
            ("OPENAI_API_KEY".into(), "second-secret".into()),
        ],
    );
    opts.cli = vec![
        Override::set("providers.opencode.key_env='BUBBLEPAW_PRIVATE_KEY'").unwrap(),
        Override::set("context.compact_threshold_tokens=150000").unwrap(),
    ];
    let config = EffectiveConfig::load(opts).unwrap();
    let rendered = config.render().unwrap();
    assert!(rendered.contains("# source: default"));
    assert!(rendered.contains("# source: CLI"));
    assert!(rendered.contains("BUBBLEPAW_PRIVATE_KEY"));
    assert!(!rendered.contains("secret-never-print-this"));
    assert!(!rendered.contains("second-secret"));
    assert_eq!(toml::from_str::<Value>(&rendered).unwrap(), config.value);

    let quoted = EffectiveConfig::load(options_with_env(
        root.path(),
        vec![
            (
                "BUBBLEPAW_PROVIDERS__OPENCODE__KEY_ENV".into(),
                "'BUBBLEPAW_PRIVATE_KEY'".into(),
            ),
            ("BUBBLEPAW_PRIVATE_KEY".into(), "secret-value".into()),
        ],
    ))
    .unwrap();
    assert_eq!(
        quoted.settings().unwrap().endpoints.opencode_key_env,
        "BUBBLEPAW_PRIVATE_KEY"
    );
    assert!(!quoted.render().unwrap().contains("secret-value"));

    // Extensions redact credential-looking env keys while preserving ordinary env vars.
    let ext_file = root.path().join("ext.toml");
    write(
        &ext_file,
        "[extensions.claude-code-b]\ncommand='bun'\nargs=['run','src/main.ts']\n\
         [extensions.claude-code-b.env]\nCLAUDE_CONFIG_DIR='/home/user/.claude-b'\n\
         BUBBLEPAW_CC_SYSTEM_PROMPT='replace'\nANTHROPIC_API_KEY='sk-private'\n",
    );
    let mut ext_opts = options(root.path());
    ext_opts.custom_file = Some(ext_file);
    let ext_cfg = EffectiveConfig::load(ext_opts).unwrap();
    let ext_env = &ext_cfg.settings().unwrap().extensions[0].env;
    assert_eq!(ext_env["CLAUDE_CONFIG_DIR"], "/home/user/.claude-b");
    assert_eq!(ext_env["BUBBLEPAW_CC_SYSTEM_PROMPT"], "replace");
    let ext_rendered = ext_cfg.render().unwrap();
    assert!(ext_rendered.contains("/home/user/.claude-b"));
    assert!(!ext_rendered.contains("sk-private"));

    // MCP env_from and headers_from (including dotted headers & env overrides) stay references.
    let mcp_file = root.path().join("mcp.toml");
    write(
        &mcp_file,
        "[mcp.servers.github]\ncommand='github-mcp-server'\nargs=['stdio']\n\
         env={LOG_LEVEL='warn'}\n\
         env_from={GITHUB_PERSONAL_ACCESS_TOKEN='BUBBLEPAW_SYNTHETIC_GITHUB_TOKEN'}\n\
         [mcp.servers.remote]\nurl='https://example.com/mcp'\n\
         headers_from={'X.Trace'='BUBBLEPAW_CUSTOM_TOKEN'}\n",
    );
    let mut mcp_opts = options_with_env(
        root.path(),
        vec![
            (
                "BUBBLEPAW_SYNTHETIC_GITHUB_TOKEN".into(),
                "never-render-this-value".into(),
            ),
            (
                "BUBBLEPAW_CUSTOM_TOKEN".into(),
                "never-render-this-value".into(),
            ),
            (
                "BUBBLEPAW_MCP__SERVERS__REMOTE__HEADERS_FROM__AUTHORIZATION".into(),
                "BUBBLEPAW_SYNTHETIC_AUTH".into(),
            ),
            (
                "BUBBLEPAW_SYNTHETIC_AUTH".into(),
                "Bearer never-render-this-value".into(),
            ),
        ],
    );
    mcp_opts.custom_file = Some(mcp_file);
    mcp_opts.cli = vec![Override::set("mcp.header_key_envs=['BUBBLEPAW_SYNTHETIC_AUTH']").unwrap()];
    let mcp_cfg = EffectiveConfig::load(mcp_opts).unwrap();
    let mcp = &mcp_cfg.settings().unwrap().mcp;
    assert_eq!(
        mcp.servers["github"].env_from["GITHUB_PERSONAL_ACCESS_TOKEN"],
        "BUBBLEPAW_SYNTHETIC_GITHUB_TOKEN"
    );
    assert_eq!(
        mcp.servers["remote"].headers_from["X.Trace"],
        "BUBBLEPAW_CUSTOM_TOKEN"
    );
    assert_eq!(
        mcp.servers["remote"].headers_from["authorization"],
        "BUBBLEPAW_SYNTHETIC_AUTH"
    );
    let mcp_rendered = mcp_cfg.render().unwrap();
    assert!(mcp_rendered.contains("BUBBLEPAW_SYNTHETIC_GITHUB_TOKEN"));
    assert!(mcp_rendered.contains("BUBBLEPAW_CUSTOM_TOKEN"));
    assert!(mcp_rendered.contains("BUBBLEPAW_SYNTHETIC_AUTH"));
    assert!(!mcp_rendered.contains("never-render-this-value"));
    assert!(!format!("{mcp:?}").contains("never-render-this-value"));
    let reloaded: Value = toml::from_str(&mcp_rendered).unwrap();
    assert_eq!(
        reloaded["mcp"]["servers"]["remote"]["headers_from"]["X.Trace"].as_str(),
        Some("BUBBLEPAW_CUSTOM_TOKEN")
    );

    // Invalid HTTP MCP configs fail without echoing secret values.
    for entry in [
        "mcp.header_key_envs='synthetic-secret'",
        "mcp.header_key_envs=['Bearer synthetic-secret']",
        "mcp.servers.remote.url=42",
        "mcp.servers.remote.url='http://example.com/synthetic-secret'",
        "mcp.servers.remote.url='https://user:synthetic-secret@example.com/mcp'",
        "mcp.servers.remote.url='https://example.com/mcp?token=synthetic-secret'",
        "mcp.servers.remote.url='https://example.com/mcp#synthetic-secret'",
        "mcp.servers.remote.command='synthetic-secret'",
        "mcp.servers.remote.args=['synthetic-secret']",
        "mcp.servers.remote.cwd='synthetic-secret'",
        "mcp.servers.remote.env={LOG_LEVEL='synthetic-secret'}",
        "mcp.servers.remote.env_from={TOKEN='SYNTHETIC_TOKEN'}",
        "mcp.servers.remote.headers_from='synthetic-secret'",
        "mcp.servers.remote.headers_from={Authorization=42}",
        "mcp.servers.remote.headers_from={Authorization='Bearer synthetic-secret'}",
        "mcp.servers.remote.headers_from={Authorization='DISALLOWED_AUTH'}",
        "mcp.servers.remote.headers_from={Authorization='MCP_TOKEN',authorization='MCP_TOKEN'}",
        "mcp.servers.remote.headers_from={Accept='MCP_TOKEN'}",
        "mcp.servers.remote.headers_from={'Mcp-Session-Id'='MCP_TOKEN'}",
        "mcp.servers.remote.headers_from={'bad header'='MCP_TOKEN'}",
    ] {
        let mut bad = options(root.path());
        bad.cli = vec![
            Override::set("mcp.servers.remote.url='https://example.com/mcp'").unwrap(),
            Override::set(entry).unwrap(),
        ];
        let error = format!("{:#}", EffectiveConfig::load(bad).expect_err(entry));
        assert!(!error.contains("synthetic-secret"), "{error}");
    }

    // Attach preparation forwards only allowlisted referenced env vars and redacts secrets.
    let mut attach = options_with_env(
        root.path(),
        vec![
            ("CODEX_HOME".into(), "credentials".into()),
            ("OPENAI_API_KEY".into(), "private-client-credential".into()),
            ("BP_FAKE_STEP_LOG".into(), "client-log".into()),
            ("ATTACH_MCP_TOKEN".into(), "private-mcp-credential".into()),
            ("CRAWL4AI_API_TOKEN".into(), "client-crawl-token".into()),
            ("BUBBLEPAW_STORAGE__DATA_DIR".into(), "records".into()),
        ],
    );
    attach.cli = vec![
        Override::set("skills.dirs=['skills']").unwrap(),
        Override::set("web.fetch_backend=['direct','crawl4ai:http://127.0.0.1:11235']").unwrap(),
        Override::set("mcp.servers.fixture.command='fixture'").unwrap(),
        Override::set("mcp.servers.fixture.env_from.TOKEN='ATTACH_MCP_TOKEN'").unwrap(),
        Override::set("mcp.servers.fixture.env_from.SHARED='OPENAI_API_KEY'").unwrap(),
    ];
    let mut original = EffectiveConfig::load(attach).unwrap();
    original.anchor_paths(root.path());
    assert!(
        !serde_json::to_string(&original)
            .unwrap()
            .contains("client-log")
    );
    original.prepare_for_attach();
    let wire = serde_json::to_string(&original).unwrap();
    assert!(!wire.contains("client-log") && !wire.contains("CODEX_HOME"));
    let snapshot: EffectiveConfig = serde_json::from_slice(wire.as_bytes()).unwrap();
    for cfg in [snapshot.clone(), snapshot.reload().unwrap()] {
        let s = cfg.settings().unwrap();
        assert_eq!(s.storage.data_dir, root.path().join("records"));
        assert_eq!(s.skills.dirs, vec![root.path().join("skills")]);
        assert_eq!(cfg.environment("CODEX_HOME"), None);
        assert_eq!(
            cfg.environment("CRAWL4AI_API_TOKEN").as_deref(),
            Some("client-crawl-token")
        );
        assert_eq!(
            s.providers["codex"].auth_file,
            Some(root.path().join("credentials/auth.json"))
        );
        assert_eq!(
            cfg.codex_models_cache(),
            Some(root.path().join("credentials/models_cache.json"))
        );
        assert_eq!(cfg.environment("UNSET_CLIENT_CREDENTIAL"), None);
        assert_eq!(
            cfg.environment("OPENAI_API_KEY").as_deref(),
            Some("private-client-credential")
        );
        assert_eq!(cfg.environment("BP_FAKE_STEP_LOG"), None);
        assert_eq!(
            cfg.mcp_environment(),
            vec![
                ("ATTACH_MCP_TOKEN".into(), "private-mcp-credential".into()),
                ("OPENAI_API_KEY".into(), "private-client-credential".into()),
            ]
        );
        let runtime = cfg.runtime_environment();
        assert!(!runtime.iter().any(|(_, v)| v == "private-mcp-credential"));
        assert!(
            runtime
                .iter()
                .any(|(k, v)| k == "OPENAI_API_KEY" && v == "private-client-credential")
        );
        assert!(!format!("{cfg:?}").contains("private-client-credential"));
        assert!(!cfg.render().unwrap().contains("private-client-credential"));
        assert!(
            !cfg.load_options()
                .env
                .iter()
                .any(|(k, _)| k == "OPENAI_API_KEY")
        );
    }
}

#[cfg(feature = "net")]
#[test]
fn web_and_crawl_credentials_are_redacted_and_rejected() {
    use crate::net::SearchBackend;
    use crate::provider::LiveProviderConfig;

    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("web.toml");
    write(
        &file,
        "[web]\nenabled=true\nsearch=['brave','deepseek']\n\
         key_env='BUBBLEPAW_SYNTHETIC_BRAVE_SECRET'\n\
         deepseek_key_env='BUBBLEPAW_SYNTHETIC_DEEPSEEK_SECRET'\n",
    );
    let mut opts = options_with_env(
        root.path(),
        vec![
            (
                "BUBBLEPAW_SYNTHETIC_BRAVE_SECRET".into(),
                "never-render-brave".into(),
            ),
            (
                "BUBBLEPAW_SYNTHETIC_DEEPSEEK_SECRET".into(),
                "never-render-deepseek".into(),
            ),
        ],
    );
    opts.custom_file = Some(file);
    let effective = EffectiveConfig::load(opts).unwrap();
    let rendered = effective.render().unwrap();
    assert!(rendered.contains("BUBBLEPAW_SYNTHETIC_BRAVE_SECRET"));
    assert!(rendered.contains("BUBBLEPAW_SYNTHETIC_DEEPSEEK_SECRET"));
    assert!(!rendered.contains("never-render-brave"));
    assert!(!rendered.contains("never-render-deepseek"));
    let web_cfg = effective
        .settings()
        .unwrap()
        .web
        .net_config_with_env(&|name| effective.environment(name))
        .unwrap()
        .unwrap();
    assert!(matches!(
        web_cfg.search.as_slice(),
        [
            SearchBackend::Brave { api_key: b },
            SearchBackend::DeepSeek { api_key: d, .. }
        ] if b == "never-render-brave" && d == "never-render-deepseek"
    ));

    // Embedded credential keys and invalid URLs in [web] are rejected even when disabled.
    for entry in [
        "web.api_key=secret",
        "web.deepseek_api_key=secret",
        "web.deepseek_key_env=''",
        "web.deepseek_base_url=file:///tmp/search",
        "web.deepseek_base_url=https://user:secret@example.org",
        "web.search=searxng:https://user:secret@example.org",
        "web.fetch_backend=crawl4ai:https://user:secret@example.org",
    ] {
        let mut bad = options(root.path());
        bad.cli = vec![Override::set(entry).unwrap()];
        assert!(EffectiveConfig::load(bad).is_err(), "{entry}");
    }

    // LiveProviderConfig redacts CRAWL4AI_API_TOKEN from Debug and rejects invalid header tokens.
    let crawl = |token: &str| {
        let mut opts = options_with_env(
            root.path(),
            vec![("CRAWL4AI_API_TOKEN".into(), token.into())],
        );
        opts.cli = vec![
            Override::set("model.main='demo/first'").unwrap(),
            Override::set("providers.demo={kind='scripted'}").unwrap(),
            Override::set("web.enabled=true").unwrap(),
            Override::set("web.fetch_backend=['crawl4ai:https://example.com']").unwrap(),
        ];
        EffectiveConfig::load(opts).unwrap()
    };
    let live = LiveProviderConfig::new(crawl("invocation-fixture-token")).unwrap();
    let debug = format!("{:?}", live.snapshot().net);
    assert!(!debug.contains("invocation-fixture-token"), "{debug}");
    let before = live.snapshot();
    let error = live
        .prepare(crawl("invalid\nfixture-private-token"))
        .err()
        .expect("invalid token header must fail preparation");
    assert_eq!(error.to_string(), "invalid Crawl4AI API token header");
    assert!(Arc::ptr_eq(&before, &live.snapshot()));
}
