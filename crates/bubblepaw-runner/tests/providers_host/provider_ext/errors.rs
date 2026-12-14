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
        let err = call(&p, ext_step("direct-model", cmd, "e1", None))
            .await
            .unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert_eq!(typed.message, expected);
        let full = format!("{err:#}");
        assert!(!full.contains("RAW_RPC_ERROR_SENTINEL"));
        assert!(!full.contains("RAW_STDERR_SENTINEL"));
        assert!(!full.contains("RAW_INVALID_STEP_SENTINEL"));
    }

    let fp = fake_with_env("fake", &[("FAKE_API_TOKEN", "configured-secret-value")]);
    let cmd = "raw-error fatal|Bad --foo configured-secret-value Bearer bearer-secret ANTHROPIC_API_KEY=env-secret";
    let err = call(&fp, ext_step("direct-model", cmd, "e1", None))
        .await
        .unwrap_err();
    let typed = ProviderError::of(&err).unwrap();
    assert_eq!(typed.kind, ProviderErrorKind::Fatal);
    assert_eq!(
        typed.message,
        "extension request failed: Bad --foo [redacted] Bearer [redacted] ANTHROPIC_API_KEY=[redacted]"
    );
    let empty = call(
        &fp,
        ext_step("direct-model", "raw-error fatal|", "e1", None),
    )
    .await
    .unwrap_err();
    assert_eq!(
        ProviderError::of(&empty).unwrap().message,
        "extension request failed"
    );
}
