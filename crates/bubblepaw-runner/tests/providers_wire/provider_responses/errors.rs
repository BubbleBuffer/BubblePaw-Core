use super::*;

#[tokio::test]
async fn errors_sse_failures_redaction_and_malformed_calls() {
    let valid = json!({"type":"function_call","call_id":"call-1","name":"workspace_read","arguments":"{\"path\":\"README.md\"}"});
    for malformed in [
        json!({"type":"function_call","call_id":"call-2","name":"workspace_read"}),
        json!({"type":"function_call","call_id":"call-2","name":"workspace_read","arguments":42}),
        valid.clone(),
        json!({"type":"function_call","call_id":"","name":"workspace_read","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call-2","name":"","arguments":"{}"}),
    ] {
        let output = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"No."}]}, valid.clone(), malformed]);
        let mut events: Vec<Value> = output
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, item)| json!({"type":"response.output_item.done","output_index":i,"item":item}))
            .collect();
        events.push(json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":12,"output_tokens":4}}}));
        let body = sse_data(&events);
        let (base, srv) = serve(Router::new().route(
            "/responses",
            post(move || {
                let body = body.clone();
                async move { ([("content-type", "text/event-stream")], body) }
            }),
        ))
        .await;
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
        assert_eq!(decision_error_usage(&err).unwrap().input_tokens, 12);
        srv.abort();
    }

    for (args, name, diag) in [
        ("{bad-json", "workspace_read", "not valid JSON"),
        ("true", "workspace_read", "expected a JSON object"),
        ("[]", "workspace_read", "expected a JSON object"),
        ("null", "workspace_read", "expected a JSON object"),
        (
            "{}",
            "workspace_reed",
            "Closest available tools: workspace_read",
        ),
    ] {
        let bad = sse_data(&[
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"call-2","name":name,"arguments":args}]}}),
        ]);
        let ok = sse_data(&[
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}]}}),
        ]);
        let replies = Arc::new(Mutex::new(vec![ok, bad]));
        let reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (r2, q2) = (replies.clone(), reqs.clone());
        let (base, srv) = serve(Router::new().route(
            "/responses",
            post(move |Json(b): Json<Value>| {
                let (r2, q2) = (r2.clone(), q2.clone());
                async move {
                    q2.lock().unwrap().push(b);
                    (
                        [("content-type", "text/event-stream")],
                        r2.lock().unwrap().pop().unwrap(),
                    )
                }
            }),
        ))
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
        assert!(reqs.lock().unwrap()[1]["input"].to_string().contains(diag));
        srv.abort();
    }

    for (status, body, expected) in [
        (StatusCode::UNAUTHORIZED, "", ProviderErrorKind::Auth),
        (StatusCode::FORBIDDEN, "", ProviderErrorKind::Auth),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "",
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
        (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"exceeds","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
            ProviderErrorKind::Context,
        ),
        (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_value","message":"bad; Bearer echoed-secret","api_key":"nested-secret"}}"#,
            ProviderErrorKind::Fatal,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "",
            ProviderErrorKind::Transient,
        ),
        (StatusCode::NOT_FOUND, "", ProviderErrorKind::Fatal),
    ] {
        let (base, srv) = serve(Router::new().route(
            "/responses",
            post(move || async move {
                if status == StatusCode::TOO_MANY_REQUESTS {
                    (status, [("retry-after", "120")], body).into_response()
                } else {
                    (status, [("content-type", "application/json")], body).into_response()
                }
            }),
        ))
        .await;
        let err = send(&api(base), request()).await.unwrap_err();
        let kind = &ProviderError::of(&err).unwrap().kind;
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(matches!(
                kind,
                ProviderErrorKind::RateLimit { resets_at: Some(_) }
            ));
        } else {
            assert_eq!(*kind, expected);
        }
        assert!(!format!("{err:#}").contains("echoed-secret"));
        assert!(!format!("{err:#}").contains("nested-secret"));
        srv.abort();
    }

    for etype in ["response.failed", "error"] {
        for (code, expected) in [
            ("server_error", ProviderErrorKind::Transient),
            (
                "rate_limit_exceeded",
                ProviderErrorKind::RateLimit { resets_at: None },
            ),
            ("context_length_exceeded", ProviderErrorKind::Context),
            ("invalid_prompt", ProviderErrorKind::Fatal),
        ] {
            for published in [false, true] {
                let err_obj = json!({"code": code, "message": "SERVER_SECRET_SENTINEL"});
                let ev = if etype == "response.failed" {
                    json!({"type": etype, "response": {"error": err_obj}})
                } else {
                    json!({"type": etype, "code": code, "message": "SERVER_SECRET_SENTINEL"})
                };
                let mut stream = if published {
                    sse_data(&[json!({"type":"response.output_text.delta","delta":"seen"})])
                } else {
                    String::new()
                };
                stream.push_str(&sse_data(&[ev]));
                let (base, srv) = serve(Router::new().route(
                    "/responses",
                    post(move || {
                        let stream = stream.clone();
                        async move { ([("content-type", "text/event-stream")], stream) }
                    }),
                ))
                .await;
                let text = Arc::new(Mutex::new(String::new()));
                let err = send_with(&api(base), request(), &text).await.unwrap_err();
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
                assert_eq!(
                    text.lock().unwrap().as_str(),
                    if published { "seen" } else { "" }
                );
                assert!(!format!("{err:?}").contains("SERVER_SECRET_SENTINEL"));
                srv.abort();
            }
        }
    }

    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::OK,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let (base, srv) = serve(Router::new().route(
            "/responses",
            post(move || {
                let c = c.clone();
                async move {
                    if c.fetch_add(1, Ordering::SeqCst) == 0 {
                        ([("content-type", "text/event-stream")], sse_data(&[json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"Part "}]}]}})])).into_response()
                    } else if status == StatusCode::OK {
                        ([("content-type", "text/event-stream")], sse_data(&[json!({"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"","name":"workspace_read","arguments":"{}"}],"usage":{"input_tokens":12,"output_tokens":4}}})])).into_response()
                    } else {
                        (status, [("retry-after", "3")], Json(json!({"error":{"message":"cont unavailable","api_key":"SERVER_SECRET_SENTINEL","key_echo":"synthetic"}}))).into_response()
                    }
                }
            }),
        ))
        .await;
        let text = Arc::new(Mutex::new(String::new()));
        let err = send_with(
            &ResponsesProvider::api_key("synthetic", base).unwrap(),
            request(),
            &text,
        )
        .await
        .unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert!(typed.published && !typed.retryable() && !provider_error_retryable(&err));
        assert_eq!(
            (text.lock().unwrap().as_str(), calls.load(Ordering::SeqCst)),
            ("Part ", 2)
        );
        assert!(!format!("{err:?}").contains("SERVER_SECRET_SENTINEL"));
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(provider_retry_after(&err).is_some_and(|d| d > Duration::ZERO));
        } else if status == StatusCode::OK {
            assert_eq!(
                (
                    typed.kind.clone(),
                    decision_error_usage(&err).unwrap().input_tokens
                ),
                (ProviderErrorKind::Fatal, 12)
            );
        } else {
            assert!(!err.to_string().contains("synthetic"));
        }
        srv.abort();
    }
}
