use crate::{chat_messages::fixture_message, http_server::serve};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, ReasoningEffort, Role, ToolCall, ToolDefinition, provider_error_retryable,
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

fn api(base: impl Into<String>) -> ResponsesProvider {
    ResponsesProvider::api_key("synthetic-key", base).unwrap()
}

async fn send(provider: &ResponsesProvider, req: ModelRequest) -> anyhow::Result<ModelResponse> {
    provider
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    provider: &ResponsesProvider,
    req: ModelRequest,
    sink: &Arc<Mutex<String>>,
) -> anyhow::Result<ModelResponse> {
    let sink = sink.clone();
    provider
        .generate(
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
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer"}},"required":["path"],"additionalProperties":false}),
        }],
        max_output_tokens: Some(100),
        ..Default::default()
    }
}

fn sse_data(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn sse() -> String {
    let call = json!({"type":"function_call","call_id":"call-1","name":"workspace_read","arguments":"{\"path\":\"README.md\"}"});
    [
        json!({"type":"response.output_text.delta","delta":"Reading."}),
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({"type":"response.completed","response":{"output":[{"type":"reasoning","encrypted_content":"synthetic-encrypted"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reading."}]},call],"usage":{"input_tokens":12,"output_tokens":4}}}),
    ]
    .iter()
    .map(|event| format!("data: {event}\r\n\r\n"))
    .collect()
}

fn assistant_message(
    text: String,
    tool_calls: Vec<ToolCall>,
    provider_state: Option<Value>,
) -> Message {
    let mut msg = fixture_message(Role::Assistant, &text);
    msg.tool_calls = tool_calls;
    msg.provider_state = provider_state;
    msg
}

fn tool_message(call_id: &str, content: &str) -> Message {
    let mut msg = fixture_message(Role::Tool, content);
    msg.id = call_id.into();
    msg.tool_call_id = Some(call_id.into());
    msg
}

#[path = "provider_responses/codex.rs"]
mod codex;
#[path = "provider_responses/errors.rs"]
mod errors;
#[path = "provider_responses/malformed.rs"]
mod malformed;
#[path = "provider_responses/streams.rs"]
mod streams;

#[tokio::test]
async fn complete_reasoning_and_calls_are_replayed_intact_in_next_round() {
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = observed.clone();
    let app = Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(body);
                ([("content-type", "text/event-stream")], sse())
            }
        }),
    );
    let (base, server) = serve(app).await;
    let provider = api(base);
    let response = send(&provider, request()).await.unwrap();
    let state = response.provider_state.clone().unwrap();
    let mut second = request();
    second.messages = vec![
        assistant_message(response.text, response.tool_calls, response.provider_state),
        tool_message("call-1", "contents"),
    ];
    send(&provider, second).await.unwrap();
    let observed = observed.lock().unwrap();
    let input = observed[1]["input"].as_array().unwrap();
    assert_eq!(input[0], state["items"][0]);
    assert_eq!(
        input[1],
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reading."}]})
    );
    assert_eq!(
        input[2],
        json!({"type":"function_call","call_id":"call-1","name":"workspace_read","arguments":"{\"path\":\"README.md\"}"})
    );
    assert!(state["items"][1]["content"][0].get("text").is_none());
    assert!(state["items"][2].get("arguments").is_none());
    assert_eq!(
        input[3],
        json!({"type":"function_call_output","call_id":"call-1","output":"contents"})
    );
    server.abort();
}

#[tokio::test]
async fn slim_and_legacy_state_replay_byte_exact_mixed_output_over_http() {
    let items = json!([
        {"type":"reasoning","id":"r1","encrypted_content":"opaque+/==","summary":[]},
        {"type":"message","id":"m1","role":"assistant","content":[{"type":"output_text","text":"α","annotations":[]}]},
        {"type":"function_call","id":"f1","call_id":"call-1","name":"workspace_read","arguments":"{ \"start_line\" : 2, \"path\" : \"README.md\" }"},
        {"type":"message","id":"m2","role":"assistant","content":[{"type":"output_text","text":"β"},{"type":"output_text","text":"γ"}]}
    ]);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let sink = observed.clone();
    let output = items.clone();
    let app = Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| {
            let (sink, output) = (sink.clone(), output.clone());
            async move {
                sink.lock().unwrap().push(body);
                (
                    [("content-type", "text/event-stream")],
                    sse_data(&[json!({"type":"response.completed","response":{"output":output}})]),
                )
            }
        }),
    );
    let (base, server) = serve(app).await;
    let provider = api(base);
    let response = send(&provider, request()).await.unwrap();
    assert_eq!(response.text, "αβγ");
    let assistant = assistant_message(response.text, response.tool_calls, response.provider_state);
    // Exercise the durable JSON representation rather than only live object reuse.
    let mut restored: Message =
        serde_json::from_slice(&serde_json::to_vec(&assistant).unwrap()).unwrap();
    assert!(
        restored.provider_state.as_ref().unwrap()["items"][2]
            .get("arguments")
            .is_none()
    );
    for legacy in [false, true] {
        if legacy {
            restored.provider_state = Some(json!({"adapter":"responses","items":items}));
        }
        let saved = restored.provider_state.clone();
        let mut next = request();
        next.messages.push(restored.clone());
        send(&provider, next).await.unwrap();
        assert_eq!(restored.provider_state, saved);
    }
    let observed = observed.lock().unwrap();
    assert_eq!(
        serde_json::to_vec(&observed[1]).unwrap(),
        serde_json::to_vec(&observed[2]).unwrap(),
        "Complete request bodies must match for slim and legacy replay state"
    );
    for body in &observed[1..] {
        assert_eq!(
            serde_json::to_vec(&body["input"]).unwrap(),
            serde_json::to_vec(&items).unwrap()
        );
    }
    server.abort();
}

#[tokio::test]
async fn cached_tokens_capabilities_and_opencode_session_header_scoping() {
    let seen_headers = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let events = sse_data(&[
        json!({"type":"response.output_text.delta","delta":"Hi"}),
        json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hi"}]}],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":64,"cache_creation_tokens":7},"output_tokens":12,"output_tokens_details":{"reasoning_tokens":10}}}}),
    ]);
    let capture = |seen: Arc<Mutex<Vec<Option<String>>>>, body: String| {
        move |headers: HeaderMap| {
            let (seen, body) = (seen.clone(), body.clone());
            async move {
                seen.lock().unwrap().push(
                    headers
                        .get("x-opencode-session")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned),
                );
                ([("content-type", "text/event-stream")], body)
            }
        }
    };
    let app = Router::new()
        .route(
            "/zen/go/v1/responses",
            post(capture(seen_headers.clone(), events.clone())),
        )
        .route("/v1/responses", post(capture(seen_headers.clone(), events)));
    let (base, server) = serve(app).await;
    let opencode = api(format!("{base}/zen/go/v1")).with_opencode_route();
    let plain = api(format!("{base}/v1"));
    let caps = plain.capabilities("gpt-x");
    assert_eq!(caps.cache, bubblepaw_core::CacheMode::Prefix);
    assert!(!caps.stateful);

    let mut explicit = request();
    explicit.session_id = "explicit-session".into();
    let usage = send(&opencode, explicit.clone())
        .await
        .unwrap()
        .usage
        .unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
            usage.output_tokens,
            usage.reasoning_tokens
        ),
        (100, 64, 7, 12, Some(10))
    );
    send(&opencode, request()).await.unwrap();
    send(&plain, explicit).await.unwrap();
    server.abort();

    let seen = seen_headers.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].as_deref(), Some("explicit-session"));
    assert!(uuid::Uuid::parse_str(seen[1].as_deref().expect("fallback session header")).is_ok());
    assert!(
        seen[2].is_none(),
        "plain OpenAI route got the OpenCode header"
    );
}

#[tokio::test]
async fn responses_effort_request_overrides_config_and_decisions_default_low() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observations = observed.clone();
    let app = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let observations = observations.clone();
        async move {
            observations.lock().unwrap().push(body);
            let event = json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"OK"}]}],"usage":{"input_tokens":4,"output_tokens":1}}});
            ([("content-type", "text/event-stream")], format!("data: {event}\n\n"))
        }
    }));
    let (base, server) = serve(app).await;
    let provider = api(base).with_reasoning_effort("medium");
    for (decision, effort) in [
        (false, None),
        (false, Some(ReasoningEffort::High)),
        (true, None),
        (true, Some(ReasoningEffort::Max)),
    ] {
        let mut req = request();
        req.reasoning_effort = effort;
        let response = if decision {
            provider
                .generate_decision(req, Arc::new(|_| {}), CancellationToken::new())
                .await
                .unwrap()
        } else {
            send(&provider, req).await.unwrap()
        };
        let u = response.usage.unwrap();
        assert_eq!((u.cache_read_tokens, u.cache_creation_tokens), (0, 0));
    }
    for (body, effort) in observed
        .lock()
        .unwrap()
        .iter()
        .zip(["medium", "high", "low", "max"])
    {
        assert_eq!(body["reasoning"]["effort"], effort);
    }
    server.abort();
    for effort in ["none", "disabled", "unknown", ""] {
        let error = send(
            &api("http://127.0.0.1:9").with_reasoning_effort(effort),
            request(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Unsupported reasoning effort"));
        assert_eq!(
            ProviderError::of(&error).unwrap().kind,
            ProviderErrorKind::Fatal
        );
    }
}

#[tokio::test]
async fn parallel_streamed_function_calls_round_trip_both_results() {
    let items = json!([
        {"type":"reasoning","encrypted_content":"synthetic-parallel-state"},
        {"type":"function_call","id":"item-a","call_id":"call-a","name":"workspace_read","arguments":"{\"path\":\"a\"}"},
        {"type":"function_call","id":"item-b","call_id":"call-b","name":"workspace_read","arguments":"{\"path\":\"b\",\"start_line\":2}"}
    ]);
    let first_events = sse_data(&[
        json!({"type":"response.output_item.done","output_index":2,"item":items[2]}),
        json!({"type":"response.output_item.done","output_index":0,"item":items[0]}),
        json!({"type":"response.output_item.done","output_index":1,"item":items[1]}),
        json!({"type":"response.completed","response":{"output":[],"usage":{"input_tokens":10,"output_tokens":5,"input_tokens_details":{"cached_tokens":3},"cache_creation_input_tokens":2}}}),
    ]);
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = observed.clone();
    let app = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let (sink, first_events) = (sink.clone(), first_events.clone());
        async move {
            let first = { let mut r = sink.lock().unwrap(); r.push(body); r.len() == 1 };
            let body = if first { first_events } else { sse_data(&[json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"Done."}]}]}})]) };
            ([("content-type", "text/event-stream")], body)
        }
    }));
    let (base, server) = serve(app).await;
    let provider = api(base);
    let first = send(&provider, request()).await.unwrap();
    assert_eq!(first.tool_calls.len(), 2);
    assert_eq!(
        (
            first.tool_calls[0].id.as_str(),
            &first.tool_calls[0].arguments
        ),
        ("call-a", &json!({"path":"a"}))
    );
    assert_eq!(
        (
            first.tool_calls[1].id.as_str(),
            &first.tool_calls[1].arguments
        ),
        ("call-b", &json!({"path":"b","start_line":2}))
    );
    let u = first.usage.as_ref().unwrap();
    assert_eq!(
        (
            u.cache_read_tokens,
            u.cache_creation_tokens,
            u.reasoning_tokens
        ),
        (3, 2, None)
    );
    let assistant = assistant_message(first.text, first.tool_calls, first.provider_state);
    let restored: Message =
        serde_json::from_slice(&serde_json::to_vec(&assistant).unwrap()).unwrap();
    let mut next = request();
    next.messages.extend([
        restored,
        tool_message("call-a", "result-a"),
        tool_message("call-b", "result-b"),
    ]);
    assert_eq!(send(&provider, next).await.unwrap().text, "Done.");
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 2);
    assert_eq!(
        &observed[1]["input"].as_array().unwrap()[..3],
        items.as_array().unwrap()
    );
    assert_eq!(
        observed[1]["input"][3],
        json!({"type":"function_call_output","call_id":"call-a","output":"result-a"})
    );
    assert_eq!(
        observed[1]["input"][4],
        json!({"type":"function_call_output","call_id":"call-b","output":"result-b"})
    );
    server.abort();
}
