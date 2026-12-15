use crate::http_server;
use anyhow::{Result, ensure};
use async_trait::async_trait;
use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use bubblepaw_core::{
    ContextPreparation, Harness, HarnessConfig, Message, Provider, Role, RunOptions, Store, Tool,
    ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const TOOL_ROUNDS: usize = 3;

#[derive(Clone, Copy)]
enum Kind {
    Messages,
    Responses,
    Chat,
}

impl Kind {
    fn model(self) -> &'static str {
        match self {
            Self::Messages => "claude-haiku-5-5",
            Self::Responses => "gpt-6-luna",
            Self::Chat => "synthetic-chat-reasoner",
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::Messages => "content",
            Self::Responses => "items",
            Self::Chat => "message_fields",
        }
    }

    fn opaque(self, round: usize) -> Value {
        let s = format!("round-{round} +/== 猫🐾\n\t\\\" ").repeat(32);
        match self {
            Self::Messages => json!([
                {"type":"thinking","thinking":format!("Plan {round}"), "signature":s},
                {"type":"redacted_thinking","data":format!("redacted-{s}")}
            ]),
            Self::Responses => {
                json!([{"type":"reasoning","id":format!("rs-{round}"),"encrypted_content":s,"summary":[]}])
            }
            Self::Chat => json!({"reasoning_content": s}),
        }
    }

    fn blocks(self, round: usize) -> Vec<Value> {
        let mut blocks = self.opaque(round).as_array().unwrap().clone();
        let text = if round == TOOL_ROUNDS {
            "done".into()
        } else {
            format!("Call {round}")
        };
        match self {
            Self::Messages => {
                blocks.push(json!({"type":"text","text":text}));
                if round < TOOL_ROUNDS {
                    blocks.push(json!({"type":"tool_use","id":format!("call-{round}"),"name":"echo","input":{"round":round}}));
                }
            }
            Self::Responses => {
                blocks.push(json!({"type":"message","id":format!("msg-{round}"),"role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}));
                if round < TOOL_ROUNDS {
                    blocks.push(json!({"type":"function_call","id":format!("fc-{round}"),"call_id":format!("call-{round}"),"name":"echo","arguments":format!("{{\"round\":{round}}}")}));
                }
            }
            Self::Chat => unreachable!(),
        }
        blocks
    }

    fn reply(self, round: usize) -> String {
        let text = if round == TOOL_ROUNDS {
            "done".into()
        } else {
            format!("Call {round}")
        };
        let events = match self {
            Self::Messages => {
                let mut ev = vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":8,"output_tokens":1}}}),
                ];
                for (i, b) in self.blocks(round).into_iter().enumerate() {
                    let mut start = b.clone();
                    let delta = match b["type"].as_str().unwrap() {
                        "thinking" => {
                            start["thinking"] = json!("");
                            start["signature"] = json!("");
                            vec![
                                json!({"type":"thinking_delta","thinking":b["thinking"]}),
                                json!({"type":"signature_delta","signature":b["signature"]}),
                            ]
                        }
                        "text" => {
                            start["text"] = json!("");
                            vec![json!({"type":"text_delta","text":b["text"]})]
                        }
                        "tool_use" => {
                            start["input"] = json!({});
                            vec![
                                json!({"type":"input_json_delta","partial_json":b["input"].to_string()}),
                            ]
                        }
                        _ => vec![],
                    };
                    ev.push(json!({"type":"content_block_start","index":i,"content_block":start}));
                    for d in delta {
                        ev.push(json!({"type":"content_block_delta","index":i,"delta":d}));
                    }
                    ev.push(json!({"type":"content_block_stop","index":i}));
                }
                ev.push(json!({"type":"message_delta","delta":{"stop_reason":if round < TOOL_ROUNDS {"tool_use"} else {"end_turn"}},"usage":{"output_tokens":5}}));
                ev.push(json!({"type":"message_stop"}));
                ev
            }
            Self::Responses => vec![
                json!({"type":"response.completed","response":{"status":"completed","output":self.blocks(round),"usage":{"input_tokens":8,"output_tokens":5}}}),
            ],
            Self::Chat => {
                let raw = self.opaque(round)["reasoning_content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let mut ev = vec![
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":raw,"content":text}}]}),
                ];
                if round < TOOL_ROUNDS {
                    ev.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":format!("call-{round}"),"type":"function","function":{"name":"echo","arguments":format!("{{\"round\":{round}}}")}}]}}]}));
                }
                ev.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":if round < TOOL_ROUNDS {"tool_calls"} else {"stop"}}]}));
                ev.push(json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}));
                ev
            }
        };
        let mut s: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        if matches!(self, Self::Chat) {
            s.push_str("data: [DONE]\n\n");
        }
        s
    }
}

struct ReloadContext {
    store: Store,
    session: String,
    reads: AtomicUsize,
    erase_state: bool,
}
#[async_trait]
impl ContextPreparation for ReloadContext {
    fn project_history(&self, incoming: &[Message]) -> Result<Vec<Message>> {
        let mut persisted = self.store.messages(&self.session)?;
        ensure!(serde_json::to_vec(&persisted)? == serde_json::to_vec(incoming)?);
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.erase_state {
            for m in &mut persisted {
                if m.role == Role::Assistant && !m.tool_calls.is_empty() {
                    m.provider_state = None;
                }
            }
        }
        Ok(persisted)
    }
}

struct Echo(AtomicUsize);
#[async_trait]
impl Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".into(),
            description: "echo".into(),
            read_only: true,
            approval: Default::default(),
            input_schema: json!({"type":"object","properties":{"round":{"type":"integer"}},"required":["round"]}),
        }
    }
    async fn invoke(&self, _: ToolContext, input: Value) -> Result<ToolResult> {
        let r = self.0.fetch_add(1, Ordering::SeqCst);
        ensure!(input == json!({"round": r}));
        Ok(ToolResult::text(format!("echo-{r}")))
    }
}

async fn run_fixture(kind: Kind, erase_state: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::open(root.path())?;
    let session = store.create_session("loop")?.id;
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let r2 = requests.clone();
    let handler = move |Json(body): Json<Value>| {
        let r2 = r2.clone();
        async move {
            let round = {
                let mut v = r2.lock().unwrap();
                v.push(body);
                v.len() - 1
            };
            if round > TOOL_ROUNDS {
                return (StatusCode::BAD_REQUEST, "extra").into_response();
            }
            ([("content-type", "text/event-stream")], kind.reply(round)).into_response()
        }
    };
    let app = Router::new()
        .route("/messages", post(handler.clone()))
        .route("/responses", post(handler.clone()))
        .route("/chat/completions", post(handler));
    let (base, srv) = http_server::serve(app).await;
    let provider: Arc<dyn Provider> = match kind {
        Kind::Messages => Arc::new(MessagesProvider::api_key("k", base)?),
        Kind::Responses => Arc::new(ResponsesProvider::api_key("k", base)?),
        Kind::Chat => Arc::new(ChatCompletionsProvider::api_key("k", base)?),
    };
    let context = Arc::new(ReloadContext {
        store: store.clone(),
        session: session.clone(),
        reads: AtomicUsize::new(0),
        erase_state,
    });
    let echo = Arc::new(Echo(AtomicUsize::new(0)));
    let mut tools = ToolRegistry::new();
    tools.register(echo.clone())?;
    let harness = Harness::new(
        store.clone(),
        provider,
        tools,
        HarnessConfig {
            model: kind.model().into(),
            max_rounds: Some(8),
            context: context.clone(),
            ..Default::default()
        },
    );
    let run = tokio::time::timeout(
        Duration::from_secs(10),
        harness.prompt(&session, "Run 3 rounds.", RunOptions::default()),
    )
    .await??;
    srv.abort();
    if erase_state {
        let err = run.error.as_deref().unwrap_or("");
        ensure!(
            run.status == "failed"
                && err.contains("current thinking tool loop")
                && err.contains("missing provider_state")
        );
        ensure!(requests.lock().unwrap().len() == 1 && echo.0.load(Ordering::SeqCst) == 1);
    } else {
        ensure!(run.status == "completed" && run.text.as_deref() == Some("done"));
        ensure!(
            requests.lock().unwrap().len() == TOOL_ROUNDS + 1
                && echo.0.load(Ordering::SeqCst) == TOOL_ROUNDS
        );
        ensure!(context.reads.load(Ordering::SeqCst) == TOOL_ROUNDS + 1);
        let stored = store.messages(&session)?;
        ensure!(stored.len() == 2 + TOOL_ROUNDS * 2);
        for round in 0..=TOOL_ROUNDS {
            let state = stored[1 + round * 2].provider_state.as_ref().unwrap();
            let opaque = match kind {
                Kind::Chat => state[kind.field()].clone(),
                _ => json!(
                    state[kind.field()]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|b| matches!(
                            b["type"].as_str(),
                            Some("thinking" | "redacted_thinking" | "reasoning")
                        ))
                        .cloned()
                        .collect::<Vec<_>>()
                ),
            };
            ensure!(serde_json::to_vec(&opaque)? == serde_json::to_vec(&kind.opaque(round))?);
        }
        let last_req = &requests.lock().unwrap()[TOOL_ROUNDS];
        for prev in 0..TOOL_ROUNDS {
            match kind {
                Kind::Messages => ensure!(
                    last_req["messages"][1 + prev * 2]["content"] == json!(kind.blocks(prev))
                ),
                Kind::Responses => ensure!(
                    last_req["input"].as_array().unwrap()[1 + prev * 4..4 + prev * 4]
                        == *kind.blocks(prev).as_slice()
                ),
                Kind::Chat => ensure!(
                    last_req["messages"][2 + prev * 2]["reasoning_content"]
                        == kind.opaque(prev)["reasoning_content"]
                ),
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn opaque_reasoning_survives_durable_tool_rounds_and_missing_state_fails_locally()
-> Result<()> {
    for kind in [Kind::Messages, Kind::Responses, Kind::Chat] {
        run_fixture(kind, false).await?;
    }
    run_fixture(Kind::Messages, true).await
}
