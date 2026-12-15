use crate::http_server;
use async_trait::async_trait;
use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use bubblepaw_core::{
    Harness, HarnessConfig, Provider, RunOptions, Store, Tool, ToolContext, ToolDefinition,
    ToolRegistry, ToolResult,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Copy)]
enum Wire {
    Chat,
    Responses,
    Messages,
}

impl Wire {
    fn model(self) -> &'static str {
        match self {
            Self::Chat => "synthetic-reasoner",
            Self::Responses => "gpt-6-luna",
            Self::Messages => "claude-haiku-5-5",
        }
    }

    fn provider(self, base: String) -> Arc<dyn Provider> {
        match self {
            Self::Chat => {
                Arc::new(ChatCompletionsProvider::api_key("synthetic-key", base).unwrap())
            }
            Self::Responses => Arc::new(ResponsesProvider::api_key("synthetic-key", base).unwrap()),
            Self::Messages => Arc::new(MessagesProvider::api_key("synthetic-key", base).unwrap()),
        }
    }

    fn enforced_choice(self) -> Value {
        match self {
            Self::Chat | Self::Responses => json!("none"),
            Self::Messages => json!({"type": "none"}),
        }
    }

    fn reply(self, call_n: Option<usize>, text: &str) -> String {
        let mut s: String = match (self, call_n) {
            (Self::Chat, Some(n)) => [
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":format!("call-{n}"),"type":"function","function":{"name":"count","arguments":"{}"}}]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
            (Self::Chat, None) => [
                json!({"choices":[{"index":0,"delta":{"content":text}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
            (Self::Responses, Some(n)) => {
                let c = json!({"type":"function_call","call_id":format!("call-{n}"),"name":"count","arguments":"{}"});
                [
                    json!({"type":"response.output_item.done","output_index":0,"item":c}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[c],"usage":{"input_tokens":6,"output_tokens":4}}}),
                ]
                .iter()
                .map(|v| format!("data: {v}\n\n"))
                .collect()
            }
            (Self::Responses, None) => [
                json!({"type":"response.output_text.delta","delta":text}),
                json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"msg-1","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}],"usage":{"input_tokens":6,"output_tokens":4}}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
            (Self::Messages, Some(n)) => [
                json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":format!("toolu-{n}"),"name":"count","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
            (Self::Messages, None) => [
                json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
        };
        if matches!(self, Self::Chat) {
            s.push_str("data: [DONE]\n\n");
        }
        s
    }
}

#[derive(Clone, Default)]
struct Mock {
    replies: Arc<Mutex<VecDeque<String>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

#[derive(Default)]
struct Count(AtomicUsize);
#[async_trait]
impl Tool for Count {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: "count".into(),
            description: "count invocations".into(),
            read_only: true,
            input_schema: json!({"type": "object"}),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> anyhow::Result<ToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text("counted"))
    }
}

async fn budget_run(wire: Wire, ignore: bool) -> Vec<Value> {
    let mut replies = vec![wire.reply(Some(1), "")];
    if ignore {
        replies.push(wire.reply(Some(2), ""));
    }
    replies.push(wire.reply(None, "done"));
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        bodies: Arc::default(),
    };
    let h = |State(m): State<Mock>, Json(b): Json<Value>| async move {
        m.bodies.lock().unwrap().push(b);
        let r = m.replies.lock().unwrap().pop_front().unwrap_or_default();
        ([(header::CONTENT_TYPE, "text/event-stream")], r).into_response()
    };
    let app = Router::new()
        .route("/messages", post(h))
        .route("/chat/completions", post(h))
        .route("/responses", post(h))
        .with_state(mock.clone());
    let (base, srv) = http_server::serve(app).await;
    let count = Arc::new(Count::default());
    let mut registry = ToolRegistry::new();
    registry.register(count.clone()).unwrap();
    let store = Store::in_memory().unwrap();
    let session = store.create_session("tools off wire").unwrap();
    let harness = Harness::new(
        store,
        wire.provider(base),
        registry,
        HarnessConfig {
            system_prompt: "test".into(),
            ..Default::default()
        },
    );
    let run = harness
        .prompt(
            &session.id,
            "work",
            RunOptions {
                model: Some(wire.model().into()),
                max_tool_calls: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    srv.abort();
    mock.bodies.lock().unwrap().clone()
}

#[tokio::test]
async fn tools_off_reminder_is_honoured_or_enforced() {
    for wire in [Wire::Chat, Wire::Responses, Wire::Messages] {
        for ignore in [false, true] {
            let bodies = budget_run(wire, ignore).await;
            assert!(bodies[0]["tools"].as_array().is_some_and(|t| !t.is_empty()));
            assert_eq!(bodies[1]["tools"], bodies[0]["tools"]);
            assert_eq!(bodies[1].get("tool_choice"), bodies[0].get("tool_choice"));
            assert!(
                bodies[1]
                    .to_string()
                    .contains("Tool calls are unavailable for the rest of this run")
            );
            if ignore {
                assert_eq!(bodies.len(), 3);
                assert_eq!(bodies[2]["tools"], bodies[0]["tools"]);
                assert_eq!(bodies[2]["tool_choice"], wire.enforced_choice());
            } else {
                assert_eq!(bodies.len(), 2);
            }
        }
    }
}
