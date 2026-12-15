use super::*;
use crate::eventually;
use bubblepaw_runner::provider::{ProviderRegistry, RetryPolicy};

#[tokio::test]
async fn malformed_tool_calls_are_metered_and_do_not_publish_text() {
    let valid = json!({"type":"function_call","call_id":"call-1","name":"workspace_read","arguments":"{\"path\":\"README.md\"}"});
    for malformed in [
        json!({"type":"function_call","call_id":"call-2","name":"workspace_read"}),
        json!({"type":"function_call","call_id":"call-2","name":"workspace_read","arguments":42}),
        json!({"type":"function_call","call_id":"call-2","name":"workspace_read","arguments":null}),
        valid.clone(),
        json!({"type":"function_call","name":"workspace_read","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call-2","arguments":"{}"}),
        json!({"type":"function_call","call_id":"","name":"workspace_read","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call-2","name":"","arguments":"{}"}),
    ] {
        for reported in [false, true] {
            let output = json!([
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Must not publish."}]},
                valid.clone(),
                malformed.clone(),
            ]);
            let mut response = json!({"status":"completed","output":output});
            if reported {
                response["usage"] = json!({"input_tokens":12,"output_tokens":4});
            }
            let mut events: Vec<Value> = output
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, item)| json!({"type":"response.output_item.done","output_index":i,"item":item}))
                .collect();
            events.push(json!({"type":"response.completed","response":response}));
            let body = sse_data(&events);
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let app = Router::new().route(
                "/responses",
                post(move || {
                    let (counter, body) = (counter.clone(), body.clone());
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        ([("content-type", "text/event-stream")], body)
                    }
                }),
            );
            let (base, server) = serve(app).await;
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
            if reported {
                let usage = decision_error_usage(&error)
                    .expect("reported usage must survive malformed call rejection");
                assert_eq!(
                    (usage.input_tokens, usage.output_tokens, usage.cost_usd),
                    (12, 4, None)
                );
            } else {
                assert!(decision_error_usage(&error).is_none());
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }
    malformed::assert_call_recovery().await;
}

#[tokio::test]
async fn transient_retry_keeps_native_optional_tools_and_normalizes_calls() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let (calls2, observed2) = (calls.clone(), observed.clone());
    let app = Router::new().route(
        "/responses",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let (calls, observed) = (calls2.clone(), observed2.clone());
            async move {
                assert_eq!(headers["authorization"], "Bearer synthetic-key");
                observed.lock().unwrap().push(body);
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "0")],
                        "retry",
                    )
                        .into_response()
                } else {
                    ([("content-type", "text/event-stream")], sse()).into_response()
                }
            }
        }),
    );
    let (base, server) = serve(app).await;
    let mut registry = ProviderRegistry::new("responses", Arc::new(api(base)));
    registry.set_retry_policy(RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
        yield_rate_limits: false,
    });
    let text = Arc::new(Mutex::new(String::new()));
    let sink = text.clone();
    let result = registry
        .generate(
            request(),
            bubblepaw_core::text_callback(move |d| sink.lock().unwrap().push_str(d)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            calls.load(Ordering::SeqCst),
            result.text.as_str(),
            text.lock().unwrap().as_str()
        ),
        (2, "Reading.", "Reading.")
    );
    assert_eq!(result.tool_calls[0].arguments["path"], "README.md");
    assert_eq!(result.usage.unwrap().input_tokens, 12);
    assert_eq!(
        result.provider_state.unwrap()["items"][0]["encrypted_content"],
        "synthetic-encrypted"
    );
    let observed = observed.lock().unwrap();
    assert_eq!(observed[0]["tools"][0]["strict"], false);
    assert_eq!(
        observed[0]["tools"][0]["parameters"]["required"],
        json!(["path"])
    );
    server.abort();
}

#[tokio::test]
async fn permanent_error_does_not_retry_and_backoff_is_cancelable() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::UNAUTHORIZED
            }
        }),
    );
    let (base, server) = serve(app).await;
    assert!(send(&api(base), request()).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();

    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")])
            }
        }),
    );
    let (base, server) = serve(app).await;
    let provider = api(base);
    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    let task =
        tokio::spawn(async move { provider.generate(request(), Arc::new(|_| {}), token).await });
    eventually::eventually("the 429 reply", || hits.load(Ordering::SeqCst) > 0).await;
    cancellation.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    server.abort();
}

async fn failure(
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: &'static str,
) -> anyhow::Error {
    let app = Router::new().route(
        "/responses",
        post(move || {
            let headers = headers.clone();
            async move {
                let mut map = HeaderMap::new();
                for (name, value) in headers {
                    map.insert(name, value.parse().unwrap());
                }
                (status, map, body).into_response()
            }
        }),
    );
    let (base, server) = serve(app).await;
    let error = send(&api(base), request()).await.unwrap_err();
    server.abort();
    error
}

#[tokio::test]
async fn http_and_connection_failures_map_to_provider_error_kinds() {
    let kind = |error: &anyhow::Error| ProviderError::of(error).expect("typed").kind.clone();
    assert_eq!(
        kind(&failure(StatusCode::UNAUTHORIZED, vec![], "").await),
        ProviderErrorKind::Auth
    );
    assert_eq!(
        kind(&failure(StatusCode::FORBIDDEN, vec![], "").await),
        ProviderErrorKind::Auth
    );
    assert_eq!(
        kind(&failure(StatusCode::TOO_MANY_REQUESTS, vec![], "").await),
        ProviderErrorKind::RateLimit { resets_at: None }
    );

    let before = chrono::Utc::now();
    let rate_err = failure(
        StatusCode::TOO_MANY_REQUESTS,
        vec![("retry-after", "120")],
        "",
    )
    .await;
    let ProviderErrorKind::RateLimit {
        resets_at: Some(resets_at),
    } = kind(&rate_err)
    else {
        panic!("expected a rate limit with a reset: {rate_err:?}");
    };
    let resets_at = chrono::DateTime::parse_from_rfc3339(&resets_at).unwrap();
    assert!(
        resets_at >= before + chrono::Duration::seconds(119)
            && resets_at <= chrono::Utc::now() + chrono::Duration::seconds(121)
    );
    assert_eq!(rate_err.to_string(), "Responses HTTP 429");

    let ctx_err = failure(
        StatusCode::BAD_REQUEST,
        vec![("content-type", "application/json")],
        r#"{"error":{"message":"Your input exceeds the context window of this model.","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
    )
    .await;
    assert_eq!(kind(&ctx_err), ProviderErrorKind::Context);
    let diagnostic = ctx_err.to_string();
    assert!(diagnostic.starts_with("Responses HTTP 400: type=invalid_request_error; code=context_length_exceeded; message=Your input exceeds the context window of this model."));
    assert!(diagnostic.contains("body="));
    assert_eq!(
        kind(
            &failure(
                StatusCode::BAD_REQUEST,
                vec![],
                r#"{"error":{"code":"invalid_value"}}"#
            )
            .await
        ),
        ProviderErrorKind::Fatal
    );
    assert_eq!(
        kind(&failure(StatusCode::INTERNAL_SERVER_ERROR, vec![], "").await),
        ProviderErrorKind::Transient
    );
    assert_eq!(
        kind(&failure(StatusCode::NOT_FOUND, vec![], "").await),
        ProviderErrorKind::Fatal
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let conn_err = send(&api(dead), request()).await.unwrap_err();
    assert_eq!(kind(&conn_err), ProviderErrorKind::Transient);
}
