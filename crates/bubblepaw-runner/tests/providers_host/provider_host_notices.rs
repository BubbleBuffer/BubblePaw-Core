#[allow(unused_imports)]
use crate::chat_messages;
use axum::{Json, Router, extract::State, http::header, routing::post};
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, Provider, Role, ToolCall,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use chat_messages::uuid_message;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

async fn mock_req(reply: String, msgs: Vec<Message>) -> Value {
    let (is_msg, is_resp) = (
        reply.contains("message_start"),
        reply.contains("response.completed"),
    );
    let reqs = Arc::new(Mutex::new(vec![]));
    let app = Router::new()
        .route(
            "/{*path}",
            post(
                move |State(q): State<Arc<Mutex<Vec<Value>>>>, Json(b): Json<Value>| {
                    let r = reply.clone();
                    async move {
                        q.lock().unwrap().push(b);
                        ([(header::CONTENT_TYPE, "text/event-stream")], r)
                    }
                },
            ),
        )
        .with_state(reqs.clone());
    let (base, srv) = crate::serve(app).await;
    let prov: Box<dyn Provider> = if is_msg {
        Box::new(MessagesProvider::api_key("s", base).unwrap())
    } else if is_resp {
        Box::new(ResponsesProvider::api_key("s", base).unwrap())
    } else {
        Box::new(ChatCompletionsProvider::api_key("s", base).unwrap())
    };
    let req = ModelRequest {
        model: "mock".into(),
        messages: msgs,
        ..Default::default()
    };
    prov.generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    srv.abort();
    reqs.lock().unwrap()[0].clone()
}
fn events(values: &[Value]) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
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
fn history() -> Vec<Message> {
    let mut asst = uuid_message("session", Role::Assistant, "Starting.");
    asst.tool_calls.push(ToolCall {
        id: "call".into(),
        name: "js".into(),
        arguments: json!({"code":"return 1"}),
    });
    let mut res = uuid_message("session", Role::Tool, "1");
    res.tool_call_id = Some("call".into());
    vec![
        notice(),
        uuid_message("session", Role::User, "Do the task"),
        asst,
        res,
        notice(),
    ]
}

#[tokio::test]
async fn notices_preserve_tool_result_adjacency_across_adapters() {
    let ntext = notice().text().into_owned();
    let msg_ev = events(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ]);
    let mut h = history();
    let native = json!([{"type":"thinking","thinking":"Plan.","signature":"sig+/="},{"type":"redacted_thinking","data":"redacted+/="},{"type":"text","text":"Starting."},{"type":"tool_use","id":"call","name":"js","input":{"code":"return 1"}}]);
    let state = json!({"adapter":"anthropic-messages","content":native});
    h[2].provider_state = Some(
        bubblepaw_core::with_provider_state_origin(
            state,
            "anthropic-messages",
            Some("mock"),
            "native",
        )
        .unwrap(),
    );
    let body = mock_req(msg_ev, h).await;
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

    let r_ev = events(&[
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
    ]);
    let r_body = mock_req(r_ev, history()).await;
    let input = r_body["input"].as_array().unwrap();
    assert!(
        input[0]["content"][0]["text"] == ntext && input[1]["content"][0]["text"] == "Do the task"
    );
    assert!(
        input[input.len() - 2]["type"] == "function_call_output"
            && input.last().unwrap()["content"][0]["text"] == ntext
    );

    let c_ev = format!(
        "{}data: [DONE]\n\n",
        events(&[
            json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
        ])
    );
    let c_body = mock_req(
        c_ev,
        vec![notice(), uuid_message("session", Role::User, "Do the task")],
    )
    .await;
    assert!(
        c_body["messages"][1]["content"] == ntext
            && c_body["messages"][2]["content"] == "Do the task"
    );
}
