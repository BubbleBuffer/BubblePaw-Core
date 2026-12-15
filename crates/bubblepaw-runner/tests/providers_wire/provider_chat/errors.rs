use super::*;

#[tokio::test]
async fn malformed_calls_are_metered_and_never_executed_by_the_host() {
    for (calls, structural_error) in [
        (
            json!([wire_call("a", "read", "{}"), wire_call("a", "read", "{}")]),
            "duplicate tool call id",
        ),
        (json!([wire_call("", "read", "{}")]), "tool call lacks id"),
        (json!("not an array"), "tool_calls must be an array"),
    ] {
        let malformed = reply(
            json!({"content":"must not publish","tool_calls":calls}),
            "tool_calls",
        );
        let (base, requests, server) = serve(vec![malformed.clone(), malformed]).await;
        let provider = chat(base);
        let error = provider
            .generate(
                tool_request(),
                Arc::new(|_| panic!("malformed reply text published")),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains(structural_error), "{error}");
        assert_eq!(
            ProviderError::of(&error).unwrap().kind,
            ProviderErrorKind::Fatal
        );
        assert_eq!(decision_error_usage(&error).unwrap().input_tokens, 10);
        let tools = Arc::new(CountingTools::default());
        let mut registry = ToolRegistry::new();
        registry.register(tools.clone()).unwrap();
        let fixture =
            worker_jobs::Fixture::new(Arc::new(provider), registry, &tool_request().model);
        let run = fixture.run("Read a file.").await;
        assert_eq!(run.status, "failed");
        assert_eq!(
            run.usage
                .as_ref()
                .map(|u| (u.input_tokens, u.output_tokens)),
            Some((10, 5)),
            "run={run:?}; requests={}",
            requests.lock().unwrap().len()
        );
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        assert_eq!(requests.lock().unwrap().len(), 2);
        server.abort();
    }
    for (call, diagnostics) in [
        (
            wire_call("a", "read", "{bad"),
            &["not valid JSON", "line 1 column 2"][..],
        ),
        (
            wire_call("a", "read", "[]"),
            &["expected a JSON object"][..],
        ),
        (
            wire_call("a", "read", "{}"),
            &["Expected parameters: path", "Required: path"][..],
        ),
        (
            wire_call("a", "raed", "{}"),
            &["Unknown tool", "Closest available tools: read"][..],
        ),
    ] {
        malformed::assert_call_recovery(call, diagnostics, false).await;
    }
    malformed::assert_call_recovery(
        wire_call("a", "read", r#"{"path":"README.md"}"#),
        &["was not declared for this request"],
        true,
    )
    .await;
}

#[tokio::test]
async fn native_error_finish_is_fatal_metered_and_never_an_empty_success() {
    for streamed in [true, false] {
        for text in ["", "partial visible text"] {
            let usage = json!({"prompt_tokens":0,"completion_tokens":0,"total_tokens":0});
            let terminal = json!({"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error","native_finish_reason":"MALFORMED_FUNCTION_CALL"}],"usage":usage});
            let response = if streamed {
                let mut events = Vec::new();
                if !text.is_empty() {
                    events.push(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}));
                }
                events.push(terminal);
                sse(&events)
            } else {
                (StatusCode::OK, "application/json", json!({"choices":[{"index":0,"message":{"content":text},"finish_reason":"error","native_finish_reason":"MALFORMED_FUNCTION_CALL"}],"usage":usage}).to_string())
            };
            let (base, requests, server) = serve(vec![response.clone(), response]).await;
            let provider = chat(base);
            let published = Arc::new(Mutex::new(String::new()));
            let error = send_with(&provider, request(), &published)
                .await
                .unwrap_err();
            let classified = ProviderError::of(&error).unwrap();
            assert_eq!(classified.kind, ProviderErrorKind::Fatal);
            assert_eq!(classified.published, streamed && !text.is_empty());
            assert!(!bubblepaw_core::provider_error_retryable(&error));
            assert_eq!(
                classified.usage.as_ref(),
                Some(&bubblepaw_core::Usage::default())
            );
            assert_eq!(decision_error_usage(&error).unwrap().input_tokens, 0);
            assert_eq!(
                error.to_string(),
                "Chat completions response ended with error (MALFORMED_FUNCTION_CALL)"
            );
            assert_eq!(*published.lock().unwrap(), if streamed { text } else { "" });

            let fixture = worker_jobs::Fixture::new(
                Arc::new(provider),
                ToolRegistry::new(),
                &request().model,
            );
            let run = fixture.run("Answer.").await;
            assert_eq!(run.status, "failed");
            assert_eq!(run.usage, Some(bubblepaw_core::Usage::default()));
            assert!(run.error.unwrap().contains("MALFORMED_FUNCTION_CALL"));
            assert_eq!(requests.lock().unwrap().len(), 2);
            server.abort();
        }
    }
}

#[tokio::test]
async fn http_and_stream_errors_are_typed_redacted_and_keep_rate_limit_metadata() {
    for (status, payload, expected) in [
        (
            401,
            json!({"error":{"message":"private credentials"}}),
            ProviderErrorKind::Auth,
        ),
        (
            403,
            json!({"error":{"message":"private credentials"}}),
            ProviderErrorKind::Auth,
        ),
        (
            400,
            json!({"error":{"code":"context_length_exceeded","message":"private prompt"}}),
            ProviderErrorKind::Context,
        ),
        (
            400,
            json!({"error":{"message":"maximum context length exceeded private prompt"}}),
            ProviderErrorKind::Context,
        ),
        (
            503,
            json!({"error":{"message":"private prompt"}}),
            ProviderErrorKind::Transient,
        ),
        (
            400,
            json!({"error":{"message":"private invalid request"}}),
            ProviderErrorKind::Fatal,
        ),
        (
            429,
            json!({"error":{"message":"private quota"}}),
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
    ] {
        let (base, requests, server) = serve(vec![(
            StatusCode::from_u16(status).unwrap(),
            "application/json",
            payload.to_string(),
        )])
        .await;
        let before = chrono::Utc::now();
        let error = send(&chat(base), request()).await.unwrap_err();
        let after = chrono::Utc::now();
        let kind = &ProviderError::of(&error).unwrap().kind;
        if status == 429 {
            let ProviderErrorKind::RateLimit {
                resets_at: Some(reset),
            } = kind
            else {
                panic!("missing reset {kind:?}");
            };
            let reset = chrono::DateTime::parse_from_rfc3339(reset).unwrap();
            assert!(
                reset >= before + chrono::Duration::seconds(3)
                    && reset <= after + chrono::Duration::seconds(3)
            );
            let delay = provider_retry_after(&error).unwrap();
            assert!(delay > Duration::from_secs(2) && delay <= Duration::from_secs(3));
        } else {
            assert_eq!(*kind, expected);
        }
        let diagnostic = error.to_string();
        assert!(diagnostic.starts_with(&format!("Chat completions HTTP {status}: ")));
        assert!(diagnostic.contains(payload["error"]["message"].as_str().unwrap()));
        assert_eq!(requests.lock().unwrap().len(), 1);
        server.abort();
    }

    for (kind, expected) in [
        ("authentication_error", ProviderErrorKind::Auth),
        (
            "rate_limit_error",
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
        ("context_length_exceeded", ProviderErrorKind::Context),
        ("server_error", ProviderErrorKind::Transient),
    ] {
        let (base, _, server) = serve(vec![sse(&[
            json!({"error":{"type":kind,"message":"private diagnostic"}}),
        ])])
        .await;
        let error = send(&chat(base), request()).await.unwrap_err();
        let typed = ProviderError::of(&error).unwrap();
        assert_eq!((&typed.kind, typed.published), (&expected, false));
        assert_eq!(
            error.to_string(),
            "Chat completions stream reported an error"
        );
        server.abort();
    }
}

#[tokio::test]
async fn worker_preserves_safe_request_retries_but_never_replays_published_streams() {
    let error = json!({"error":{"type":"server_error","message":"private server diagnostic"}});
    for (published, replies) in [
        (
            false,
            vec![
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "application/json",
                    "private".into(),
                ),
                sse(std::slice::from_ref(&error)),
                reply(json!({"content":"recovered"}), "stop"),
            ],
        ),
        (
            true,
            vec![sse(&[
                json!({"choices":[{"delta":{"content":"published"}}]}),
                error,
            ])],
        ),
    ] {
        let (base, requests, server) = serve(replies).await;
        let registry =
            ProviderRegistry::new("chat", Arc::new(chat(base))).with_retry_policy(RetryPolicy {
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
                ..RetryPolicy::default()
            });
        let run =
            worker_jobs::Fixture::new(Arc::new(registry), ToolRegistry::new(), &request().model)
                .run("Hello")
                .await;
        if published {
            assert_eq!(
                (run.status.as_str(), requests.lock().unwrap().len()),
                ("failed", 1)
            );
        } else {
            assert_eq!(
                (run.text.as_deref(), requests.lock().unwrap().len()),
                (Some("recovered"), 3)
            );
            assert_eq!(body(&requests, 0), body(&requests, 1));
            assert_eq!(body(&requests, 1), body(&requests, 2));
        }
        server.abort();
    }
}

#[tokio::test]
async fn chat_failure_keeps_publication_across_continuation_rounds() {
    for continued in [false, true] {
        let replies = if continued {
            vec![
                reply(json!({"content":"published"}), "length"),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "application/json",
                    "private".into(),
                ),
            ]
        } else {
            vec![sse(&[
                json!({"choices":[{"delta":{"content":"published"}}]}),
                json!({"error":{"type":"server_error"}}),
            ])]
        };
        let (base, requests, server) = serve(replies.clone()).await;
        let published = Arc::new(Mutex::new(String::new()));
        let error = send_with(&chat(base), request(), &published)
            .await
            .unwrap_err()
            .context("host context");
        assert_eq!(*published.lock().unwrap(), "published");
        assert!(
            ProviderError::of(&error).unwrap().published
                && !bubblepaw_core::provider_error_retryable(&error)
        );
        if continued {
            assert_eq!(
                ProviderError::of(&error).unwrap().kind,
                ProviderErrorKind::Transient
            );
            assert!(provider_retry_after(&error).is_some());
        }
        assert_eq!(
            requests.lock().unwrap().len(),
            if continued { 2 } else { 1 }
        );
        server.abort();

        let (base, requests, server) = serve(replies).await;
        let run =
            worker_jobs::Fixture::new(Arc::new(chat(base)), ToolRegistry::new(), &request().model)
                .run("Hello")
                .await;
        assert_eq!(
            (run.status.as_str(), requests.lock().unwrap().len()),
            ("failed", if continued { 2 } else { 1 })
        );
        server.abort();
    }
}

#[tokio::test]
async fn invalid_history_credentials_urls_and_connection_errors_fail_safely() {
    let (base, requests, server) = capture_server().await;
    let mut history = request();
    history
        .messages
        .push(message(Role::Tool, "orphaned result"));
    let error = send(&chat(base), history).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert!(error.to_string().contains("tool_call_id") && requests.lock().unwrap().is_empty());
    server.abort();

    for key in ["", "   ", "bad\nheader", "bad\rheader"] {
        assert!(ChatCompletionsProvider::api_key(key, "https://example.com/v1").is_err());
    }
    for base in [
        "file:///private",
        "http://user:password@example.com",
        "https://example.com/v1?token=private",
        "https://example.com/v1#fragment",
    ] {
        assert!(
            ChatCompletionsProvider::api_key("key", base).is_err(),
            "{base}"
        );
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = send(&chat(dead), request()).await.unwrap_err();
    assert_eq!(
        ProviderError::of(&error).unwrap().kind,
        ProviderErrorKind::Transient
    );
    assert_eq!(error.to_string(), "Chat completions transport failed");
}
