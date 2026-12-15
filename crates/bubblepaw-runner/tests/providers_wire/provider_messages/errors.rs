use super::*;

#[tokio::test]
async fn refusal_is_a_metered_fatal_error_without_retries() {
    let (base, fixture, server) =
        serve(vec![(StatusCode::OK, payload(json!([]), "refusal"))]).await;
    let output = Arc::new(Mutex::new(String::new()));
    let error = send_with(&api(base), request(), &output).await.unwrap_err();
    assert!(error.to_string().contains("refusal"));
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    let usage = decision_error_usage(&error).unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (60, 4));
    assert!(output.lock().unwrap().is_empty());
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn http_errors_are_bounded_redacted_and_typed_with_rate_limit_metadata() {
    let bounded = json!({"type":"error","error":{
        "type":"invalid_request_error",
        "message":"thinking block required; echoed synthetic-key and Bearer synthetic-auth",
        "details":{"field":"messages.1.content.0", "api_key":"nested-secret"},
        "padding":"é".repeat(5000)
    }});
    let (base, fixture, server) = serve(vec![(StatusCode::BAD_REQUEST, bounded)]).await;
    let error = send(&api(base), request()).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    let diagnostic = error.to_string();
    assert!(diagnostic.starts_with("Messages HTTP 400: type=invalid_request_error"));
    assert!(
        diagnostic.contains("thinking block required")
            && diagnostic.contains("body=")
            && diagnostic.contains("messages.1.content.0")
    );
    for secret in ["synthetic-key", "synthetic-auth", "nested-secret"] {
        assert!(!diagnostic.contains(secret), "{diagnostic}");
    }
    assert!(diagnostic.len() <= 4096 && diagnostic.ends_with("[truncated]"));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    server.abort();

    for (status, payload, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            json!({"error":{"message":"synthetic rejection","api_key":"synthetic-key"}}),
            ProviderErrorKind::Auth,
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"synthetic rejection","api_key":"synthetic-key"}}),
            ProviderErrorKind::Auth,
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"prompt is too long"}}),
            ProviderErrorKind::Context,
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"synthetic rejection","api_key":"synthetic-key"}}),
            ProviderErrorKind::Fatal,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":{"message":"synthetic rejection","api_key":"synthetic-key"}}),
            ProviderErrorKind::Transient,
        ),
    ] {
        let expected_message = payload["error"]["message"].as_str().unwrap().to_owned();
        let (base, fixture, server) = serve(vec![(status, payload)]).await;
        let error = send(&api(base), request()).await.unwrap_err();
        assert_eq!(ProviderError::of(&error).unwrap().kind, expected);
        assert!(error.to_string().contains(&expected_message));
        assert!(!error.to_string().contains("synthetic-key"));
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
        server.abort();
    }

    let (base, fixture, server) = serve(vec![(StatusCode::TOO_MANY_REQUESTS, json!({}))]).await;
    let before = chrono::Utc::now();
    let error = send(&api(base), request()).await.unwrap_err();
    let ProviderErrorKind::RateLimit {
        resets_at: Some(reset),
    } = &ProviderError::of(&error).unwrap().kind
    else {
        panic!("429 must retain its reset time");
    };
    let reset = chrono::DateTime::parse_from_rfc3339(reset).unwrap();
    assert!(
        reset >= before + chrono::Duration::seconds(3)
            && reset <= chrono::Utc::now() + chrono::Duration::seconds(3)
    );
    let delay = provider_retry_after(&error).expect("429 must retain Retry-After");
    assert!(delay > Duration::ZERO && delay <= Duration::from_secs(3));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn malformed_tool_calls_invalid_history_and_cancellation() {
    let duplicate = json!([{"type":"tool_use","id":"a","name":"read","input":{}},{"type":"tool_use","id":"a","name":"read","input":{}}]);
    let (base, _, server) = serve(vec![(StatusCode::OK, payload(duplicate, "tool_use"))]).await;
    let error = api(base)
        .generate(
            request(),
            Arc::new(|_| panic!("invalid response published text")),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert!(error.to_string().contains("duplicate tool_use id"));
    assert_eq!(decision_error_usage(&error).unwrap().input_tokens, 60);
    server.abort();
    malformed::assert_call_recovery().await;

    let (base, fixture, server) = serve(Vec::new()).await;
    let provider = api(base);
    let mut prefill = request();
    prefill
        .messages
        .push(fixture_message(Role::Assistant, "unfinished"));
    assert!(
        send(&provider, prefill)
            .await
            .unwrap_err()
            .to_string()
            .contains("prefill")
    );
    let mut missing_id = request();
    missing_id
        .messages
        .push(fixture_message(Role::Tool, "missing id"));
    assert!(
        send(&provider, missing_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("call_id")
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = provider
        .generate(request(), Arc::new(|_| {}), cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "cancelled");
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Transient
    );
    assert!(fixture.requests.lock().unwrap().is_empty());
    server.abort();
    assert!(MessagesProvider::api_key("", "http://localhost/v1").is_err());
    assert!(MessagesProvider::api_key("synthetic", "https://user:secret@localhost/v1").is_err());

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered2 = entered.clone();
    let app = Router::new().route(
        "/messages",
        post(move || {
            let entered = entered2.clone();
            async move {
                entered.notify_one();
                tokio::time::sleep(Duration::from_secs(20)).await;
                Json(payload(json!([{"type":"text","text":"late"}]), "end_turn"))
            }
        }),
    );
    let (base, server) = http_server::serve(app).await;
    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    let pending = tokio::spawn(async move {
        api(base)
            .generate(
                request(),
                Arc::new(|_| panic!("cancelled response published text")),
                token,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "cancelled");
    server.abort();
}
