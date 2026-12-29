#![allow(dead_code)]

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_ai::{
    Branch, BranchView, CacheMode, CancellationToken, Capabilities, ContentBlock, Message,
    MessageOrigin, ModelInfo, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, Role, StreamCallback, ToolCall, ToolSurface, Usage,
};
use bubblepaw_context::episode_models::{EpisodeFork, EpisodeModels, SummaryInput, SummaryResult};
use bubblepaw_context::lcm::{EpisodeSummaryInput, LcmConfig, SummaryConfig};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub fn user_msg(session: &str, id: &str, text: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role: Role::User,
        origin: Some(MessageOrigin::Typed),
        content: bubblepaw_core::text_blocks(text.to_owned()),
        created_at: "2026-12-15T00:00:00Z".into(),
        ..Default::default()
    }
}

pub fn child_task_msg(session: &str, id: &str, text: &str) -> Message {
    Message {
        origin: Some(MessageOrigin::ChildTask),
        ..user_msg(session, id, text)
    }
}

pub fn generated_user_msg(session: &str, id: &str, text: &str) -> Message {
    Message {
        origin: Some(MessageOrigin::Generated),
        ..user_msg(session, id, text)
    }
}

pub fn assistant_msg(session: &str, id: &str, text: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks(text.to_owned()),
        created_at: "2026-12-15T00:00:01Z".into(),
        ..Default::default()
    }
}

pub fn tool_call_msg(session: &str, id: &str, calls: &[(&str, &str)]) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "calling tools".into(),
        }],
        tool_calls: calls
            .iter()
            .map(|(call_id, name)| ToolCall {
                id: (*call_id).into(),
                name: (*name).into(),
                arguments: json!({"path": "src/lib.rs"}),
            })
            .collect(),
        created_at: "2026-12-15T00:00:02Z".into(),
        ..Default::default()
    }
}

pub fn tool_result_msg(session: &str, id: &str, call_id: &str, body: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role: Role::Tool,
        content: bubblepaw_core::text_blocks(body.to_owned()),
        tool_call_id: Some(call_id.into()),
        created_at: "2026-12-15T00:00:03Z".into(),
        ..Default::default()
    }
}

pub struct MockProvider {
    window: Option<usize>,
    supports_branch: bool,
}

impl MockProvider {
    pub fn new(window: Option<usize>, supports_branch: bool) -> Arc<Self> {
        Arc::new(Self {
            window,
            supports_branch,
        })
    }
}

#[async_trait]
impl Branch for MockProvider {
    fn routes(&self, model: &str) -> Vec<String> {
        vec![model.to_owned()]
    }

    fn view(&self, request: &ModelRequest, count: &dyn Fn(&Value) -> usize) -> BranchView {
        let sources: Vec<_> = request
            .messages
            .iter()
            .enumerate()
            .map(|(pos, m)| {
                json!({
                    "source_id": m.id,
                    "position": pos,
                    "role": m.role,
                    "origin": m.origin,
                })
            })
            .collect();
        BranchView {
            mapping: Ok(Some(json!({ "sources": sources }))),
            estimate: Ok(Some(count(&json!(request.messages)))),
        }
    }

    async fn generate_branch(
        &self,
        _request: ModelRequest,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "# Fork Branch\nStanding facts: mock.\nOpen: none".into(),
            usage: Some(Usage {
                input_tokens: 100,
                output_tokens: 20,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn branch(&self, _model: &str) -> Option<&dyn Branch> {
        self.supports_branch.then_some(self as &dyn Branch)
    }

    fn models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }

    fn capabilities(&self, _model: &str) -> Capabilities {
        Capabilities {
            context_window: self.window,
            cache: CacheMode::Prefix,
            tool_surface: ToolSurface::Direct,
            stateful: false,
            image_input: false,
        }
    }

    async fn generate(
        &self,
        _request: ModelRequest,
        _on_text: StreamCallback,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "ok".into(),
            usage: Some(Usage {
                input_tokens: 50,
                output_tokens: 5,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

#[derive(Clone)]
pub enum ScriptOutcome {
    Ok(&'static str),
    Full(String),
    ForkImpossible,
    FatalError(&'static str),
}

#[derive(Default)]
pub struct RecordingModels {
    outcomes: Mutex<VecDeque<ScriptOutcome>>,
    pub span_inputs: Mutex<Vec<SummaryInput>>,
    pub fork_ranges: Mutex<Vec<(String, String)>>,
    history_tools: bool,
}

impl RecordingModels {
    pub fn with_outcomes(outcomes: impl IntoIterator<Item = ScriptOutcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            history_tools: true,
            ..Default::default()
        })
    }

    pub fn span_calls(&self) -> usize {
        self.span_inputs.lock().unwrap().len()
    }

    pub fn fork_calls(&self) -> usize {
        self.fork_ranges.lock().unwrap().len()
    }

    fn next_summary(&self, default_title: &'static str) -> Result<SummaryResult> {
        let outcome = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptOutcome::Ok(default_title));
        match outcome {
            ScriptOutcome::Ok(title) => Ok(SummaryResult {
                title: title.into(),
                summary: format!(
                    "# {title}\nStanding facts: milestone preserved.\nOpen: continue."
                ),
                model: "mock/summary".into(),
                usage: Usage {
                    input_tokens: 200,
                    output_tokens: 30,
                    ..Default::default()
                },
                reasoning: None,
            }),
            ScriptOutcome::Full(text) => {
                let title = text
                    .lines()
                    .next()
                    .unwrap_or("Summary")
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .chars()
                    .take(120)
                    .collect::<String>();
                Ok(SummaryResult {
                    title: if title.is_empty() {
                        "Summary".into()
                    } else {
                        title
                    },
                    summary: text,
                    model: "mock/summary".into(),
                    usage: Usage {
                        input_tokens: 200,
                        output_tokens: 30,
                        ..Default::default()
                    },
                    reasoning: None,
                })
            }
            ScriptOutcome::ForkImpossible => {
                let mut err = ProviderError::new(
                    ProviderErrorKind::Fatal,
                    "Full-prefix summary unavailable (context_window_limit)",
                );
                err.fork_impossible = true;
                Err(anyhow::Error::new(err))
            }
            ScriptOutcome::FatalError(msg) => Err(anyhow!("{msg}")),
        }
    }
}

#[async_trait]
impl EpisodeModels for RecordingModels {
    fn has_history_tools(&self, _session: &str) -> bool {
        self.history_tools
    }

    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        self.span_inputs.lock().unwrap().push(input);
        self.next_summary("Span Summary")
    }

    async fn summarize_fork(
        &self,
        _input: SummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        self.fork_ranges
            .lock()
            .unwrap()
            .push((fork.first_message_id, fork.last_message_id));
        self.next_summary("Fork Span Summary")
    }
}

pub fn config_with(
    threshold_cap: usize,
    window: Option<usize>,
    summary_input: EpisodeSummaryInput,
) -> SummaryConfig {
    let lcm = LcmConfig {
        summary_input,
        summary_target_tokens: 0,
        raw_tail_tokens: 120,
        output_reserve_tokens: 1_000,
        ..Default::default()
    };
    SummaryConfig {
        lcm,
        context_window: window,
        threshold_cap: threshold_cap + 1_000,
        ..Default::default()
    }
}

pub fn main_request(session: &str, messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "mock/test".into(),
        session_id: session.into(),
        messages,
        ..Default::default()
    }
}
