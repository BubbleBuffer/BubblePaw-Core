use crate::{chat_messages::fixture_message, http_server, worker_jobs};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind,
    ReasoningEffort, Role, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
    provider_error_retryable,
};
use bubblepaw_runner::provider::{MessagesProvider, decision_error_usage, provider_retry_after};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Clone)]
struct Fixture {
    replies: Arc<Mutex<VecDeque<(StatusCode, &'static str, String)>>>,
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn serve(
    replies: Vec<(StatusCode, &'static str, String)>,
) -> (String, Fixture, tokio::task::JoinHandle<()>) {
    let fixture = Fixture {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::default(),
    };
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(s): State<Fixture>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    s.requests.lock().unwrap().push((headers, body));
                    let (status, mime, body) = s
                        .replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected retry");
                    (status, [("content-type", mime), ("retry-after", "3")], body).into_response()
                },
            ),
        )
        .with_state(fixture.clone());
    let (base, task) = http_server::serve(app).await;
    (format!("{base}/v1"), fixture, task)
}

fn json_reply(status: StatusCode, payload: Value) -> (StatusCode, &'static str, String) {
    (status, "application/json", payload.to_string())
}

fn sse_reply(events: &[Value]) -> (StatusCode, &'static str, String) {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    (StatusCode::OK, "text/event-stream", body)
}

fn api(base: impl Into<String>) -> MessagesProvider {
    MessagesProvider::api_key("synthetic-key", base).unwrap()
}

async fn send(p: &MessagesProvider, req: ModelRequest) -> anyhow::Result<ModelResponse> {
    p.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    p: &MessagesProvider,
    req: ModelRequest,
    sink: &Arc<Mutex<String>>,
) -> anyhow::Result<ModelResponse> {
    let sink = sink.clone();
    p.generate(
        req,
        bubblepaw_core::text_callback(move |t| sink.lock().unwrap().push_str(t)),
        CancellationToken::new(),
    )
    .await
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "claude-haiku-5-5".into(),
        system_prompt: "Summarize the result.".into(),
        messages: vec![fixture_message(Role::User, "Read a and b.")],
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            read_only: true,
            approval: Default::default(),
        }],
        ..Default::default()
    }
}

fn payload(content: Value, stop: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": content,
        "stop_reason": stop,
        "usage": {
            "input_tokens": 10,
            "output_tokens": 4,
            "cache_read_input_tokens": 20,
            "cache_creation_input_tokens": 30
        }
    })
}

fn hdr(s: &str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap()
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
async fn request_shape_cache_prefix_effort_and_tool_round_trip() {
    let content = json!([
        {"type":"thinking","thinking":"Read both.","signature":"sig","extra":{"untouched":true}},
        {"type":"redacted_thinking","data":"synthetic-redacted"},
        {"type":"text","text":"Reading."},
        {"type":"tool_use","id":"a","name":"read","input":{"path":"a"}},
        {"type":"tool_use","id":"b","name":"read","input":{"path":"b"}},
        {"type":"text","text":" And waiting."}
    ]);
    let (base, fixture, server) = serve(vec![
        json_reply(StatusCode::OK, payload(content.clone(), "tool_use")),
        json_reply(
            StatusCode::OK,
            payload(json!([{"type":"text","text":"Done."}]), "end_turn"),
        ),
        json_reply(
            StatusCode::OK,
            json!({
                "content": [{"type":"text","text":"Sum"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens":2,"output_tokens":3}
            }),
        ),
        json_reply(
            StatusCode::OK,
            payload(json!([{"type":"text","text":"Continued."}]), "end_turn"),
        ),
    ])
    .await;
    let provider = api(format!("{base}/")).with_opencode_route();
    let mut req = request();
    req.session_id = "explicit-session".into();
    req.messages.insert(
        0,
        fixture_message(Role::System, "Additional system guidance."),
    );
    let output = Arc::new(Mutex::new(String::new()));
    let first = send_with(&provider, req.clone(), &output).await.unwrap();
    assert_eq!(first.text, "Reading. And waiting.");
    assert_eq!(output.lock().unwrap().as_str(), "Reading. And waiting.");
    assert_eq!(first.tool_calls.len(), 2);
    assert_eq!(first.tool_calls[1].arguments, json!({"path":"b"}));
    let u = first.usage.as_ref().unwrap();
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_creation_tokens
        ),
        (60, 4, 20, 30)
    );
    assert_eq!(u.reasoning_tokens, None);
    let compact = first.provider_state.as_ref().unwrap();
    assert!(compact["content"][2].get("text").is_none());
    assert!(compact["content"][3].get("input").is_none());
    assert_eq!(compact["cache_creation_input_tokens"], 30);

    let mut assistant = fixture_message(Role::Assistant, &first.text);
    assistant.tool_calls = first.tool_calls;
    assistant.provider_state = first.provider_state;
    req.messages.push(assistant);
    let mut a = fixture_message(Role::Tool, "file a");
    a.tool_call_id = Some("a".into());
    let mut b = fixture_message(Role::Tool, "file b missing");
    b.tool_call_id = Some("b".into());
    b.is_error = true;
    req.messages.extend([a, b]);
    req.max_output_tokens = Some(222);
    req.disabled_tools = std::mem::take(&mut req.tools);
    req.cache_tiers.get_or_insert_default().previous_len = Some(2);
    assert_eq!(send(&provider, req).await.unwrap().text, "Done.");

    let mut summary_req = request();
    summary_req.tools.clear();
    summary_req.messages[0].session_id.clear();
    summary_req.max_output_tokens = Some(1);
    let su = send(&provider, summary_req).await.unwrap().usage.unwrap();
    assert_eq!((su.cache_read_tokens, su.cache_creation_tokens), (0, 0));

    let mut rebuilt = request();
    let prior = json!([
        {"type":"thinking","thinking":"Earlier.","signature":"sig"},
        {"type":"text","text":"Earlier summary."}
    ]);
    let mut prior_msg = fixture_message(Role::Assistant, "Earlier summary.");
    prior_msg.provider_state = Some(json!({"adapter":"anthropic-messages","content":prior}));
    rebuilt.messages.insert(0, prior_msg);
    send(&provider, rebuilt).await.unwrap();

    let reqs = fixture.requests.lock().unwrap();
    let (h0, b0) = &reqs[0];
    assert_eq!(
        (
            &h0["x-api-key"],
            &h0["anthropic-version"],
            &h0["x-opencode-session"]
        ),
        (
            &hdr("synthetic-key"),
            &hdr("2023-06-01"),
            &hdr("explicit-session")
        )
    );
    assert!(!h0.contains_key("authorization"));
    assert_eq!(
        (
            &b0["thinking"],
            &b0["output_config"],
            &b0["max_tokens"],
            &b0["tool_choice"]
        ),
        (
            &json!({"type":"adaptive"}),
            &json!({"effort":"low"}),
            &json!(128000),
            &json!({"type":"auto"})
        )
    );
    assert_eq!(
        b0["messages"][0]["content"][1]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert_eq!(
        (
            &reqs[1].1["tool_choice"],
            &reqs[1].1["tools"],
            &reqs[1].1["max_tokens"]
        ),
        (&json!({"type":"none"}), &b0["tools"], &json!(222))
    );
    assert_eq!(reqs[1].1["messages"][1]["content"], content);
    assert_eq!(
        reqs[1].1["messages"][2]["content"][1]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert!(uuid::Uuid::parse_str(reqs[2].0["x-opencode-session"].to_str().unwrap()).is_ok());
    assert!(reqs[2].1.get("tools").is_none() && reqs[2].1.get("tool_choice").is_none());
    assert_eq!(reqs[2].1["max_tokens"], 1);
    assert_eq!(reqs[3].1["messages"][0]["role"], "assistant");
    assert_eq!(reqs[3].1["messages"][0]["content"], prior);
    assert_eq!(
        reqs[3].1["messages"][1]["content"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
    server.abort();

    let efforts = [
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ];
    let replies = efforts
        .iter()
        .map(|_| {
            json_reply(
                StatusCode::OK,
                payload(json!([{"type":"text","text":"Ok"}]), "end_turn"),
            )
        })
        .collect();
    let (base, fixture, server) = serve(replies).await;
    let plain = api(base);
    for effort in efforts {
        let mut r = request();
        r.reasoning_effort = Some(effort);
        send(&plain, r).await.unwrap();
    }
    for ((h, b), effort) in fixture.requests.lock().unwrap().iter().zip(efforts) {
        assert!(!h.contains_key("x-opencode-session"));
        assert_eq!(b["output_config"]["effort"], effort.as_str());
        assert_eq!(b["thinking"], json!({"type":"adaptive"}));
        assert!(
            ["temperature", "top_p", "top_k"]
                .iter()
                .all(|k| b.get(k).is_none())
        );
    }
    server.abort();
}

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
