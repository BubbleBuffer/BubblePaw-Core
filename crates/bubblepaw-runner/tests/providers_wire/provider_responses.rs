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
    restored.session_id.clear();
    restored.id.clear();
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

#[path = "provider_responses/errors.rs"]
mod errors;
