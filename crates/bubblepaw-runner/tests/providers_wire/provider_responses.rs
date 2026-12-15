use crate::{chat_messages::fixture_message, http_server::serve, worker_jobs};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, ReasoningEffort, Role, Tool, ToolCall, ToolContext, ToolDefinition,
    ToolRegistry, ToolResult, provider_error_retryable,
};
use bubblepaw_runner::provider::{ResponsesProvider, decision_error_usage, provider_retry_after};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[path = "provider_responses/codex.rs"]
mod codex;

fn api(base: impl Into<String>) -> ResponsesProvider {
    ResponsesProvider::api_key("synthetic-key", base).unwrap()
}

async fn send(p: &ResponsesProvider, req: ModelRequest) -> anyhow::Result<ModelResponse> {
    p.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    p: &ResponsesProvider,
    req: ModelRequest,
    sink: &Arc<Mutex<String>>,
) -> anyhow::Result<ModelResponse> {
    let sink = sink.clone();
    p.generate(
        req,
        bubblepaw_core::text_callback(move |d| sink.lock().unwrap().push_str(d)),
        CancellationToken::new(),
    )
    .await
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "mock-model".into(),
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![ToolDefinition {
            approval: Default::default(),
            name: "workspace_read".into(),
            description: "read".into(),
            read_only: true,
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "start_line": {"type": "integer"}},
                "required": ["path"],
                "additionalProperties": false
            }),
        }],
        max_output_tokens: Some(100),
        ..Default::default()
    }
}

fn sse_data(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

fn sse() -> String {
    let call = json!({
        "type": "function_call",
        "call_id": "call-1",
        "name": "workspace_read",
        "arguments": "{\"path\":\"README.md\"}"
    });
    [
        json!({"type":"response.output_text.delta","delta":"Reading."}),
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({
            "type": "response.completed",
            "response": {
                "output": [
                    {"type":"reasoning","encrypted_content":"synthetic-encrypted"},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reading."}]},
                    call
                ],
                "usage": {"input_tokens": 12, "output_tokens": 4}
            }
        }),
    ]
    .iter()
    .map(|e| format!("data: {e}\r\n\r\n"))
    .collect()
}

fn assistant_msg(text: String, tool_calls: Vec<ToolCall>, state: Option<Value>) -> Message {
    let mut msg = fixture_message(Role::Assistant, &text);
    msg.tool_calls = tool_calls;
    msg.provider_state = state;
    msg
}

fn tool_msg(call_id: &str, content: &str) -> Message {
    let mut msg = fixture_message(Role::Tool, content);
    msg.id = call_id.into();
    msg.tool_call_id = Some(call_id.into());
    msg
}

#[derive(Default)]
struct CountingTools(AtomicUsize);
#[async_trait::async_trait]
impl Tool for CountingTools {
    fn definition(&self) -> ToolDefinition {
        request().tools.remove(0)
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> anyhow::Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("executed"))
    }
}

#[tokio::test]
async fn request_shape_replay_capabilities_and_effort() {
    let items = json!([
        {"type":"reasoning","id":"r1","encrypted_content":"opaque+/==","summary":[]},
        {"type":"message","id":"m1","role":"assistant","content":[{"type":"output_text","text":"α","annotations":[]}]},
        {"type":"function_call","id":"f1","call_id":"call-1","name":"workspace_read","arguments":"{ \"start_line\" : 2, \"path\" : \"README.md\" }"},
        {"type":"message","id":"m2","role":"assistant","content":[{"type":"output_text","text":"β"},{"type":"output_text","text":"γ"}]}
    ]);
    let observed = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
    let sink = observed.clone();
    let out = items.clone();
    let app = Router::new().route(
        "/responses",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let (sink, out) = (sink.clone(), out.clone());
            async move {
                let s = headers
                    .get("x-opencode-session")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                sink.lock().unwrap().push((s, body));
                let body = sse_data(&[json!({
                    "type": "response.completed",
                    "response": {
                        "output": out,
                        "usage": {
                            "input_tokens": 100,
                            "input_tokens_details": {"cached_tokens": 64, "cache_creation_tokens": 7},
                            "output_tokens": 12,
                            "output_tokens_details": {"reasoning_tokens": 10}
                        }
                    }
                })]);
                ([("content-type", "text/event-stream")], body)
            }
        }),
    );
    let (base, server) = serve(app).await;
    let opencode = api(&base).with_opencode_route();
    let plain = api(&base).with_reasoning_effort("medium");
    assert_eq!(
        plain.capabilities("gpt-x").cache,
        bubblepaw_core::CacheMode::Prefix
    );
    assert!(!plain.capabilities("gpt-x").stateful);

    let mut req0 = request();
    req0.session_id = "explicit-session".into();
    let r0 = send(&opencode, req0).await.unwrap();
    assert_eq!(r0.text, "αβγ");
    let u = r0.usage.unwrap();
    assert_eq!(
        (
            u.input_tokens,
            u.cache_read_tokens,
            u.cache_creation_tokens,
            u.output_tokens
        ),
        (100, 64, 7, 12)
    );
    assert_eq!(u.reasoning_tokens, Some(10));
    let msg = assistant_msg(r0.text, r0.tool_calls, r0.provider_state);
    let mut restored: Message = serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap();
    assert!(
        restored.provider_state.as_ref().unwrap()["items"][2]
            .get("arguments")
            .is_none()
    );
    for legacy in [false, true] {
        if legacy {
            restored.provider_state = Some(json!({"adapter": "responses", "items": items}));
        }
        let mut next = request();
        next.messages.push(restored.clone());
        send(&opencode, next).await.unwrap();
    }
    for (decision, effort) in [
        (false, None),
        (false, Some(ReasoningEffort::High)),
        (true, None),
        (true, Some(ReasoningEffort::Max)),
    ] {
        let mut er = request();
        er.reasoning_effort = effort;
        if decision {
            plain
                .generate_decision(er, Arc::new(|_| {}), CancellationToken::new())
                .await
                .unwrap();
        } else {
            send(&plain, er).await.unwrap();
        }
    }
    {
        let obs = observed.lock().unwrap();
        assert_eq!(obs[0].0.as_deref(), Some("explicit-session"));
        assert!(uuid::Uuid::parse_str(obs[1].0.as_deref().unwrap()).is_ok());
        assert!(obs[3].0.is_none());
        assert_eq!(
            serde_json::to_vec(&obs[1].1).unwrap(),
            serde_json::to_vec(&obs[2].1).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&obs[1].1["input"]).unwrap(),
            serde_json::to_vec(&items).unwrap()
        );
        for ((_, b), exp) in obs[3..7].iter().zip(["medium", "high", "low", "max"]) {
            assert_eq!(b["reasoning"]["effort"], exp);
        }
    }
    server.abort();

    for bad in ["none", "disabled", "unknown", ""] {
        let err = send(
            &api("http://127.0.0.1:9").with_reasoning_effort(bad),
            request(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            ProviderError::of(&err).unwrap().kind,
            ProviderErrorKind::Fatal
        );
    }

    let parallel_items = json!([
        {"type":"reasoning","encrypted_content":"synthetic-parallel-state"},
        {"type":"function_call","id":"item-a","call_id":"call-a","name":"workspace_read","arguments":"{\"path\":\"a\"}"},
        {"type":"function_call","id":"item-b","call_id":"call-b","name":"workspace_read","arguments":"{\"path\":\"b\",\"start_line\":2}"}
    ]);
    let p_events = sse_data(&[
        json!({"type":"response.output_item.done","output_index":2,"item":parallel_items[2]}),
        json!({"type":"response.output_item.done","output_index":0,"item":parallel_items[0]}),
        json!({"type":"response.output_item.done","output_index":1,"item":parallel_items[1]}),
        json!({"type":"response.completed","response":{"output":[]}}),
    ]);
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let s2 = seen.clone();
    let app = Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| {
            let (s2, p_events) = (s2.clone(), p_events.clone());
            async move {
                let first = {
                    let mut v = s2.lock().unwrap();
                    v.push(body);
                    v.len() == 1
                };
                let ev = if first {
                    p_events
                } else {
                    sse_data(&[json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"Done."}]}]}})])
                };
                ([("content-type", "text/event-stream")], ev)
            }
        }),
    );
    let (base, server) = serve(app).await;
    let p = api(base);
    let first = send(&p, request()).await.unwrap();
    assert_eq!(
        (
            first.tool_calls[0].id.as_str(),
            first.tool_calls[1].id.as_str()
        ),
        ("call-a", "call-b")
    );
    let mut next = request();
    next.messages.extend([
        assistant_msg(first.text, first.tool_calls, first.provider_state),
        tool_msg("call-a", "res-a"),
        tool_msg("call-b", "res-b"),
    ]);
    assert_eq!(send(&p, next).await.unwrap().text, "Done.");
    let seen = seen.lock().unwrap();
    assert_eq!(
        &seen[1]["input"].as_array().unwrap()[..3],
        parallel_items.as_array().unwrap()
    );
    assert_eq!(
        seen[1]["input"][3],
        json!({"type":"function_call_output","call_id":"call-a","output":"res-a"})
    );
    assert_eq!(
        seen[1]["input"][4],
        json!({"type":"function_call_output","call_id":"call-b","output":"res-b"})
    );
    server.abort();
}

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
