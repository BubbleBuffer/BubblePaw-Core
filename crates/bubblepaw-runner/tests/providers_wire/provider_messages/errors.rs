use super::*;

#[tokio::test]
async fn errors_redaction_streams_continuation_and_malformed_calls() {
    let bounded = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "thinking block required; echoed synthetic-key and Bearer synthetic-auth",
            "details": {"field": "messages.1.content.0", "api_key": "nested-secret"},
            "padding": "é".repeat(5000)
        }
    });
    let (base, fixture, server) = serve(vec![json_reply(StatusCode::BAD_REQUEST, bounded)]).await;
    let diag = send(&api(base), request()).await.unwrap_err().to_string();
    assert!(diag.starts_with("Messages HTTP 400: type=invalid_request_error"));
    assert!(diag.contains("body=") && diag.contains("messages.1.content.0"));
    assert!(diag.len() <= 4096 && diag.ends_with("[truncated]"));
    assert!(
        ["synthetic-key", "synthetic-auth", "nested-secret"]
            .iter()
            .all(|s| !diag.contains(s))
    );
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    server.abort();

    for (status, body, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            json!({"error":{"message":"rej","api_key":"synthetic-key"}}),
            ProviderErrorKind::Auth,
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"rej","api_key":"synthetic-key"}}),
            ProviderErrorKind::Auth,
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"prompt is too long"}}),
            ProviderErrorKind::Context,
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"rej","api_key":"synthetic-key"}}),
            ProviderErrorKind::Fatal,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":{"message":"rej","api_key":"synthetic-key"}}),
            ProviderErrorKind::Transient,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({}),
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
    ] {
        let (base, fix, srv) = serve(vec![json_reply(status, body)]).await;
        let err = send(&api(base), request()).await.unwrap_err();
        let kind = &ProviderError::of(&err).unwrap().kind;
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(matches!(
                kind,
                ProviderErrorKind::RateLimit { resets_at: Some(_) }
            ));
            let d = provider_retry_after(&err).unwrap();
            assert!(d > Duration::ZERO && d <= Duration::from_secs(3));
        } else {
            assert_eq!(*kind, expected);
        }
        assert!(!err.to_string().contains("synthetic-key"));
        assert_eq!(fix.requests.lock().unwrap().len(), 1);
        srv.abort();
    }

    let (base, _, srv) = serve(vec![json_reply(
        StatusCode::OK,
        payload(json!([]), "refusal"),
    )])
    .await;
    let out = Arc::new(Mutex::new(String::new()));
    let err = send_with(&api(base), request(), &out).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&err).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 60);
    assert!(out.lock().unwrap().is_empty());
    srv.abort();

    for (etype, msg, expected) in [
        (
            "authentication_error",
            "private-body",
            ProviderErrorKind::Auth,
        ),
        ("permission_error", "private-body", ProviderErrorKind::Auth),
        (
            "rate_limit_error",
            "private-body",
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
        ("api_error", "private-body", ProviderErrorKind::Transient),
        (
            "timeout_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "overloaded_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "conflict_error",
            "private-body",
            ProviderErrorKind::Transient,
        ),
        (
            "invalid_request_error",
            "prompt is too long",
            ProviderErrorKind::Context,
        ),
        (
            "invalid_request_error",
            "private-body",
            ProviderErrorKind::Fatal,
        ),
        ("unknown_error", "private-body", ProviderErrorKind::Fatal),
    ] {
        for published in [false, true] {
            let mut events =
                vec![json!({"type":"message_start","message":{"usage":{"input_tokens":1}}})];
            if published {
                events.extend([
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Partial"}}),
                    json!({"type":"content_block_stop","index":0}),
                ]);
            }
            events.push(json!({"type":"error","error":{"type":etype,"message":msg}}));
            let (base, fix, srv) = serve(vec![sse_reply(&events)]).await;
            let err = send(&api(base), request()).await.unwrap_err();
            let typed = ProviderError::of(&err).unwrap();
            let retryable = !published
                && matches!(
                    expected,
                    ProviderErrorKind::Transient | ProviderErrorKind::RateLimit { .. }
                );
            assert_eq!(
                (
                    &typed.kind,
                    typed.published,
                    typed.retryable(),
                    provider_error_retryable(&err)
                ),
                (&expected, published, retryable, retryable)
            );
            assert!(!err.to_string().contains(msg) && !err.to_string().contains("synthetic-key"));
            assert_eq!(fix.requests.lock().unwrap().len(), 1);
            srv.abort();
        }
    }

    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::OK,
    ] {
        let second = if status == StatusCode::OK {
            payload(
                json!([{"type":"tool_use","id":"","name":"read","input":{}}]),
                "tool_use",
            )
        } else {
            json!({"error":{"message":"cont unavailable","api_key":"SERVER_SECRET_SENTINEL","key_echo":"synthetic"}})
        };
        let first = json_reply(
            StatusCode::OK,
            payload(json!([{"type":"text","text":"Part "}]), "max_tokens"),
        );
        let (base, fix, srv) = serve(vec![first, json_reply(status, second)]).await;
        let text = Arc::new(Mutex::new(String::new()));
        let err = send_with(
            &MessagesProvider::api_key("synthetic", base).unwrap(),
            request(),
            &text,
        )
        .await
        .unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert!(typed.published && !typed.retryable() && !provider_error_retryable(&err));
        assert_eq!(
            (
                text.lock().unwrap().as_str(),
                fix.requests.lock().unwrap().len()
            ),
            ("Part ", 2)
        );
        assert!(!format!("{err:?}").contains("SERVER_SECRET_SENTINEL"));
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(provider_retry_after(&err).is_some());
        }
        if status != StatusCode::OK {
            assert!(!err.to_string().contains("synthetic"));
        } else {
            assert_eq!(typed.kind, ProviderErrorKind::Fatal);
            assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 60);
        }
        srv.abort();
    }

    let dup = json!([{"type":"tool_use","id":"a","name":"read","input":{}},{"type":"tool_use","id":"a","name":"read","input":{}}]);
    let (base, _, srv) = serve(vec![json_reply(StatusCode::OK, payload(dup, "tool_use"))]).await;
    let err = api(base)
        .generate(
            request(),
            Arc::new(|_| panic!("published")),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 60);
    srv.abort();

    for (input, name, diag) in [
        (json!("bad"), "read", "not valid JSON"),
        (json!([]), "read", "expected a JSON object"),
        (json!({}), "raed", "Closest available tools: read"),
    ] {
        let (base, mock, srv) = serve(vec![
            json_reply(
                StatusCode::OK,
                payload(
                    json!([{"type":"tool_use","id":"a","name":name,"input":input}]),
                    "tool_use",
                ),
            ),
            json_reply(
                StatusCode::OK,
                payload(json!([{"type":"text","text":"Done."}]), "end_turn"),
            ),
        ])
        .await;
        let tools = Arc::new(CountingTools::default());
        let mut reg = ToolRegistry::new();
        reg.register(tools.clone()).unwrap();
        let run = worker_jobs::Fixture::new(Arc::new(api(base)), reg, &request().model)
            .run("Read.")
            .await;
        assert_eq!(
            (run.status.as_str(), tools.0.load(Ordering::SeqCst)),
            ("completed", 0)
        );
        assert!(
            mock.requests.lock().unwrap()[1]
                .1
                .to_string()
                .contains(diag)
        );
        srv.abort();
    }
}

#[tokio::test]
async fn a_complete_call_that_ends_with_end_turn_is_run() {
    let call = json!([{"type":"tool_use","id":"a","name":"read","input":{"path":"a"}}]);
    let (base, _, srv) = serve(vec![json_reply(StatusCode::OK, payload(call, "end_turn"))]).await;
    let reply = send(&api(base), request()).await.unwrap();
    assert_eq!(reply.tool_calls.len(), 1);
    assert_eq!(reply.stop_reason, Some(bubblepaw_core::StopReason::ToolUse));
    srv.abort();
}
