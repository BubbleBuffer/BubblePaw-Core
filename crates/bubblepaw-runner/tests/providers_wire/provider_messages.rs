use crate::{chat_messages::fixture_message, http_server};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind,
    ReasoningEffort, Role, ToolDefinition, provider_error_retryable,
};
use bubblepaw_runner::provider::{MessagesProvider, decision_error_usage, provider_retry_after};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
struct Fixture {
    replies: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn serve(
    replies: Vec<(StatusCode, Value)>,
) -> (String, Fixture, tokio::task::JoinHandle<()>) {
    let fixture = Fixture {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::default(),
    };
    let app = Router::new()
        .route(
            "/v1/messages",
            post(|State(state): State<Fixture>, headers: HeaderMap, Json(body): Json<Value>| async move {
                state.requests.lock().unwrap().push((headers, body));
                let (status, payload) =
                    state.replies.lock().unwrap().pop_front().expect("unexpected retry");
                (status, [("retry-after", "3")], Json(payload)).into_response()
            }),
        )
        .with_state(fixture.clone());
    let (base, task) = http_server::serve(app).await;
    (format!("{base}/v1"), fixture, task)
}

async fn serve_events(events: Vec<Value>) -> (String, Fixture, tokio::task::JoinHandle<()>) {
    let fixture = Fixture {
        replies: Arc::default(),
        requests: Arc::default(),
    };
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                move |State(state): State<Fixture>, headers: HeaderMap, Json(req): Json<Value>| {
                    let body = body.clone();
                    async move {
                        state.requests.lock().unwrap().push((headers, req));
                        ([("content-type", "text/event-stream")], body)
                    }
                },
            ),
        )
        .with_state(fixture.clone());
    let (base, task) = http_server::serve(app).await;
    (format!("{base}/v1"), fixture, task)
}

/// Writes the events as one event stream, then closes the socket with no
/// terminal event after them. The request is read in full so the close is clean.
async fn serve_cut_events(events: Vec<Value>) -> (String, tokio::task::JoinHandle<()>) {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut req = vec![0; length];
        socket.read_exact(&mut req).await.unwrap();
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}"
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
    });
    (base, task)
}

fn api(base: impl Into<String>) -> MessagesProvider {
    MessagesProvider::api_key("synthetic-key", base).unwrap()
}

async fn send(provider: &MessagesProvider, req: ModelRequest) -> anyhow::Result<ModelResponse> {
    provider
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
}

async fn send_with(
    provider: &MessagesProvider,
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

fn request() -> ModelRequest {
    ModelRequest {
        model: "claude-haiku-5-5".into(),
        system_prompt: "Summarize the result.".into(),
        messages: vec![fixture_message(Role::User, "Read a and b.")],
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            read_only: true,
            approval: Default::default(),
        }],
        ..Default::default()
    }
}

fn payload(content: Value, stop: &str) -> Value {
    json!({"type":"message","role":"assistant","content":content,"stop_reason":stop,"usage":{"input_tokens":10,"output_tokens":4,"cache_read_input_tokens":20,"cache_creation_input_tokens":30}})
}

#[path = "provider_messages/decisions.rs"]
mod decisions;
#[path = "provider_messages/errors.rs"]
mod errors;
#[path = "provider_messages/malformed.rs"]
mod malformed;
#[path = "provider_messages/streams.rs"]
mod streams;
#[path = "provider_messages/submission.rs"]
mod submission;

#[tokio::test]
async fn parallel_tools_and_thinking_round_trip_preserve_native_content() {
    let content = json!([
        {"type":"thinking","thinking":"I should read both.","signature":"synthetic-sig","extra":{"untouched":true}},
        {"type":"redacted_thinking","data":"synthetic-redacted"},
        {"type":"text","text":"Reading."},
        {"type":"tool_use","id":"a","name":"read","input":{"path":"a"}},
        {"type":"tool_use","id":"b","name":"read","input":{"path":"b"}},
        {"type":"text","text":" And waiting."}
    ]);
    let (base, fixture, server) = serve(vec![
        (StatusCode::OK, payload(content.clone(), "tool_use")),
        (
            StatusCode::OK,
            payload(json!([{"type":"text","text":"Done."}]), "end_turn"),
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
    assert_eq!(*output.lock().unwrap(), "Reading. And waiting.");
    assert_eq!(first.tool_calls.len(), 2);
    assert_eq!(first.tool_calls[1].arguments, json!({"path":"b"}));
    let u = first.usage.as_ref().unwrap();
    assert_eq!((u.input_tokens, u.output_tokens), (60, 4));
    assert_eq!((u.cache_read_tokens, u.cache_creation_tokens), (20, 30));
    assert_eq!(u.reasoning_tokens, None);
    let compact = first.provider_state.as_ref().unwrap();
    assert!(
        compact["content"][2].get("text").is_none() && compact["content"][3].get("input").is_none()
    );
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

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let (headers, body) = &requests[0];
    assert_eq!(headers["x-api-key"], "synthetic-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-opencode-session"], "explicit-session");
    assert_eq!(
        requests[1].0["x-opencode-session"],
        headers["x-opencode-session"]
    );
    assert!(!headers.contains_key("authorization"));
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert_eq!(body["thinking"], json!({"type":"adaptive"}));
    assert_eq!(body["output_config"], json!({"effort":"low"}));
    assert_eq!(body["max_tokens"], 128000);
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"][0]["text"], "Summarize the result.");
    assert_eq!(body["system"].as_array().unwrap().len(), 1);
    let first_msg = &body["messages"][0]["content"];
    assert_eq!(first_msg[0]["text"], "Additional system guidance.");
    assert_eq!(first_msg[1]["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(
        body["tools"][0]["input_schema"],
        request().tools[0].input_schema
    );
    assert_eq!(body["tool_choice"], json!({"type":"auto"}));
    for name in ["temperature", "top_p", "top_k"] {
        assert!(body.get(name).is_none());
    }
    let second_body = &requests[1].1;
    assert_eq!(second_body["tools"], body["tools"]);
    assert_eq!(second_body["tool_choice"], json!({"type":"none"}));
    assert_eq!(second_body["messages"][0], body["messages"][0]);
    assert_eq!(second_body["messages"][1]["content"], content);
    assert_eq!(
        second_body["messages"][2],
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"file a","is_error":false},{"type":"tool_result","tool_use_id":"b","content":"file b missing","is_error":true,"cache_control":{"type":"ephemeral"}}]})
    );
    assert_eq!(second_body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(second_body["max_tokens"], 222);
    server.abort();
}

#[tokio::test]
async fn summaries_omit_tools_and_rebuilt_history_preserves_assistant_start() {
    let text = "x".repeat(70_000);
    let content = json!([{"type":"thinking","thinking":"Earlier reasoning.","signature":"synthetic-signature"},{"type":"text","text":"Earlier summary."}]);
    let (base, fixture, server) = serve(vec![
        (StatusCode::OK, json!({"content":[{"type":"text","text":text}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}})),
        (StatusCode::OK, payload(json!([{"type":"text","text":"Continued."}]), "end_turn")),
    ])
    .await;
    let provider = api(base).with_opencode_route();

    let mut summary_req = request();
    summary_req.tools.clear();
    summary_req.messages[0].session_id.clear();
    summary_req.messages[0].id.clear();
    summary_req.max_output_tokens = Some(1);
    let summary = send(&provider, summary_req).await.unwrap();
    assert_eq!(summary.text, text);
    let usage = summary.usage.unwrap();
    assert_eq!(
        (usage.cache_read_tokens, usage.cache_creation_tokens),
        (0, 0)
    );

    let mut rebuilt = request();
    let mut assistant = fixture_message(Role::Assistant, "Earlier summary.");
    assistant.provider_state = Some(json!({"adapter":"anthropic-messages","content":content}));
    rebuilt.messages.insert(0, assistant);
    send(&provider, rebuilt).await.unwrap();

    let requests = fixture.requests.lock().unwrap();
    assert!(uuid::Uuid::parse_str(requests[0].0["x-opencode-session"].to_str().unwrap()).is_ok());
    assert!(requests[0].1.get("tools").is_none() && requests[0].1.get("tool_choice").is_none());
    assert_eq!(requests[0].1["max_tokens"], 1);
    assert_eq!(requests[1].1["messages"][0]["role"], "assistant");
    assert_eq!(requests[1].1["messages"][0]["content"], content);
    assert_eq!(
        requests[1].1["messages"][1]["content"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert_eq!(requests[1].0["x-opencode-session"], "fixture-session");
    server.abort();
}

#[tokio::test]
async fn messages_effort_override_and_plain_anthropic_session_header_omission() {
    let efforts = [
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ];
    let replies = efforts
        .iter()
        .map(|_| {
            (
                StatusCode::OK,
                payload(json!([{"type":"text","text":"Result."}]), "end_turn"),
            )
        })
        .collect();
    let (base, fixture, server) = serve(replies).await;
    let provider = api(base);
    for effort in efforts {
        let mut req = request();
        req.reasoning_effort = Some(effort);
        send(&provider, req).await.unwrap();
    }
    let requests = fixture.requests.lock().unwrap();
    assert!(!requests[0].0.contains_key("x-opencode-session"));
    for ((_, body), effort) in requests.iter().zip(efforts) {
        assert_eq!(
            (&body["output_config"]["effort"], &body["thinking"]),
            (&json!(effort.as_str()), &json!({"type":"adaptive"}))
        );
        for name in ["temperature", "top_p", "top_k"] {
            assert!(body.get(name).is_none());
        }
    }
    server.abort();
}

// Explicit opt-in acceptance probes. Never run by ordinary workspace gates.
fn live_provider() -> Option<MessagesProvider> {
    let Ok(key) = std::env::var("OPENCODE_API_KEY") else {
        println!("skipped: OPENCODE_API_KEY not set");
        return None;
    };
    Some(MessagesProvider::api_key(key, "https://opencode.ai/zen/go/v1").unwrap())
}

#[tokio::test]
#[ignore = "Makes one paid live model request; opt in explicitly"]
async fn live_summary_smoke() {
    let Some(provider) = live_provider() else {
        return;
    };
    let response = send(
        &provider,
        ModelRequest {
            model: "claude-haiku-5-5".into(),
            session_id: uuid::Uuid::new_v4().to_string(),
            system_prompt: "Summarize the user's note in one short sentence.".into(),
            messages: vec![fixture_message(
                Role::User,
                "The Messages adapter supports native tools and preserves thinking blocks.",
            )],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!response.text.trim().is_empty() && response.tool_calls.is_empty());
}

#[tokio::test]
#[ignore = "Makes two paid live model requests with one local tool round trip; opt in explicitly"]
async fn live_tool_smoke() {
    let Some(provider) = live_provider() else {
        return;
    };
    let mut req = ModelRequest {
        model: "claude-haiku-5-5".into(),
        session_id: uuid::Uuid::new_v4().to_string(),
        system_prompt: "Call the echo tool exactly once with text messages-smoke-ok. Once you receive its result, reply with that result and make no further calls.".into(),
        messages: vec![fixture_message(Role::User, "Run the echo check now.")],
        tools: vec![ToolDefinition {
            name: "echo".into(),
            description: "Return the supplied text unchanged.".into(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
            read_only: true,
            approval: Default::default(),
        }],
        ..Default::default()
    };
    let first = send(&provider, req.clone()).await.unwrap();
    let call = &first.tool_calls[0];
    let echoed = call.arguments["text"].as_str().expect("echo needs text");
    assert_eq!(
        (first.tool_calls.len(), call.name.as_str(), echoed),
        (1, "echo", "messages-smoke-ok")
    );
    let mut result = fixture_message(Role::Tool, echoed);
    result.tool_call_id = Some(call.id.clone());
    let mut assistant = fixture_message(Role::Assistant, &first.text);
    assistant.tool_calls = first.tool_calls;
    assistant.provider_state = first.provider_state;
    req.messages.extend([assistant, result]);
    let second = send(&provider, req).await.unwrap();
    assert!(second.tool_calls.is_empty() && second.text.contains("messages-smoke-ok"));
}
