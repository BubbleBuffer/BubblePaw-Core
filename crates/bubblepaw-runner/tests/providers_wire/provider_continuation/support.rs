use axum::{
    Json, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use bubblepaw_core::{
    Message, ModelRequest, Provider, Role, StreamCallback, StreamEvent, ToolDefinition,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub const PROMPT: &str = "Continue exactly where you stopped.";

#[derive(Clone, Copy)]
pub enum Api {
    Messages,
    Responses,
    Chat,
}

impl Api {
    pub fn provider(&self, base: String) -> Arc<dyn Provider> {
        match self {
            Api::Messages => Arc::new(MessagesProvider::api_key("synthetic-key", base).unwrap()),
            Api::Responses => Arc::new(ResponsesProvider::api_key("synthetic-key", base).unwrap()),
            Api::Chat => Arc::new(ChatCompletionsProvider::api_key("synthetic-key", base).unwrap()),
        }
    }
}

#[derive(Clone, Default)]
pub struct Mock {
    pub replies: Arc<Mutex<VecDeque<String>>>,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

async fn handle(State(mock): State<Mock>, Json(body): Json<Value>) -> Response {
    mock.requests.lock().unwrap().push(body);
    let reply = mock.replies.lock().unwrap().pop_front().unwrap_or_default();
    ([(header::CONTENT_TYPE, "text/event-stream")], reply).into_response()
}

pub async fn start(replies: Vec<String>) -> (String, Mock) {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::default(),
    };
    let app = Router::new()
        .route("/messages", post(handle))
        .route("/chat/completions", post(handle))
        .route("/responses", post(handle))
        .with_state(mock.clone());
    let (base, _task) = super::super::http_server::serve(app).await;
    (base, mock)
}

pub fn sse(values: &[Value]) -> String {
    values
        .iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect()
}

pub fn chat_sse(values: &[Value]) -> String {
    format!("{}data: [DONE]\n\n", sse(values))
}

pub fn user(text: &str) -> Message {
    Message {
        id: "fixture-message".into(),
        session_id: "fixture-session".into(),
        role: Role::User,
        content: bubblepaw_core::text_blocks(text),
        ..Default::default()
    }
}

pub fn request(model: &str, max_output_tokens: Option<u32>) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system_prompt: "test".into(),
        messages: vec![user("Write the answer.")],
        max_output_tokens,
        ..Default::default()
    }
}

pub fn workspace_read_tool() -> ToolDefinition {
    ToolDefinition {
        approval: Default::default(),
        name: "workspace_read".into(),
        description: "read".into(),
        read_only: true,
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    }
}

pub fn noop() -> StreamCallback {
    Arc::new(|_: StreamEvent| {})
}

pub fn occurrences(value: &Value, needle: &str) -> usize {
    value.to_string().matches(needle).count()
}

pub fn messages_reply(text: &str, stop: &str, output: u64) -> String {
    sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":output}}),
        json!({"type":"message_stop"}),
    ])
}

pub fn messages_cut_in_tool(text: &str) -> String {
    sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_cut","name":"workspace_read","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_sequence":null},"usage":{"output_tokens":60}}),
        json!({"type":"message_stop"}),
    ])
}

pub fn messages_blocks(blocks: &[Value], stop: &str) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
    ];
    for (index, block) in blocks.iter().enumerate() {
        match block["type"].as_str().unwrap() {
            "thinking" => {
                let mut start = block.clone();
                start["thinking"] = json!("");
                start["signature"] = json!("");
                events.push(
                    json!({"type":"content_block_start","index":index,"content_block":start}),
                );
                events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":block["thinking"]}}));
                events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":block["signature"]}}));
            }
            "text" => {
                events.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
                events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":block["text"]}}));
            }
            _ => events
                .push(json!({"type":"content_block_start","index":index,"content_block":block})),
        }
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":5}}));
    events.push(json!({"type":"message_stop"}));
    sse(&events)
}

pub fn responses_cut(text: &str, output: Value) -> String {
    sse(&[
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":output,"usage":{"input_tokens":5,"output_tokens":30}}}),
    ])
}

pub fn responses_done(text: &str) -> String {
    sse(&[
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":6,"output_tokens":4}}}),
    ])
}

pub fn chat_cut(text: &str) -> String {
    chat_sse(&[
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":40,"completion_tokens_details":{"reasoning_tokens":0}}}),
    ])
}

pub fn chat_done(text: &str) -> String {
    chat_sse(&[
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":2}}}),
    ])
}

pub fn chat_reasoning(reasoning: &str, text: &str, finish: &str) -> String {
    chat_sse(&[
        json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning}}]}),
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
        json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}),
    ])
}

pub fn without_usage(reply: String) -> String {
    reply
        .lines()
        .map(|line| {
            if let Some(payload) = line.strip_prefix("data: ")
                && let Ok(mut value) = serde_json::from_str::<Value>(payload)
            {
                value.as_object_mut().unwrap().remove("usage");
                if let Some(response) = value.get_mut("response").and_then(Value::as_object_mut) {
                    response.remove("usage");
                }
                if let Some(message) = value.get_mut("message").and_then(Value::as_object_mut) {
                    message.remove("usage");
                }
                return format!("data: {value}");
            }
            line.into()
        })
        .collect::<Vec<String>>()
        .join("\n")
        + "\n"
}
