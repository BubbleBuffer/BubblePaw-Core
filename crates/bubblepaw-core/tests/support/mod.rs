#![allow(dead_code)]
#[path = "legacy_checkpoint.rs"]
pub mod legacy_checkpoint;
use anyhow::{Context, Result};
use async_trait::async_trait;
use bubblepaw_core::{
    Approval, CancellationToken, Harness, HarnessConfig, Message, ModelRequest, ModelResponse,
    ObservationRecord, ObservationSink, Provider, Role, Store, StreamCallback, StreamEvent, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
pub use legacy_checkpoint::insert_context_checkpoint;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

pub fn sql_chat_path(path: &Path, session: &str) -> Result<PathBuf> {
    Store::open(path)?
        .chat_path(session)?
        .context("Chat path missing")
}
pub fn sql_serving_path(path: &Path) -> PathBuf {
    Store::legacy_data_dir(path).join("serving.db")
}

/// A provider that answers every request with "answer" and never calls a model.
struct FixedProvider;

#[async_trait]
impl Provider for FixedProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "answer".into(),
            ..Default::default()
        })
    }
}

/// A scripted provider that records requests and yields queued replies.
pub struct ScriptProvider {
    responses: Mutex<VecDeque<ModelResponse>>,
    pub requests: Mutex<Vec<ModelRequest>>,
    fallback: Option<ModelResponse>,
}

impl ScriptProvider {
    pub fn new(responses: impl IntoIterator<Item = ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into_iter().collect()),
            requests: Mutex::default(),
            fallback: None,
        })
    }

    pub fn or_done(responses: impl IntoIterator<Item = ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into_iter().collect()),
            requests: Mutex::default(),
            fallback: Some(reply("done")),
        })
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for ScriptProvider {
    async fn generate(
        &self,
        request: ModelRequest,
        callback: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        let response = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .or_else(|| self.fallback.clone())
            .expect("script exhausted");
        if !response.text.is_empty() {
            callback(StreamEvent::TextDelta(&response.text));
        }
        Ok(response)
    }
}

/// A fake tool that counts invocations and returns static text.
pub struct CounterTool {
    pub name: String,
    pub read_only: bool,
    pub approval: Approval,
    pub schema: Value,
    pub output: String,
    pub calls: Arc<AtomicUsize>,
}

impl CounterTool {
    pub fn new(name: &str, read_only: bool) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            read_only,
            approval: Approval::default(),
            schema: json!({"type": "object"}),
            output: "ok".into(),
            calls: Arc::default(),
        })
    }

    pub fn with_schema(mut self, schema: Value) -> Self {
        self.schema = schema;
        self
    }

    pub fn with_output(mut self, output: &str) -> Self {
        self.output = output.into();
        self
    }

    pub fn with_approval(mut self, approval: Approval) -> Self {
        self.approval = approval;
        self
    }

    pub fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for CounterTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: self.approval,
            name: self.name.clone(),
            description: format!("{} test tool", self.name),
            input_schema: self.schema.clone(),
            read_only: self.read_only,
        }
    }

    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text(&self.output))
    }
}

#[derive(Default)]
pub struct RecordedObservations(pub Mutex<Vec<ObservationRecord>>);

impl ObservationSink for RecordedObservations {
    fn record(&self, record: ObservationRecord) {
        self.0.lock().unwrap().push(record);
    }
}

/// A harness over `store` whose provider is `FixedProvider`.
pub fn harness(store: &Store) -> Harness {
    Harness::new(
        store.clone(),
        Arc::new(FixedProvider),
        ToolRegistry::new(),
        HarnessConfig::default(),
    )
}

pub fn test_harness(store: &Store, provider: Arc<dyn Provider>, tools: ToolRegistry) -> Harness {
    Harness::new(store.clone(), provider, tools, HarnessConfig::default())
}

/// A model reply that carries `text` and no tool calls.
pub fn reply(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        ..Default::default()
    }
}

pub fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

pub fn calls_reply(tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls,
        ..Default::default()
    }
}

/// A stored message with the storage tests' fixed timestamp.
pub fn stored_message(session: &str, id: &str, role: Role, content: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(content),
        tool_calls: vec![],
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "2026-10-12T00:00:00Z".into(),
        ..Default::default()
    }
}

/// A stored user message with the storage tests' fixed timestamp.
pub fn stored_text(session: &str, id: &str, content: &str) -> Message {
    stored_message(session, id, Role::User, content)
}

/// A message whose timestamp is a placeholder, for tests that never read it.
pub fn unstamped_message(session: &str, id: &str, role: Role, content: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(content),
        tool_calls: vec![],
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "time".into(),
        ..Default::default()
    }
}

/// A message with a fresh id.
pub fn uuid_message(session: &str, role: Role, text: &str) -> Message {
    Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(text),
        tool_calls: vec![],
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "2026-10-12T12:00:00Z".into(),
        ..Default::default()
    }
}
