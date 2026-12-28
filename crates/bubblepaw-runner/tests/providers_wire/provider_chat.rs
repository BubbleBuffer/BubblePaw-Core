use crate::{chat_messages::fixture_message, http_server, worker_jobs};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, JsonSchema, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, ReasoningEffort, ReasoningReplay, Role, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolRegistry, ToolResult, provider_error_retryable,
};
use bubblepaw_runner::provider::{
    ChatCompletionsProvider, decision_error_usage, provider_retry_after,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

type Captured = Arc<Mutex<Vec<(HeaderMap, Vec<u8>)>>>;
type Reply = (StatusCode, &'static str, String);

#[derive(Clone)]
struct Fixture {
    requests: Captured,
    replies: Arc<Mutex<VecDeque<Reply>>>,
}

async fn serve(replies: Vec<Reply>) -> (String, Captured, tokio::task::JoinHandle<()>) {
    let fixture = Fixture {
        requests: Arc::default(),
        replies: Arc::new(Mutex::new(replies.into())),
    };
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |State(f): State<Fixture>, headers: HeaderMap, bytes: Bytes| async move {
                    f.requests.lock().unwrap().push((headers, bytes.to_vec()));
                    let (status, mime, body) = f
                        .replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected retry");
                    let delay = if status == StatusCode::TOO_MANY_REQUESTS {
                        "3"
                    } else {
                        "0"
                    };
                    (
                        status,
                        [("content-type", mime), ("retry-after", delay)],
                        body,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(fixture.clone());
    let (base, server) = http_server::serve(app).await;
    (base, fixture.requests, server)
}

fn reply(message: Value, finish: &str) -> Reply {
    (
        StatusCode::OK,
        "application/json",
        json!({"choices":[{"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":5}}).to_string(),
    )
}

fn sse(events: &[Value]) -> Reply {
    let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    (StatusCode::OK, "text/event-stream", body)
}

fn chat(base: impl Into<String>) -> ChatCompletionsProvider {
    ChatCompletionsProvider::api_key("synthetic-key", base).unwrap()
}

async fn send(p: &ChatCompletionsProvider, req: ModelRequest) -> anyhow::Result<ModelResponse> {
    p.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    p: &ChatCompletionsProvider,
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
        model: "chat-model".into(),
        system_prompt: "System.".into(),
        messages: vec![fixture_message(Role::User, "Hello.")],
        ..Default::default()
    }
}

fn tool_request() -> ModelRequest {
    let mut req = request();
    req.tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        read_only: true,
        approval: Default::default(),
    }];
    req
}

fn wire_call(id: &str, name: &str, arguments: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}})
}

fn body(requests: &Captured, index: usize) -> Value {
    serde_json::from_slice(&requests.lock().unwrap()[index].1).unwrap()
}

#[derive(Default)]
struct CountingTools(AtomicUsize);
#[async_trait::async_trait]
impl Tool for CountingTools {
    fn definition(&self) -> ToolDefinition {
        tool_request().tools.remove(0)
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> anyhow::Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("executed"))
    }
}

#[tokio::test]
async fn request_body_bytes_and_opencode_session_header_are_scoped() {
    let ok = reply(json!({"content": "ok"}), "stop");
    let (base, captured, server) = serve(vec![ok.clone(); 7]).await;
    let ordinary = chat(&base);
    let replay = chat(&base)
        .with_reasoning_replay(BTreeMap::from([(
            "chat-model".into(),
            ReasoningReplay::All,
        )]))
        .unwrap();
    let opencode = chat(&base).with_opencode_route();
    let mut history = request();
    let mut assistant = fixture_message(Role::Assistant, "Prior.");
    assistant.provider_state = Some(json!({"reasoning_content": "Exact reasoning."}));
    history.messages.push(assistant);
    let mut capped = request();
    capped.max_output_tokens = Some(42);
    let mut structured = request();
    structured.output_schema = Some(
        JsonSchema::new("answer", json!({"type":"object","additionalProperties":false,"properties":{"answer":{"type":"string"}},"required":["answer"]})).unwrap(),
    );
    for (p, r) in [
        (&ordinary, request()),
        (&ordinary, history.clone()),
        (&replay, history),
        (&ordinary, capped),
        (&ordinary, structured),
        (&opencode, request()),
        (&ordinary, tool_request()),
    ] {
        send(p, r).await.unwrap();
    }
    let expected: &[&[u8]] = &[
        br#"{"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
        br#"{"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"},{"content":"Prior.","role":"assistant"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
        br#"{"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"},{"content":"Prior.","reasoning_content":"Exact reasoning.","role":"assistant"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
        br#"{"max_tokens":42,"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
        br#"{"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
        br#"{"messages":[{"content":"System.","role":"system"},{"content":"Hello.","role":"user"}],"model":"chat-model","reasoning_effort":"low","stream":true,"stream_options":{"include_usage":true}}"#,
    ];
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 7);
    for (idx, ((headers, actual), exp)) in requests.iter().zip(expected).enumerate() {
        assert_eq!(actual.as_slice(), *exp);
        assert_eq!(headers["authorization"], "Bearer synthetic-key");
        assert_eq!(headers.contains_key("x-opencode-session"), idx == 5);
    }
    let tool_body: Value = serde_json::from_slice(&requests[6].1).unwrap();
    assert_eq!(
        tool_body["tools"][0],
        json!({"type":"function","function":{"name":"read","description":"Read a file","parameters":tool_request().tools[0].input_schema}})
    );
    server.abort();
}

#[tokio::test]
async fn fragmented_parallel_calls_tool_loop_replay_and_deepseek_usage() {
    for parallel in [false, true] {
        let mut events = vec![
            json!({"choices":[{"delta":{"reasoning_content":"Exact thought. ","tool_calls":[{"index":0,"id":"call_","type":"function","function":{"name":"re","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"ad","arguments":"\"a\"}"}}]}}]}),
        ];
        if parallel {
            events.insert(1, json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"read","arguments":"{\"path\":\""}}]}}]}));
            events.push(json!({"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"b\"}"}}]}}]}));
        }
        events.extend([
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":15,"completion_tokens":8,"completion_tokens_details":{"reasoning_tokens":6}}}),
        ]);
        let (base, requests, server) = serve(vec![
            sse(&events),
            reply(json!({"content": "Done."}), "stop"),
        ])
        .await;
        let provider = chat(base)
            .with_reasoning_replay(BTreeMap::from([(
                "chat-model".into(),
                ReasoningReplay::ToolLoop,
            )]))
            .unwrap();
        let mut req = tool_request();
        req.reasoning_effort = Some(ReasoningEffort::High);
        let first = provider
            .generate(
                req.clone(),
                bubblepaw_core::text_callback(|_| panic!("published")),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first.tool_calls.len(), if parallel { 2 } else { 1 });
        assert_eq!(
            (
                first.tool_calls[0].id.as_str(),
                &first.tool_calls[0].arguments
            ),
            ("call_a", &json!({"path": "a"}))
        );
        assert_eq!(first.usage.as_ref().unwrap().reasoning_tokens, Some(6));
        let mut assistant = fixture_message(Role::Assistant, "");
        assistant.tool_calls = first.tool_calls.clone();
        assistant.provider_state = first.provider_state;
        req.messages.push(assistant);
        for call in &first.tool_calls {
            let mut result = fixture_message(Role::Tool, "file contents");
            result.tool_call_id = Some(call.id.clone());
            req.messages.push(result);
        }
        req.disabled_tools = std::mem::take(&mut req.tools);
        assert_eq!(send(&provider, req).await.unwrap().text, "Done.");

        let (sent, second) = (body(&requests, 0), body(&requests, 1));
        assert!(sent.get("tool_choice").is_none() && sent.get("parallel_tool_calls").is_none());
        assert_eq!(sent["reasoning_effort"], "high");
        assert_eq!(
            (&second["tools"], &second["tool_choice"]),
            (&sent["tools"], &json!("none"))
        );
        assert_eq!(
            (
                &second["messages"][2]["reasoning_content"],
                &second["messages"][2]["content"]
            ),
            (&json!("Exact thought. "), &Value::Null)
        );
        assert_eq!(
            second["messages"][2]["tool_calls"][0],
            wire_call("call_a", "read", r#"{"path":"a"}"#)
        );
        if parallel {
            assert_eq!(
                second["messages"][2]["tool_calls"][1],
                wire_call("call_b", "read", r#"{"path":"b"}"#)
            );
        }
        server.abort();
    }

    let ds_payload = json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_cache_hit_tokens":20,"prompt_cache_miss_tokens":7,"completion_tokens":5,"cache_creation_input_tokens":3,"completion_tokens_details":{"reasoning_tokens":2}}});
    let zero_sse = sse(&[
        json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"completion_tokens_details":{"reasoning_tokens":0}}}),
    ]);
    let (base, requests, server) = serve(vec![
        (StatusCode::OK, "application/json", ds_payload.to_string()),
        zero_sse,
        reply(json!({"content": "ok"}), "stop"),
    ])
    .await;
    let provider = chat(base)
        .with_reasoning_fields(json!({"thinking":{"type":"enabled"},"reasoning_effort":"medium"}))
        .unwrap()
        .with_reasoning_replay(BTreeMap::from([(
            "chat-model".into(),
            ReasoningReplay::All,
        )]))
        .unwrap();
    let u = send(&provider, request()).await.unwrap().usage.unwrap();
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_creation_tokens,
            u.reasoning_tokens
        ),
        (27, 5, 20, 3, Some(2))
    );
    assert_eq!(
        send(&provider, request())
            .await
            .unwrap()
            .usage
            .unwrap()
            .reasoning_tokens,
        Some(0)
    );

    let mut req = request();
    let mut assistant = fixture_message(Role::Assistant, "");
    assistant.tool_calls = vec![ToolCall {
        id: "call_a".into(),
        name: "read".into(),
        arguments: json!({"path": "a"}),
    }];
    assistant.provider_state = Some(
        bubblepaw_core::with_provider_state_origin(
            json!({"adapter":"chat-completions","rounds":[]}),
            "chat-completions",
            Some("chat-model"),
            "native",
        )
        .unwrap(),
    );
    req.messages.push(assistant);
    let mut res_msg = fixture_message(Role::Tool, "result");
    res_msg.tool_call_id = Some("call_a".into());
    req.messages.push(res_msg);
    send(&provider, req).await.unwrap();
    assert_eq!(
        body(&requests, 2)["messages"][2],
        json!({"role":"assistant","content":null,"tool_calls":[wire_call("call_a","read",r#"{"path":"a"}"#)]})
    );
    server.abort();
}

#[path = "provider_chat/errors.rs"]
mod errors;
#[path = "provider_chat/finish_reason.rs"]
mod finish_reason;
