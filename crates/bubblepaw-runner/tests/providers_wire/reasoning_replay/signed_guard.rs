use super::*;

#[tokio::test]
async fn signed_messages_endpoint_guard() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let t = json!({"type":"thinking","thinking":"plan","signature":"sig"});
    let (b1, m1, s1) = start(vec![
        msg_reply(&t, "", true),
        msg_reply(&t, "ok", false),
        msg_reply(&t, "ok", false),
    ])
    .await;
    let (b2, m2, s2) = start(vec![]).await;
    let cfg = |base: &str| {
        format!(
            "[model]\nmain='fixture/signed'\nprovider='fixture'\n[providers.fixture]\nkind='anthropic-messages'\nbase_url='{base}'\nkey_env='BP_SIGNED_KEY'\n"
        )
    };
    let load = |p: &Path, txt: &str| {
        EffectiveConfig::load_with_file(
            LoadOptions {
                workspace: p.parent().unwrap().to_owned(),
                home: None,
                custom_file: Some(p.to_owned()),
                env: vec![("BP_SIGNED_KEY".into(), "synthetic".into())],
                cli: vec![],
            },
            p,
            txt,
        )
        .unwrap()
    };
    let live = LiveProviderConfig::new(load(&path, &cfg(&b1))).unwrap();
    let mut req0 = req("fixture/signed", vec![msg(Role::User, "task")]);
    req0.tools.push(ToolDefinition {
        name: "echo".into(),
        description: "f".into(),
        input_schema: json!({"type":"object"}),
        read_only: true,
        approval: Default::default(),
    });
    let r = live
        .generate(req0.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();
    let mut assistant = msg(Role::Assistant, &r.text);
    assistant.tool_calls = r.tool_calls;
    assistant.provider_state = r.provider_state;
    let mut res_msg = msg(Role::Tool, "ok");
    res_msg.tool_call_id = Some("call-1".into());
    let mut followup = req(
        "fixture/signed",
        vec![msg(Role::User, "task"), assistant, res_msg],
    );
    followup.tools = req0.tools;
    live.generate(followup.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();

    let mut legacy = followup.clone();
    legacy.messages[1]
        .provider_state
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("_bubblepaw_route_origin");
    let live = LiveProviderConfig::new(load(&path, &cfg(&b1))).unwrap();
    live.generate(legacy.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();
    {
        let raw = m1.raw.lock().unwrap();
        assert_eq!(raw[1], raw[2], "upgrade changed signed request bytes");
    }

    let mut foreign_model = legacy.clone();
    foreign_model.model = "fixture/other".into();
    let e = live
        .generate(foreign_model, noop(), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&e).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert!(e.to_string().contains("compatible replay state"));
    let mut foreign_kind = legacy;
    foreign_kind.messages[1].provider_state.as_mut().unwrap()[PROVIDER_STATE_ORIGIN_FIELD]["provider_kind"] =
        json!("chat-completions");
    assert_eq!(
        ProviderError::of(
            &live
                .generate(foreign_kind, noop(), CancellationToken::new())
                .await
                .unwrap_err()
        )
        .unwrap()
        .kind,
        ProviderErrorKind::Fatal
    );
    assert_eq!(m1.requests.lock().unwrap().len(), 3);

    std::fs::write(&path, cfg(&b2)).unwrap();
    live.reload().unwrap();
    let e = live
        .generate(followup, noop(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        ProviderError::of(&e).unwrap().kind == ProviderErrorKind::Fatal
            && m2.requests.lock().unwrap().is_empty()
    );
    s1.abort();
    s2.abort();
}
