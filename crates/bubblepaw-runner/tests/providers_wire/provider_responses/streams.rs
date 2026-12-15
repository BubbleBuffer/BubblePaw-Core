use super::*;

#[tokio::test]
async fn length_stop_drops_scalar_and_array_calls_before_continuing() {
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = observed.clone();
    let app = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let requests = requests.clone();
        async move {
            let first = { let mut r = requests.lock().unwrap(); r.push(body); r.len() == 1 };
            let response = if first {
                json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Part "}]},
                    {"type":"function_call","call_id":"scalar","name":"workspace_read","arguments":"true"},
                    {"type":"function_call","call_id":"array","name":"workspace_read","arguments":"[]"}
                ]})
            } else {
                json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done."}]}]})
            };
            let kind = if first { "response.incomplete" } else { "response.completed" };
            ([("content-type", "text/event-stream")], sse_data(&[json!({"type":kind,"response":response})]))
        }
    }));
    let (base, server) = serve(app).await;
    let response = send(&api(base), request()).await.unwrap();
    assert_eq!(response.text, "Part done.");
    assert!(response.tool_calls.is_empty());
    let requests = observed.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "function_call")
    );
    server.abort();
}

#[tokio::test]
async fn continuation_sums_reported_reasoning_usage_without_estimation() {
    for second_reasoning in [None, Some(0), Some(7)] {
        let observed = Arc::new(AtomicUsize::new(0));
        let counter = observed.clone();
        let app = Router::new().route("/responses", post(move || {
            let counter = counter.clone();
            async move {
                let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
                let mut usage = json!({"input_tokens":10,"output_tokens":15,"input_tokens_details":{"cached_tokens":3,"cache_creation_tokens":2}});
                if let Some(tokens) = if first { Some(5) } else { second_reasoning } {
                    usage["output_tokens_details"] = json!({"reasoning_tokens":tokens});
                }
                let mut response = json!({"output":[{"type":"message","content":[{"type":"output_text","text":if first {"Part "} else {"two."}}]}],"usage":usage});
                if first {
                    response["status"] = json!("incomplete");
                    response["incomplete_details"] = json!({"reason":"max_output_tokens"});
                }
                let event = json!({"type":if first {"response.incomplete"} else {"response.completed"},"response":response});
                ([("content-type", "text/event-stream")], format!("data: {event}\n\n"))
            }
        }));
        let (base, server) = serve(app).await;
        let response = send(&api(base), request()).await.unwrap();
        assert_eq!(
            (response.text.as_str(), observed.load(Ordering::SeqCst)),
            ("Part two.", 2)
        );
        let u = response.usage.unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.reasoning_tokens
            ),
            (20, 30, 6, 4, Some(5 + second_reasoning.unwrap_or(0)))
        );
        server.abort();
    }
}

#[tokio::test]
async fn published_stream_failure_and_cancellation_do_not_retry() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "text/event-stream")],
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"seen\"}\n\n",
                )
            }
        }),
    );
    let (base, server) = serve(app).await;
    let text = Arc::new(Mutex::new(String::new()));
    let error = send_with(&api(base), request(), &text).await.unwrap_err();
    assert!(error.to_string().contains("without response.completed"));
    assert_eq!(
        (text.lock().unwrap().as_str(), calls.load(Ordering::SeqCst)),
        ("seen", 1)
    );
    server.abort();

    let app = Router::new().route(
        "/responses",
        post(|| async {
            use futures_util::StreamExt;
            let chunks = futures_util::stream::once(async {
                Ok::<_, std::io::Error>(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"seen\"}\n\n",
                )
            });
            (
                [("content-type", "text/event-stream")],
                axum::body::Body::from_stream(chunks.chain(futures_util::stream::pending())),
            )
        }),
    );
    let (base, server) = serve(app).await;
    let provider = api(base);
    let cancellation = CancellationToken::new();
    let sink = cancellation.clone();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        provider.generate(request(), Arc::new(move |_| sink.cancel()), cancellation),
    )
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("cancelled"));

    let precancelled = CancellationToken::new();
    precancelled.cancel();
    let err = provider
        .generate(
            request(),
            Arc::new(|_| panic!("pre-cancelled output")),
            precancelled,
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "cancelled");
    server.abort();
}

#[tokio::test]
async fn failed_and_error_sse_events_are_typed_and_never_retried() {
    for event_type in ["response.failed", "error"] {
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
                let error = json!({"code":code,"message":"SERVER_SECRET_SENTINEL"});
                let event = if event_type == "response.failed" {
                    json!({"type":event_type,"response":{"error":error}})
                } else {
                    json!({"type":event_type,"code":code,"message":"SERVER_SECRET_SENTINEL"})
                };
                let prefix = if published {
                    format!(
                        "data: {}\n\n",
                        json!({"type":"response.output_text.delta","delta":"seen"})
                    )
                } else {
                    String::new()
                };
                let events = format!("{prefix}data: {event}\n\n");
                let count = Arc::new(AtomicUsize::new(0));
                let counter = count.clone();
                let app = Router::new().route(
                    "/responses",
                    post(move || {
                        let (events, counter) = (events.clone(), counter.clone());
                        async move {
                            counter.fetch_add(1, Ordering::SeqCst);
                            ([("content-type", "text/event-stream")], events)
                        }
                    }),
                );
                let (base, server) = serve(app).await;
                let text = Arc::new(Mutex::new(String::new()));
                let err = send_with(&api(base), request(), &text).await.unwrap_err();
                let typed = ProviderError::of(&err).unwrap();
                assert_eq!(typed.kind, expected, "{event_type} {code}");
                assert!(!format!("{err:?}").contains("SERVER_SECRET_SENTINEL"));
                let retryable = !published
                    && matches!(
                        expected,
                        ProviderErrorKind::Transient | ProviderErrorKind::RateLimit { .. }
                    );
                assert_eq!(
                    (
                        typed.published,
                        typed.retryable(),
                        provider_error_retryable(&err)
                    ),
                    (published, retryable, retryable)
                );
                assert_eq!(*text.lock().unwrap(), if published { "seen" } else { "" });
                assert_eq!(count.load(Ordering::SeqCst), 1);
                server.abort();
            }
        }
    }
}

#[tokio::test]
async fn continuation_failure_after_delivery_is_marked_and_never_retried() {
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::OK,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route("/responses", post(move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    ([("content-type", "text/event-stream")], sse_data(&[json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"Part "}]}]}})])).into_response()
                } else if status == StatusCode::OK {
                    ([("content-type", "text/event-stream")], sse_data(&[json!({"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"","name":"workspace_read","arguments":"{}"}],"usage":{"input_tokens":12,"output_tokens":4}}})])).into_response()
                } else {
                    (status, [("retry-after", "3")], Json(json!({"error":{"message":"continuation temporarily unavailable","api_key":"SERVER_SECRET_SENTINEL","key_echo":"synthetic"}}))).into_response()
                }
            }
        }));
        let (base, server) = serve(app).await;
        let text = Arc::new(Mutex::new(String::new()));
        let error = send_with(
            &ResponsesProvider::api_key("synthetic", base).unwrap(),
            request(),
            &text,
        )
        .await
        .unwrap_err();
        let typed = ProviderError::of(&error).unwrap();
        assert!(typed.published && !typed.retryable() && !provider_error_retryable(&error));
        assert_eq!(
            (text.lock().unwrap().as_str(), calls.load(Ordering::SeqCst)),
            ("Part ", 2)
        );
        assert!(!format!("{error:?}").contains("SERVER_SECRET_SENTINEL"));
        if status != StatusCode::OK {
            let diagnostic = error.to_string();
            assert!(
                diagnostic.contains("continuation temporarily unavailable")
                    && diagnostic.contains("body=")
                    && !diagnostic.contains("synthetic")
            );
        }
        match status {
            StatusCode::INTERNAL_SERVER_ERROR => {
                assert_eq!(typed.kind, ProviderErrorKind::Transient)
            }
            StatusCode::TOO_MANY_REQUESTS => {
                assert!(matches!(
                    typed.kind,
                    ProviderErrorKind::RateLimit { resets_at: Some(_) }
                ));
                assert!(provider_retry_after(&error).is_some());
            }
            _ => {
                assert_eq!(typed.kind, ProviderErrorKind::Fatal);
                let usage = decision_error_usage(&error)
                    .expect("publication context retains metered usage");
                assert_eq!((usage.input_tokens, usage.output_tokens), (12, 4));
            }
        }
        server.abort();
    }
}
