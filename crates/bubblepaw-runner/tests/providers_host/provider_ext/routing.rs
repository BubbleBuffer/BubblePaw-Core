use super::*;

#[test]
fn extensions_file_resolves_relative_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("extensions.json");
    let raw = r#"[{"id":"claude-code","command":"bun","args":["run","main.ts"],"cwd":"ext"},{"id":"b","command":"b"}]"#;
    std::fs::write(&path, raw).unwrap();
    let entries = load_extensions(&path).unwrap();
    assert!(
        entries[0].cwd.as_deref() == Some(dir.path().join("ext").as_path())
            && entries[0].args == ["run", "main.ts"]
            && entries[1].cwd.is_none()
    );
}

#[tokio::test]
async fn extension_env_usage_limit_failover_and_reported_model_pricing() {
    let p = fake_with_env(
        "fake",
        &[
            ("BP_FAKE_ENV", "account-b"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude-b"),
        ],
    );
    let st = call(&p, ext_step("direct-model", "hi", "e1", None))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert_eq!(st["env"]["BP_FAKE_ENV"], "account-b");

    let mut reg = ProviderRegistry::new("demo", Arc::new(Probe::default()));
    reg.insert(
        "cc-a",
        Arc::new(fake_with_env("cc-a", &[("BP_FAKE_FAIL", "usage_limit")])),
    )
    .unwrap();
    reg.insert(
        "cc-b",
        Arc::new(fake_with_env("cc-b", &[("BP_FAKE_ENV", "b")])),
    )
    .unwrap();
    let limit = "extension usage limit reached: five_hour, resets 2026-10-19T18:00:00Z";
    let err = reg
        .generate(
            ext_step("cc-a/direct-model", "hi", "e1", None),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(ProviderError::of(&err).unwrap().message, limit);
    reg.set_model_fallbacks("cc-a/direct-model".into(), vec!["cc-b/direct-model".into()])
        .unwrap();
    let resp = reg
        .generate(
            ext_step("cc-a/direct-model", "hi", "e2", None),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let st = resp.provider_state.as_ref().unwrap();
    assert!(
        resp.text == "ok"
            && st["_bubblepaw_selected_model"] == "cc-b/direct-model"
            && st["_bubblepaw_fallback_from"] == json!(["cc-a/direct-model"])
    );

    let priced = |row: &bubblepaw_core::RequestUsage| {
        let at = bubblepaw_runner::pricing::instant(&row.created_at);
        bubblepaw_runner::pricing::PriceTable::shared()
            .usage_cost(&row.model, &row.usage, at)
            .is_some()
    };
    for (env, exp_model, exp_priced) in [
        (
            &[("BP_FAKE_REPORTED_MODEL", "claude-haiku-5-5")][..],
            "claude-haiku-5-5",
            true,
        ),
        (&[], "haiku", false),
    ] {
        let prov = fake_with_env("claude-code", env);
        let fut = call(&prov, ext_step("haiku", "hi", "e1", None));
        let (res, rows) = bubblepaw_core::capture_request_usage(
            "s",
            Some("r"),
            bubblepaw_core::RequestKind::Main,
            fut,
        )
        .await;
        res.unwrap();
        assert!(rows[0].model == exp_model && !rows[0].failed && priced(&rows[0]) == exp_priced);
    }
}

#[tokio::test]
async fn registry_routes_by_prefix_and_resets_the_cursor_on_switch() {
    let (codex, other) = (Arc::new(Probe::default()), Arc::new(Probe::default()));
    let mut reg = ProviderRegistry::new("codex", codex.clone());
    reg.insert("other", other.clone()).unwrap();
    assert!(reg.insert("other", other.clone()).is_err());
    let (noop, token): (StreamCallback, _) = (Arc::new(|_| {}), CancellationToken::new());
    for m in ["gpt-x", "vendor/gpt-x", "codex/gpt-y"] {
        reg.generate(step(m, "s", "e1", None), noop.clone(), token.clone())
            .await
            .unwrap();
    }
    let models: Vec<_> = codex
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.model.clone())
        .collect();
    assert!(
        models == ["gpt-x", "vendor/gpt-x", "gpt-y"] && codex.closed.lock().unwrap().is_empty()
    );

    reg.generate(
        step("other/m1", "s", "e1", Some("x")),
        noop.clone(),
        token.clone(),
    )
    .await
    .unwrap();
    reg.generate(step("other/m1", "s", "e1", None), noop, token)
        .await
        .unwrap();
    assert_eq!(*codex.closed.lock().unwrap(), ["s"]);
    let reqs = other.requests.lock().unwrap();
    assert!(
        reqs[0].model == "m1"
            && reqs[0].history.epoch != "e1"
            && reqs[0].history.rewritten_from.is_none()
    );
    assert_eq!(reqs[1].history.epoch, reqs[0].history.epoch);
}
