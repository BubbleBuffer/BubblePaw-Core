use super::*;

#[tokio::test]
async fn extension_errors_hide_raw_text_stderr_and_redact_secrets() {
    let p = fake();
    for (cmd, expected) in [
        (
            "raw-error auth|RAW_RPC_ERROR_SENTINEL",
            "extension authentication failed",
        ),
        (
            "option-error output_schema|RAW_RPC_ERROR_SENTINEL",
            "extension rejected output_schema",
        ),
        ("raw-error transient|cancelled", "cancelled"),
        ("stderr-exit RAW_STDERR_SENTINEL", "extension fake exited"),
        ("invalid-step", "extension fake sent an invalid step result"),
    ] {
        let err = call_err(&p, ext_step("direct-model", cmd, "e1", None)).await;
        assert_eq!(ProviderError::of(&err).unwrap().message, expected);
        let full = format!("{err:#}");
        assert!(
            !full.contains("RAW_RPC_ERROR_SENTINEL")
                && !full.contains("RAW_STDERR_SENTINEL")
                && !full.contains("RAW_INVALID_STEP_SENTINEL")
        );
    }

    let fp = fake_with_env("fake", &[("FAKE_API_TOKEN", "configured-secret-value")]);
    let cmd = "raw-error fatal|Bad --foo configured-secret-value Bearer bearer-secret ANTHROPIC_API_KEY=env-secret";
    let err = call_err(&fp, ext_step("direct-model", cmd, "e1", None)).await;
    let typed = ProviderError::of(&err).unwrap();
    assert_eq!(typed.kind, ProviderErrorKind::Fatal);
    assert_eq!(
        typed.message,
        "extension request failed: Bad --foo [redacted] Bearer [redacted] ANTHROPIC_API_KEY=[redacted]"
    );
    let cmd =
        "raw-error transient|no consistent fork cut: a user turn is missing Bearer bearer-secret";
    let err = call_err(&fp, ext_step("direct-model", cmd, "e1", None)).await;
    let typed = ProviderError::of(&err).unwrap();
    assert_eq!(typed.kind, ProviderErrorKind::Transient);
    assert_eq!(
        typed.message,
        "extension request failed transiently: no consistent fork cut: a user turn is missing Bearer [redacted]"
    );
    let empty = call_err(
        &fp,
        ext_step("direct-model", "raw-error fatal|", "e1", None),
    )
    .await;
    assert_eq!(
        ProviderError::of(&empty).unwrap().message,
        "extension request failed"
    );
}

#[tokio::test]
async fn extension_invalid_tool_args_and_submission_guards() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("rejected.db"))?;
    let sid = store.create_session("rejected")?.id;
    let inv = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountedEcho(inv.clone())))?;
    let h = Harness::new(
        store.clone(),
        Arc::new(fake()),
        tools,
        HarnessConfig {
            model: "direct-model".into(),
            ..Default::default()
        },
    );
    let run = h
        .prompt(&sid, "bad-call schema", RunOptions::default())
        .await?;
    assert_eq!(
        (run.status.as_str(), inv.load(Ordering::SeqCst)),
        ("completed", 0)
    );
    assert!(store.pending_effects(&sid)?.is_empty());
    let db = rusqlite::Connection::open(store.chat_path(&sid)?.unwrap())?;
    let effects: i64 = db.query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))?;
    assert_eq!(effects, 0);
    let usage = run.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (10, 4));
    let rows = store.request_usage()?;
    let billed = rows
        .iter()
        .fold(bubblepaw_core::Usage::default(), |mut a, r| {
            a.add(&r.usage);
            a
        });
    assert_eq!((rows.len(), billed), (2, usage));
    let msgs = store.messages(&sid)?;
    let tc = &msgs
        .iter()
        .find(|m| !m.tool_calls.is_empty())
        .unwrap()
        .tool_calls[0];
    let rej = msgs.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(
        tc.id == "bad-extension-call"
            && rej.tool_call_id.as_deref() == Some("bad-extension-call")
            && rej.is_error
    );
    let evs = h.events_after(0, Some(&sid), 100)?;
    assert!(
        evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolStarted { call } if call.id == "bad-extension-call")).count() == 1
            && evs.iter().filter(|e| matches!(&e.kind, EventKind::ToolFinished { call_id, result, .. } if call_id == "bad-extension-call" && result.is_error)).count() == 1
    );
    let sid = store.create_session("unreadable")?.id;
    h.prompt(&sid, r#"bad-call {"value":"#, RunOptions::default())
        .await?;
    let msgs = store.messages(&sid)?;
    let rej = msgs.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(
        rej.is_error && rej.text().contains("cut off") && rej.text().contains("9 characters"),
        "{}",
        rej.text()
    );
    assert_eq!(inv.load(Ordering::SeqCst), 0);

    let mut bad = ext_step("direct-model", "call unknown", "e1", None);
    bad.tools.clear();
    let err = call_err(&fake(), bad).await;
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.kind == ProviderErrorKind::Fatal
            && typed.message.contains("unavailable tool")
            && typed.usage.as_ref().unwrap().input_tokens == 5
    );

    let pu = fake_with_capabilities(None);
    let mut r = ext_step("direct-model", "hello", "e1", None);
    r.reasoning_effort = Some(ReasoningEffort::High);
    let err = call_err(&pu, r).await;
    let typed = ProviderError::of(&err).unwrap();
    assert!(
        typed.kind == ProviderErrorKind::Fatal
            && typed.message == "extension fake does not support reasoning_effort"
    );
    assert_eq!(
        call(&pu, ext_step("direct-model", "hello", "e1", None))
            .await?
            .provider_state
            .unwrap()["step_count"],
        1
    );
    Ok(())
}
