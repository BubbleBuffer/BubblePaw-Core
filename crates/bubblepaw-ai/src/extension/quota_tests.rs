use super::*;

#[test]
fn extension_quota_events_and_terminal_billing_signals_survive_errors() {
    let error = decode_step_result(
        json!({"text":"hello","tool_calls":[],"usage":{"input_tokens":"invalid private detail"},"quota_events":[{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.72}]}),
        "claude-work",
        "work",
    )
    .unwrap_err();
    let typed = ProviderError::of(&error).unwrap();
    assert_eq!(typed.kind, ProviderErrorKind::Fatal);
    assert_eq!(typed.quota.len(), 1);
    assert_eq!(
        (
            typed.quota[0].provider.as_str(),
            typed.quota[0].account.as_str(),
            typed.quota[0].used_percent
        ),
        ("claude-work", "work", 72.0)
    );
    assert!(!typed.message.contains("private detail"));

    let rpc = rpc_error(
        &json!({"message":"raw SDK text must not survive","data":{"kind":"rate_limit","resets_at":"2026-10-21T00:00:00Z","limit_type":"seven_day","quota_events":[{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.72},{"status":"rejected","rateLimitType":"seven_day","resetsAt":1792540800}]}}),
        &[],
    );
    assert_eq!(rpc.quota.len(), 2);
    assert_eq!(rpc.quota[0].used_percent, 72.0);
    assert_eq!(
        (rpc.quota[1].used_percent, &rpc.quota[1].source),
        (100.0, &crate::QuotaSource::Rejection)
    );
    assert!(!rpc.message.contains("raw SDK"));

    let terminal = rpc_error(
        &json!({"message":"private SDK diagnostic","data":{"kind":"fatal","terminal_quota":true}}),
        &[],
    );
    assert!(crate::adapter::is_terminal_quota_error(&terminal));
    assert!(!terminal.retryable());
}
