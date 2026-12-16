use crate::chat_messages::{fixture_message, uuid_message};
use axum::{Router, body::Bytes, extract::State, http::header, routing::post};
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, Provider, Role, ToolCall,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const REMINDER: &str = r#"<harness kind="runtime">live facts</harness>"#;
type Cap = Arc<Mutex<Vec<Vec<u8>>>>;

#[derive(Clone, Copy)]
enum Adapter {
    Chat,
    Messages,
    Responses,
}

fn events(values: &[Value]) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
}

async fn capture(adapter: Adapter, system: &str, msgs: Vec<Message>) -> (Value, Vec<u8>) {
    let reply = match adapter {
        Adapter::Messages => events(&[
            json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]),
        Adapter::Responses => events(&[
            json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        ]),
        Adapter::Chat => format!(
            "{}data: [DONE]\n\n",
            events(&[
                json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
            ])
        ),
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
    let prov: Box<dyn Provider> = match adapter {
        Adapter::Messages => Box::new(MessagesProvider::api_key("s", base).unwrap()),
        Adapter::Responses => Box::new(ResponsesProvider::api_key("s", base).unwrap()),
        Adapter::Chat => Box::new(ChatCompletionsProvider::api_key("s", base).unwrap()),
    };
    let req = ModelRequest {
        model: "mock".into(),
        system_prompt: system.into(),
        messages: msgs,
        ..Default::default()
    };
    prov.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    srv.abort();
    let raw = cap.lock().unwrap()[0].clone();
    (serde_json::from_slice(&raw).unwrap(), raw)
}

fn notice() -> Message {
    let mut m = uuid_message(
        "session",
        Role::User,
        "[host notice]\nprocess:job exited exitCode=0 stdout=8 stderr=0",
    );
    m.origin = Some(MessageOrigin::Generated);
    m
}

fn reminder() -> Message {
    let mut m = fixture_message(Role::User, REMINDER);
    m.origin = Some(MessageOrigin::Generated);
    m
}

fn tool_turn(uuid_ids: bool, state: Option<Value>) -> [Message; 2] {
    let mut a = if uuid_ids {
        uuid_message("session", Role::Assistant, "Starting.")
    } else {
        fixture_message(Role::Assistant, "Starting.")
    };
    a.tool_calls.push(ToolCall {
        id: "call".into(),
        name: "js".into(),
        arguments: json!({"code":"return 1"}),
    });
    a.provider_state = state;
    let mut r = if uuid_ids {
        uuid_message("session", Role::Tool, "1")
    } else {
        fixture_message(Role::Tool, "1")
    };
    r.tool_call_id = Some("call".into());
    [a, r]
}

fn at(raw: &[u8], needle: &str) -> usize {
    raw.windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .expect(needle)
}

#[tokio::test]
async fn notices_preserve_tool_result_adjacency_across_adapters() {
    let ntext = notice().text().into_owned();
    let native = json!([{"type":"thinking","thinking":"Plan.","signature":"sig+/="},{"type":"redacted_thinking","data":"redacted+/="},{"type":"text","text":"Starting."},{"type":"tool_use","id":"call","name":"js","input":{"code":"return 1"}}]);
    let state = bubblepaw_core::with_provider_state_origin(
        json!({"adapter":"anthropic-messages","content":native}),
        "anthropic-messages",
        Some("mock"),
        "native",
    )
    .unwrap();
    let [a, r] = tool_turn(true, Some(state));
    let (body, _) = capture(
        Adapter::Messages,
        "",
        vec![
            notice(),
            uuid_message("session", Role::User, "Do the task"),
            a,
            r,
            notice(),
        ],
    )
    .await;
    let msgs = body["messages"].as_array().unwrap();
    assert!(
        msgs.len() == 3
            && msgs[0]["content"][0]["text"] == ntext
            && msgs[0]["content"][1]["text"] == "Do the task"
    );
    assert_eq!(
        serde_json::to_vec(&msgs[1]["content"]).unwrap(),
        serde_json::to_vec(&native).unwrap()
    );
    assert!(
        msgs[2]["content"][0]["type"] == "tool_result" && msgs[2]["content"][1]["text"] == ntext
    );

    let [ra, rr] = tool_turn(true, None);
    let (r_body, _) = capture(
        Adapter::Responses,
        "",
        vec![
            notice(),
            uuid_message("session", Role::User, "Do the task"),
            ra,
            rr,
            notice(),
        ],
    )
    .await;
    let input = r_body["input"].as_array().unwrap();
    assert!(
        input[0]["content"][0]["text"] == ntext && input[1]["content"][0]["text"] == "Do the task"
    );
    assert!(
        input[input.len() - 2]["type"] == "function_call_output"
            && input.last().unwrap()["content"][0]["text"] == ntext
    );

    let (c_body, _) = capture(
        Adapter::Chat,
        "",
        vec![notice(), uuid_message("session", Role::User, "Do the task")],
    )
    .await;
    assert!(
        c_body["messages"][1]["content"] == ntext
            && c_body["messages"][2]["content"] == "Do the task"
    );
}

#[tokio::test]
async fn messages_and_chat_reminders_preserve_turn_and_tool_adjacency() {
    let enc = serde_json::to_string(REMINDER).unwrap();
    let esc = &enc[1..enc.len() - 1];

    let (sent, raw) = capture(
        Adapter::Messages,
        "System.",
        vec![fixture_message(Role::User, "Do the task"), reminder()],
    )
    .await;
    assert!(!String::from_utf8_lossy(&raw).contains("[host notice]"));
    let msgs = sent["messages"].as_array().unwrap();
    let turn = msgs[0]["content"].as_array().unwrap();
    assert!(
        sent["system"][0]["text"] == "System."
            && msgs.len() == 1
            && msgs[0]["role"] == "user"
            && turn.len() == 2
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
    let [a, tr] = tool_turn(false, Some(st));
    let (sent, raw) = capture(
        Adapter::Messages,
        "System.",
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
            && at(&raw, r#""tool_use_id":"call""#) < at(&raw, esc)
    );

    let [a, tr] = tool_turn(false, None);
    let (sent, raw) = capture(
        Adapter::Chat,
        "System.",
        vec![
            fixture_message(Role::User, "Do the task"),
            a,
            tr,
            reminder(),
        ],
    )
    .await;
    let msgs = sent["messages"].as_array().unwrap();
    assert!(
        sent.get("system").is_none()
            && msgs.len() == 5
            && msgs[0]["content"] == "System."
            && msgs[2]["tool_calls"][0]["id"] == "call"
            && msgs[3]["role"] == "tool"
            && msgs[4]["content"] == REMINDER
            && msgs[4].get("tool_call_id").is_none()
            && at(&raw, r#""tool_call_id":"call""#) < at(&raw, esc)
    );
}
