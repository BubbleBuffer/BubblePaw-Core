use super::*;

#[tokio::test]
async fn errors_redaction_and_malformed_calls() {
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
            json!({"error":{"type":"invalid_request_error","code":"invalid_model","message":"bad; Bearer echoed-secret","api_key":"nested-secret"}}),
            ProviderErrorKind::Fatal,
        ),
        (
            503,
            json!({"error":{"message":"private prompt"}}),
            ProviderErrorKind::Transient,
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
        let err = send(&chat(base), request()).await.unwrap_err();
        let kind = &ProviderError::of(&err).unwrap().kind;
        if status == 429 {
            assert!(matches!(
                kind,
                ProviderErrorKind::RateLimit { resets_at: Some(_) }
            ));
            assert!(
                provider_retry_after(&err)
                    .is_some_and(|d| d > Duration::from_secs(2) && d <= Duration::from_secs(3))
            );
        } else {
            assert_eq!(*kind, expected);
        }
        let diag = err.to_string();
        assert!(diag.starts_with(&format!("Chat completions HTTP {status}: ")));
        assert!(!diag.contains("echoed-secret") && !diag.contains("nested-secret"));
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
        let (base, _, srv) = serve(vec![sse(&[
            json!({"error":{"type":kind,"message":"private diagnostic"}}),
        ])])
        .await;
        let err = send(&chat(base), request()).await.unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert_eq!(
            (&typed.kind, typed.published, err.to_string().as_str()),
            (
                &expected,
                false,
                "Chat completions stream reported an error"
            )
        );
        srv.abort();
    }

    for (streamed, text) in [(true, ""), (true, "partial"), (false, "")] {
        let term = json!({"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error","native_finish_reason":"MALFORMED_FUNCTION_CALL"}],"usage":{"prompt_tokens":0,"completion_tokens":0}});
        let rep = if streamed {
            let mut ev = Vec::new();
            if !text.is_empty() {
                ev.push(json!({"choices":[{"index":0,"delta":{"content":text}}]}));
            }
            ev.push(term);
            sse(&ev)
        } else {
            (StatusCode::OK, "application/json", json!({"choices":[{"index":0,"message":{"content":text},"finish_reason":"error","native_finish_reason":"MALFORMED_FUNCTION_CALL"}],"usage":{"prompt_tokens":0,"completion_tokens":0}}).to_string())
        };
        let (base, _, srv) = serve(vec![rep]).await;
        let out = Arc::new(Mutex::new(String::new()));
        let err = send_with(&chat(base), request(), &out).await.unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert_eq!(
            (&typed.kind, typed.published, provider_error_retryable(&err)),
            (
                &ProviderErrorKind::Fatal,
                streamed && !text.is_empty(),
                false
            )
        );
        assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 0);
        srv.abort();
    }

    let (base, requests, srv) = serve(vec![
        reply(json!({"content": "published"}), "length"),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json",
            "priv".into(),
        ),
    ])
    .await;
    let out = Arc::new(Mutex::new(String::new()));
    let err = send_with(&chat(base), request(), &out).await.unwrap_err();
    assert!(ProviderError::of(&err).unwrap().published && !provider_error_retryable(&err));
    assert_eq!(
        (out.lock().unwrap().as_str(), requests.lock().unwrap().len()),
        ("published", 2)
    );
    srv.abort();

    let mut orphaned = request();
    orphaned
        .messages
        .push(fixture_message(Role::Tool, "orphaned"));
    assert!(
        send(&chat("http://127.0.0.1:9"), orphaned)
            .await
            .unwrap_err()
            .to_string()
            .contains("tool_call_id")
    );

    let dup = reply(
        json!({"content":"no","tool_calls":[wire_call("a","read","{}"),wire_call("a","read","{}")]}),
        "tool_calls",
    );
    let (base, _, srv) = serve(vec![dup]).await;
    let err = chat(base)
        .generate(
            tool_request(),
            Arc::new(|_| panic!("published")),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        ProviderError::of(&err).unwrap().kind,
        ProviderErrorKind::Fatal
    );
    assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 10);
    srv.abort();

    let bad_stream = sse(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"read","arguments":"{bad"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4,"cache_creation_tokens":2},"completion_tokens_details":{"reasoning_tokens":1}}}),
    ]);
    let (base, reqs, srv) = serve(vec![
        bad_stream.clone(),
        bad_stream,
        reply(json!({"content": "Done."}), "stop"),
    ])
    .await;
    let provider = chat(base);
    let r = provider
        .generate(
            tool_request(),
            Arc::new(|_| panic!("no text")),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let u = r.usage.unwrap();
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_creation_tokens,
            u.reasoning_tokens
        ),
        (11, 3, 4, 2, Some(1))
    );
    let tools = Arc::new(CountingTools::default());
    let mut reg = ToolRegistry::new();
    reg.register(tools.clone()).unwrap();
    let run = worker_jobs::Fixture::new(Arc::new(provider), reg, &tool_request().model)
        .run("Read.")
        .await;
    assert_eq!(
        (run.status.as_str(), tools.0.load(Ordering::SeqCst)),
        ("completed", 0)
    );
    assert!(
        body(&reqs, 2)["messages"]
            .to_string()
            .contains("not valid JSON")
    );
    srv.abort();
}
