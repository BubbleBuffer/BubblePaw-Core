#![allow(dead_code)]

use crate::*;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

pub(crate) struct ScriptProvider {
    responses: Mutex<VecDeque<ModelResponse>>,
    pub(crate) requests: Mutex<Vec<ModelRequest>>,
    fallback: Option<ModelResponse>,
}

impl ScriptProvider {
    pub(crate) fn new(responses: Vec<ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::default(),
            fallback: None,
        })
    }

    pub(crate) fn or_done(responses: Vec<ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::default(),
            fallback: Some(answer("done")),
        })
    }

    pub(crate) fn requests(&self) -> Vec<ModelRequest> {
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

pub(crate) struct FakeTool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) read_only: bool,
    pub(crate) approval: Approval,
    pub(crate) schema: Value,
    pub(crate) output: String,
    pub(crate) calls: Arc<AtomicUsize>,
}

impl FakeTool {
    pub(crate) fn new(name: &str, read_only: bool) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            description: format!("{name} test tool"),
            read_only,
            approval: Approval::default(),
            schema: json!({"type": "object"}),
            output: "ok".into(),
            calls: Arc::default(),
        })
    }

    pub(crate) fn with_schema(mut self, schema: Value) -> Self {
        self.schema = schema;
        self
    }

    pub(crate) fn with_output(mut self, output: &str) -> Self {
        self.output = output.into();
        self
    }

    pub(crate) fn with_approval(mut self, approval: Approval) -> Self {
        self.approval = approval;
        self
    }

    pub(crate) fn clone_with_schema(&self, schema: Value) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            read_only: self.read_only,
            approval: self.approval,
            schema,
            output: self.output.clone(),
            calls: Arc::default(),
        }
    }

    pub(crate) fn clone_with_output(&self, output: &str) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            read_only: self.read_only,
            approval: self.approval,
            schema: self.schema.clone(),
            output: output.into(),
            calls: Arc::default(),
        }
    }

    pub(crate) fn clone_with_approval(&self, approval: Approval) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            read_only: self.read_only,
            approval,
            schema: self.schema.clone(),
            output: self.output.clone(),
            calls: Arc::default(),
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for FakeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: self.approval,
            name: self.name.clone(),
            description: self.description.clone(),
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
pub(crate) struct RecordedObservations(pub(crate) Mutex<Vec<ObservationRecord>>);

impl ObservationSink for RecordedObservations {
    fn record(&self, record: ObservationRecord) {
        self.0.lock().unwrap().push(record);
    }
}

pub(crate) fn answer(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        ..Default::default()
    }
}

pub(crate) fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

pub(crate) fn calls_reply(tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls,
        ..Default::default()
    }
}

pub(crate) fn simple_harness(
    store: Store,
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
) -> Harness {
    Harness::new(store, provider, tools, HarnessConfig::default())
}
