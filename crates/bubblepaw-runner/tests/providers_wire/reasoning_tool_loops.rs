//! Real Harness tool rounds through loopback HTTP, reloading SQLite on every step.
//! Synthetic opaque data only; no model service or credentials are used.
use anyhow::{Result, ensure};
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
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

#[path = "reasoning_tool_loops/mock.rs"]
mod mock;
use mock::*;

struct ReloadContext {
    store: Store,
    session: String,
    reads: AtomicUsize,
    erase_state: bool,
}
#[async_trait]
impl ContextPreparation for ReloadContext {
    fn project_history(&self, incoming: &[Message]) -> Result<Vec<Message>> {
        // This is Store::messages' SELECT + blob hydration, not ParsedHistory.
        // Return the reread rows so every request actually uses SQLite state.
        let mut persisted = self.store.messages(&self.session)?;
        ensure!(
            serde_json::to_vec(&persisted)? == serde_json::to_vec(incoming)?,
            "runtime cached history differs from SQLite"
        );
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.erase_state {
            for message in &mut persisted {
                if message.role == Role::Assistant && !message.tool_calls.is_empty() {
                    message.provider_state = None;
                }
            }
        }
        Ok(persisted)
    }
}

#[derive(Clone)]
struct Fake {
    kind: Kind,
    store: Store,
    session: String,
    requests: Arc<Mutex<Vec<Value>>>,
    failures: Arc<Mutex<Vec<String>>>,
}
impl Fake {
    fn verify(&self, body: &Value, round: usize) -> Result<()> {
        ensure!(round <= TOOL_ROUNDS, "unexpected additional model call");
        let (field, expected_length) = match self.kind {
            Kind::Messages => ("messages", 1 + round * 2),
            Kind::Responses => ("input", 1 + round * 4),
            Kind::Chat => ("messages", 2 + round * 2),
        };
        ensure!(
            body[field]
                .as_array()
                .is_some_and(|items| items.len() == expected_length),
            "native wire turns were omitted or duplicated"
        );
        let stored = self.store.messages(&self.session)?;
        ensure!(
            stored.len() == 1 + round * 2 && stored[0].role == Role::User,
            "followup arrived before its messages committed"
        );
        for previous in 0..round {
            check_stored(self.kind, &stored[1 + previous * 2], previous)?;
            let result = &stored[2 + previous * 2];
            ensure!(
                result.role == Role::Tool
                    && result.tool_call_id.as_deref() == Some(&call_id(previous))
                    && result.text() == tool_output(previous),
                "tool result order changed"
            );
            match self.kind {
                Kind::Messages => {
                    let messages = body["messages"].as_array().unwrap();
                    byte_equal(
                        &messages[1 + previous * 2]["content"],
                        &json!(self.kind.blocks(previous)),
                        "Messages followup wire",
                    )?;
                    ensure!(
                        messages[2 + previous * 2]["content"][0]["type"] == "tool_result"
                            && messages[2 + previous * 2]["content"][0]["tool_use_id"]
                                == call_id(previous)
                            && messages[2 + previous * 2]["content"][0]["content"]
                                == tool_output(previous),
                        "Messages result follows wrong call"
                    );
                }
                Kind::Responses => {
                    let input = body["input"].as_array().unwrap();
                    let start = 1 + previous * 4;
                    byte_equal(
                        &json!(&input[start..start + 3]),
                        &json!(self.kind.blocks(previous)),
                        "Responses followup wire",
                    )?;
                    ensure!(
                        input[start + 3]["type"] == "function_call_output"
                            && input[start + 3]["call_id"] == call_id(previous)
                            && input[start + 3]["output"] == tool_output(previous),
                        "Responses result follows wrong call"
                    );
                }
                Kind::Chat => {
                    let messages = body["messages"].as_array().unwrap();
                    let assistant = &messages[2 + previous * 2]; // Includes the system prompt.
                    byte_equal(
                        &assistant["reasoning_content"],
                        &self.kind.opaque(previous)["reasoning_content"],
                        "chat followup wire",
                    )?;
                    ensure!(
                        assistant["tool_calls"][0]["id"] == call_id(previous)
                            && messages[3 + previous * 2]["tool_call_id"] == call_id(previous)
                            && messages[3 + previous * 2]["content"] == tool_output(previous),
                        "chat call/result order changed"
                    );
                }
            }
        }
        Ok(())
    }
}

async fn handle(State(fake): State<Fake>, Json(body): Json<Value>) -> Response {
    let round = {
        let mut requests = fake.requests.lock().unwrap();
        let round = requests.len();
        requests.push(body.clone());
        round
    };
    if let Err(error) = fake.verify(&body, round) {
        fake.failures.lock().unwrap().push(error.to_string());
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"synthetic replay assertion failed"})),
        )
            .into_response();
    }
    (
        [("content-type", "text/event-stream")],
        fake.kind.reply(round),
    )
        .into_response()
}

struct Echo {
    kind: Kind,
    store: Store,
    calls: AtomicUsize,
}
#[async_trait]
impl Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".into(),
            description: "Synthetic read-only echo".into(),
            read_only: true,
            approval: Default::default(),
            input_schema: json!({"type":"object","properties":{"round":{"type":"integer"}},"required":["round"],"additionalProperties":false}),
        }
    }
    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        let round = self.calls.fetch_add(1, Ordering::SeqCst);
        ensure!(
            input == json!({"round":round}),
            "tool executed out of order"
        );
        let stored = self.store.messages(&context.session_id)?;
        ensure!(
            stored.len() == 2 + round * 2,
            "tool started before assistant commit"
        );
        check_stored(self.kind, stored.last().unwrap(), round)?;
        Ok(ToolResult::text(tool_output(round)))
    }
}

async fn run_fixture(kind: Kind, erase_state: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::open(root.path())?;
    let session = store.create_session("synthetic reasoning loop")?.id;
    let fake = Fake {
        kind,
        store: store.clone(),
        session: session.clone(),
        requests: Arc::default(),
        failures: Arc::default(),
    };
    let app = Router::new()
        .route("/messages", post(handle))
        .route("/responses", post(handle))
        .route("/chat/completions", post(handle))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider: Arc<dyn Provider> = match kind {
        Kind::Messages => Arc::new(MessagesProvider::api_key("synthetic-key", base)?),
        Kind::Responses => Arc::new(ResponsesProvider::api_key("synthetic-key", base)?),
        // Exercise the default current-loop replay policy, without an override.
        Kind::Chat => Arc::new(ChatCompletionsProvider::api_key("synthetic-key", base)?),
    };
    let context = Arc::new(ReloadContext {
        store: store.clone(),
        session: session.clone(),
        reads: AtomicUsize::new(0),
        erase_state,
    });
    let echo = Arc::new(Echo {
        kind,
        store: store.clone(),
        calls: AtomicUsize::new(0),
    });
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
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        harness.prompt(
            &session,
            "Run three echo rounds, then answer.",
            RunOptions::default(),
        ),
    )
    .await;
    server.abort();
    let run = result??;
    let failures = fake.failures.lock().unwrap().clone();
    ensure!(
        failures.is_empty(),
        "fake transport assertions: {failures:?}"
    );
    if erase_state {
        let err = run.error.as_deref().unwrap_or("");
        ensure!(
            run.status == "failed"
                && err.contains("current thinking tool loop")
                && err.contains("missing provider_state"),
            "unexpected run: {run:?}"
        );
        ensure!(
            fake.requests.lock().unwrap().len() == 1,
            "missing state reached followup HTTP"
        );
        ensure!(
            echo.calls.load(Ordering::SeqCst) == 1 && context.reads.load(Ordering::SeqCst) == 2,
            "wrong boundary"
        );
        check_stored(kind, &store.messages(&session)?[1], 0)?;
    } else {
        ensure!(
            run.status == "completed" && run.text.as_deref() == Some("done"),
            "runtime failed: {run:?}"
        );
        ensure!(
            fake.requests.lock().unwrap().len() == TOOL_ROUNDS + 1,
            "wrong model round count"
        );
        ensure!(
            echo.calls.load(Ordering::SeqCst) == TOOL_ROUNDS
                && context.reads.load(Ordering::SeqCst) == TOOL_ROUNDS + 1,
            "wrong reload/tool counts"
        );
        let stored = store.messages(&session)?;
        ensure!(
            stored.len() == 2 + TOOL_ROUNDS * 2,
            "final response not durable"
        );
        for round in 0..=TOOL_ROUNDS {
            check_stored(kind, &stored[1 + round * 2], round)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn opaque_reasoning_survives_three_durable_tool_rounds() -> Result<()> {
    for (label, kind) in [
        ("messages thinking and redacted thinking", Kind::Messages),
        ("responses encrypted content", Kind::Responses),
        ("chat default replays reasoning content", Kind::Chat),
    ] {
        let case = run_fixture(kind, false).await;
        case.map_err(|error| anyhow::anyhow!("{label}: {error:#}"))?;
    }
    Ok(())
}
#[tokio::test]
async fn missing_current_messages_state_fails_locally_before_followup_http() -> Result<()> {
    run_fixture(Kind::Messages, true).await
}
