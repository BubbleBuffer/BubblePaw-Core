use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, JsonSchema, Message, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, ReasoningEffort, ReasoningReplay, Role, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolRegistry, ToolResult,
};
use bubblepaw_runner::provider::{
    ChatCompletionsProvider, ProviderRegistry, RetryPolicy, decision_error_usage,
    provider_retry_after,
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

#[allow(unused_imports)]
use crate::{chat_messages::fixture_message, http_server, worker_jobs};

type Captured = Arc<Mutex<Vec<(HeaderMap, Vec<u8>)>>>;
type Reply = (StatusCode, &'static str, String);
type Replies = Arc<Mutex<VecDeque<Reply>>>;

#[derive(Clone)]
struct Fixture {
    requests: Captured,
    replies: Replies,
}

async fn capture_server() -> (String, Captured, tokio::task::JoinHandle<()>) {
    let captured: Captured = Arc::default();
    let app = Router::new()
        .route(
            "/chat/completions",
            post(|State(captured): State<Captured>, headers: HeaderMap, bytes: Bytes| async move {
                captured.lock().unwrap().push((headers, bytes.to_vec()));
                axum::Json(json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
            }),
        )
        .with_state(captured.clone());
    let (base, server) = http_server::serve(app).await;
    (base, captured, server)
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
                |State(fixture): State<Fixture>, headers: HeaderMap, bytes: Bytes| async move {
                    fixture
                        .requests
                        .lock()
                        .unwrap()
                        .push((headers, bytes.to_vec()));
                    let (status, mime, body) = fixture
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
        json!({"choices":[{"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":5}})
            .to_string(),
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

async fn send(
    provider: &ChatCompletionsProvider,
    req: ModelRequest,
) -> anyhow::Result<ModelResponse> {
    provider
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    provider: &ChatCompletionsProvider,
    req: ModelRequest,
    sink: &Arc<Mutex<String>>,
) -> anyhow::Result<ModelResponse> {
    let sink = sink.clone();
    provider
        .generate(
            req,
            bubblepaw_core::text_callback(move |t| sink.lock().unwrap().push_str(t)),
            CancellationToken::new(),
        )
        .await
}

fn message(role: Role, content: &str) -> Message {
    fixture_message(role, content)
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "chat-model".into(),
        system_prompt: "System.".into(),
        messages: vec![message(Role::User, "Hello.")],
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
    json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}})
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

#[path = "provider_chat/errors.rs"]
mod errors;
#[path = "provider_chat/malformed.rs"]
mod malformed;
#[path = "provider_chat/replay.rs"]
mod replay;

#[tokio::test]
async fn fragmented_single_and_parallel_calls_have_native_result_round_trips() {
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
            reply(json!({"content":"Done."}), "stop"),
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
                bubblepaw_core::text_callback(|_| panic!("tool-only text published")),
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
            ("call_a", &json!({"path":"a"}))
        );
        assert_eq!(first.usage.as_ref().unwrap().reasoning_tokens, Some(6));
        let fields = &first.provider_state.as_ref().unwrap()["message_fields"];
        assert_eq!(fields["reasoning_content"], "Exact thought. ");
        assert!(fields.get("tool_calls").is_none());

        let mut assistant = message(Role::Assistant, "");
        assistant.tool_calls = first.tool_calls.clone();
        assistant.provider_state = first.provider_state;
        req.messages.push(assistant);
        for call in &first.tool_calls {
            let mut result = message(Role::Tool, "file contents");
            result.tool_call_id = Some(call.id.clone());
            req.messages.push(result);
        }
        req.disabled_tools = std::mem::take(&mut req.tools);
        assert_eq!(send(&provider, req).await.unwrap().text, "Done.");

        let sent = body(&requests, 0);
        assert_eq!(
            sent["tools"][0],
            json!({"type":"function","function":{"name":"read","description":"Read a file","parameters":tool_request().tools[0].input_schema}})
        );
        assert!(sent.get("tool_choice").is_none() && sent.get("parallel_tool_calls").is_none());
        assert_eq!(sent["reasoning_effort"], "high");
        assert_eq!(
            requests.lock().unwrap()[0].0["authorization"],
            "Bearer synthetic-key"
        );
        let second = body(&requests, 1);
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
        assert_eq!(
            second["messages"][3],
            json!({"role":"tool","content":"file contents","tool_call_id":"call_a"})
        );
        if parallel {
            assert_eq!(
                second["messages"][2]["tool_calls"][1],
                wire_call("call_b", "read", r#"{"path":"b"}"#)
            );
            assert_eq!(second["messages"][4]["tool_call_id"], "call_b");
        }
        server.abort();
    }
}

#[tokio::test]
async fn deepseek_usage_fallback_zero_reasoning_and_empty_replay_rounds() {
    let payload = json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_cache_hit_tokens":20,"prompt_cache_miss_tokens":7,"completion_tokens":5,"cache_creation_input_tokens":3,"completion_tokens_details":{"reasoning_tokens":2}}});
    let zero_sse = sse(&[
        json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"completion_tokens_details":{"reasoning_tokens":0}}}),
    ]);
    let (base, requests, server) = serve(vec![
        (StatusCode::OK, "application/json", payload.to_string()),
        zero_sse,
        reply(json!({"content":"ok"}), "stop"),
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
    let usage = send(&provider, request()).await.unwrap().usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
            usage.reasoning_tokens
        ),
        (27, 5, 20, 3, Some(2))
    );
    assert_eq!(
        (
            &body(&requests, 0)["reasoning_effort"],
            &body(&requests, 0)["thinking"]
        ),
        (&json!("medium"), &json!({"type":"enabled"}))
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
    let mut assistant = message(Role::Assistant, "");
    assistant.tool_calls = vec![ToolCall {
        id: "call_a".into(),
        name: "read".into(),
        arguments: json!({"path":"a"}),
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
    let mut result = message(Role::Tool, "result");
    result.tool_call_id = Some("call_a".into());
    req.messages.push(result);
    send(&provider, req).await.unwrap();
    let sent = body(&requests, 2);
    assert_eq!(
        sent["messages"][1],
        json!({"role":"user","content":"Hello."})
    );
    assert_eq!(
        sent["messages"][2],
        json!({"role":"assistant","content":null,"tool_calls":[wire_call("call_a","read",r#"{"path":"a"}"#)]})
    );
    assert_eq!(
        sent["messages"][3],
        json!({"role":"tool","content":"result","tool_call_id":"call_a"})
    );
    assert!(sent.get("tools").is_none());
    server.abort();
}

// Freeze the actual HTTP body bytes before the adapter gains tools. These literals
// deliberately do not pass through JSON serialization or Value comparison.
#[tokio::test]
async fn no_tools_request_body_bytes_and_opencode_session_header_are_scoped() {
    let (base, captured, server) = capture_server().await;
    let ordinary = chat(&base);
    let replay = chat(&base)
        .with_reasoning_replay(BTreeMap::from([(
            "chat-model".into(),
            ReasoningReplay::All,
        )]))
        .unwrap();
    let opencode = chat(&base).with_opencode_route();
    let mut history = request();
    let mut assistant = message(Role::Assistant, "Prior.");
    assistant.provider_state = Some(json!({"reasoning_content":"Exact reasoning."}));
    history.messages.push(assistant);
    let mut capped = request();
    capped.max_output_tokens = Some(42);
    let mut structured = request();
    structured.output_schema = Some(JsonSchema::new("answer", json!({"type":"object","additionalProperties":false,"properties":{"answer":{"type":"string"}},"required":["answer"]})).unwrap());
    for (provider, req) in [
        (&ordinary, request()),
        (&ordinary, history.clone()),
        (&replay, history),
        (&ordinary, capped),
        (&ordinary, structured),
        (&opencode, request()),
    ] {
        send(provider, req).await.unwrap();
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
    assert_eq!(requests.len(), expected.len());
    for (idx, ((headers, actual), expected)) in requests.iter().zip(expected).enumerate() {
        assert_eq!(actual.as_slice(), *expected);
        assert_eq!(headers["authorization"], "Bearer synthetic-key");
        assert_eq!(headers.contains_key("x-opencode-session"), idx == 5);
    }
    server.abort();
}
