#[allow(unused_imports)]
use crate::chat_messages;
use axum::{Router, body::Bytes, extract::State, http::header, routing::post};
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, Provider, Role, ToolCall,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider};
use chat_messages::fixture_message;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const REMINDER: &str = r#"<harness kind="runtime">live facts</harness>"#;
type Cap = Arc<Mutex<Vec<Vec<u8>>>>;

fn reminder() -> Message {
    let mut m = fixture_message(Role::User, REMINDER);
    m.origin = Some(MessageOrigin::Generated);
    m
}
fn tool_turn(state: Option<Value>) -> [Message; 2] {
    let mut a = fixture_message(Role::Assistant, "Starting.");
    a.tool_calls = vec![ToolCall {
        id: "call".into(),
        name: "js".into(),
        arguments: json!({"code":"return 1"}),
    }];
    a.provider_state = state;
    let mut r = fixture_message(Role::Tool, "1");
    r.tool_call_id = Some("call".into());
    [a, r]
}
fn at(raw: &[u8], needle: &str) -> usize {
    raw.windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .expect(needle)
}
async fn capture(messages_mode: bool, msgs: Vec<Message>) -> (Value, Vec<u8>) {
    let reply = if messages_mode {
        [
            json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ].iter().map(|e| format!("data: {e}\n\n")).collect()
    } else {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
        )
    };
    let cap: Cap = Arc::default();
    let app = Router::new()
        .route(
            "/{*path}",
            post(move |State(c): State<Cap>, bytes: Bytes| {
                let r = reply.clone();
                async move {
                    c.lock().unwrap().push(bytes.to_vec());
                    ([(header::CONTENT_TYPE, "text/event-stream")], r)
                }
            }),
        )
        .with_state(cap.clone());
    let (base, srv) = crate::serve(app).await;
    let prov: Box<dyn Provider> = if messages_mode {
        Box::new(MessagesProvider::api_key("s", base).unwrap())
    } else {
        Box::new(ChatCompletionsProvider::api_key("s", base).unwrap())
    };
    let req = ModelRequest {
        model: "mock".into(),
        system_prompt: "System.".into(),
        messages: msgs,
        ..Default::default()
    };
    prov.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    srv.abort();
    let raw = cap.lock().unwrap()[0].clone();
    assert!(!String::from_utf8_lossy(&raw).contains("[host notice]"));
    (serde_json::from_slice(&raw).unwrap(), raw)
}

#[tokio::test]
async fn messages_and_chat_reminders_preserve_turn_and_tool_adjacency() {
    let enc = serde_json::to_string(REMINDER).unwrap();
    let esc = &enc[1..enc.len() - 1];

    let (sent, raw) = capture(
        true,
        vec![fixture_message(Role::User, "Do the task"), reminder()],
    )
    .await;
    let msgs = sent["messages"].as_array().unwrap();
    assert!(sent["system"][0]["text"] == "System." && msgs.len() == 1 && msgs[0]["role"] == "user");
    let turn = msgs[0]["content"].as_array().unwrap();
    assert!(
        turn.len() == 2
            && turn[0]["text"] == "Do the task"
            && turn[1]["text"] == REMINDER
            && at(&raw, "Do the task") < at(&raw, esc)
    );

    let native = json!([{"type":"text","text":"Starting."},{"type":"tool_use","id":"call","name":"js","input":{"code":"return 1"}}]);
    let st = bubblepaw_core::with_provider_state_origin(
        json!({"adapter":"anthropic-messages","content":native}),
        "anthropic-messages",
        Some("mock"),
        "native",
    )
    .unwrap();
    let [a, tr] = tool_turn(Some(st));
    let (sent, raw) = capture(
        true,
        vec![
            fixture_message(Role::User, "Do the task"),
            a,
            tr,
            reminder(),
        ],
    )
    .await;
    let turn = sent["messages"][2]["content"].as_array().unwrap();
    assert!(
        turn[0]
            == json!({"type":"tool_result","tool_use_id":"call","content":"1","is_error":false})
            && turn[1]["text"] == REMINDER
    );
    assert!(at(&raw, r#""tool_use_id":"call""#) < at(&raw, esc));

    let [a, tr] = tool_turn(None);
    let (sent, raw) = capture(
        false,
        vec![
            fixture_message(Role::User, "Do the task"),
            a,
            tr,
            reminder(),
        ],
    )
    .await;
    let msgs = sent["messages"].as_array().unwrap();
    assert!(sent.get("system").is_none() && msgs.len() == 5 && msgs[0]["content"] == "System.");
    assert!(
        msgs[2]["tool_calls"][0]["id"] == "call"
            && msgs[3]["role"] == "tool"
            && msgs[4]["content"] == REMINDER
    );
    assert!(
        msgs[4].get("tool_call_id").is_none()
            && at(&raw, r#""tool_call_id":"call""#) < at(&raw, esc)
    );
}
