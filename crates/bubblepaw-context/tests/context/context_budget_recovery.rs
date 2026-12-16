//! Budget-overflow recovery through the real Harness.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_context::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    lcm::{EpisodeSummaryInput, LcmConfig, SummaryConfig},
    lcm_context::LcmContext,
};
use bubblepaw_core::{
    CancellationToken, ContextBudgetExceeded, ContextPreparation, Harness, HarnessConfig, Message,
    ModelRequest, ModelResponse, PrepareCall, PrepareMode, PreparedContext, Provider,
    ProviderError, ProviderErrorKind, Role, Run, RunOptions, Store, StreamCallback, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolRegistry, ToolResult, Usage,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;

#[path = "context_budget_recovery/fixture.rs"]
mod fixture;
#[path = "context_budget_recovery/overflow_retry.rs"]
mod overflow_retry;

const PHYSICAL_CAP: usize = 60_000;
const OUTPUT_RESERVE: usize = 16_000;
const INPUT_BUDGET: usize = PHYSICAL_CAP - OUTPUT_RESERVE;
const COVERED_ROUNDS: usize = 2;
const COVERED_ROUND_TOKENS: usize = 1_000;
const TAIL_TOKENS: usize = 22_000;
const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;
const TOOL_TOKENS: usize = 10_000;
const OVERHEAD_TOKENS: usize = 14_000;
const OVERHEAD_MARKER: &str = "overhead-marker";
const PROMPT: &str = "Read the bulky evidence, then finish.";
const SUMMARY: &str = "Retained task progress.";
const TIMEOUT: Duration = Duration::from_secs(30);

fn message(session: &str, id: String, role: Role, content: String) -> Message {
    Message {
        id,
        session_id: session.into(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(content),
        tool_calls: vec![],
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: "2026-10-23T00:00:00Z".into(),
        ..Default::default()
    }
}

fn sized(policy: &LcmContext, tokens: usize) -> String {
    const UNIT: &str = "alpha beta gamma delta ";
    let probe = |text: String| {
        policy.estimated_tokens(&ModelRequest {
            messages: vec![message("probe", "probe".into(), Role::User, text)],
            ..Default::default()
        })
    };
    let baseline = probe(String::new());
    let measured = probe(UNIT.repeat(1_000)).saturating_sub(baseline).max(1);
    UNIT.repeat(tokens * 1_000 / measured)
}

#[derive(Default)]
struct Scripted {
    requests: Mutex<Vec<ModelRequest>>,
    overflows: AtomicUsize,
}
#[async_trait]
impl Provider for Scripted {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let answered = request.messages.iter().any(|m| m.role == Role::Tool);
        self.requests.lock().unwrap().push(request);
        if self.overflows.load(Ordering::SeqCst) > 0 {
            self.overflows.fetch_sub(1, Ordering::SeqCst);
            return Err(
                ProviderError::new(ProviderErrorKind::Context, "prompt is too long").into(),
            );
        }
        if answered {
            return Ok(ModelResponse {
                text: "Finished.".into(),
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: "bulky".into(),
                arguments: json!({}),
            }],
            ..Default::default()
        })
    }
}

struct Bulky {
    output: String,
    invocations: AtomicUsize,
}
#[async_trait]
impl Tool for Bulky {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: "bulky".into(),
            description: "Synthetic oversized structured read".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::text(self.output.clone()))
    }
}

#[derive(Default)]
struct ScriptedModels {
    inputs: Mutex<Vec<SummaryInput>>,
    active: AtomicUsize,
    peak: AtomicUsize,
}
struct ActiveCall<'a>(&'a AtomicUsize);
impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl EpisodeModels for ScriptedModels {
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        self.inputs.lock().unwrap().push(input);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let _active = ActiveCall(&self.active);
        Ok(SummaryResult {
            title: "Progress".into(),
            summary: SUMMARY.into(),
            model: "script".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}

struct Overhead {
    inner: Arc<LcmContext>,
    text: String,
    prepared_tokens: AtomicUsize,
    rejections: AtomicUsize,
}
#[async_trait]
impl ContextPreparation for Overhead {
    fn project_history(&self, history: &[Message]) -> Result<Vec<Message>> {
        self.inner.project_history(history)
    }
    fn history_frontier(&self, session_id: &str) -> Result<Option<i64>> {
        self.inner.history_frontier(session_id)
    }
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        let PrepareCall {
            session_id,
            request,
            provider,
            writer,
            mode,
            cancellation,
        } = call;
        let stage = !matches!(mode, PrepareMode::Compact { .. });
        let prepared = self
            .inner
            .prepare(PrepareCall {
                session_id,
                request,
                provider,
                writer,
                mode,
                cancellation,
            })
            .await?;
        if stage && !self.text.is_empty() {
            if prepared
                .request
                .messages
                .iter()
                .any(|m| m.role == Role::Tool)
            {
                self.prepared_tokens.fetch_max(
                    self.inner.estimated_tokens(&prepared.request),
                    Ordering::SeqCst,
                );
            }
            writer.cold_note("overhead", &self.text);
        }
        Ok(prepared)
    }
    fn observe_request(
        &self,
        session_id: &str,
        request: &ModelRequest,
        provider: Arc<dyn Provider>,
    ) {
        self.inner.observe_request(session_id, request, provider);
    }
    fn validate_prepared_request(
        &self,
        session_id: &str,
        request: &ModelRequest,
        provider: Arc<dyn Provider>,
    ) -> Result<()> {
        let result = self
            .inner
            .validate_prepared_request(session_id, request, provider);
        if result
            .as_ref()
            .is_err_and(|error| error.is::<ContextBudgetExceeded>())
        {
            self.rejections.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
    fn cold_message_indexes(&self, session_id: &str, request: &ModelRequest) -> Result<Vec<usize>> {
        self.inner.cold_message_indexes(session_id, request)
    }
    fn release_session(&self, session_id: &str) {
        self.inner.release_session(session_id);
    }
    fn observe_response(&self, session_id: &str, response: &ModelResponse) {
        self.inner.observe_response(session_id, response);
    }
    fn take_prefix_change(&self, session_id: &str) -> Option<String> {
        self.inner.take_prefix_change(session_id)
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    harness: Harness,
    provider: Arc<Scripted>,
    policy: Arc<LcmContext>,
    models: Arc<ScriptedModels>,
    overhead: Arc<Overhead>,
    bulky: Arc<Bulky>,
    session: String,
    covered_before: Option<i64>,
}

#[tokio::test]
async fn overflow_after_tool_growth_recovers_via_pressure_compaction() -> Result<()> {
    let fixture = Fixture::new(OVERHEAD_TOKENS).await?;
    let gathers_before = fixture.models.inputs.lock().unwrap().len();
    let run = fixture.run(PROMPT).await?;
    fixture.assert_recovered(&run)?;
    assert!(fixture.models.inputs.lock().unwrap().len() > gathers_before);
    assert_eq!(fixture.models.peak.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn oversized_fixed_overhead_ends_with_the_budget_error_before_any_dispatch() -> Result<()> {
    let fixture = Fixture::new(INPUT_BUDGET + 5_000).await?;
    let run = fixture.run(PROMPT).await?;
    assert_eq!(run.status, "failed");
    let error = run.error.clone().unwrap_or_default();
    assert!(error.contains("exceeds the context budget"), "{error}");
    assert!(fixture.overhead.rejections.load(Ordering::SeqCst) >= 1);
    assert!(fixture.provider.requests.lock().unwrap().is_empty());
    assert_eq!(fixture.bulky.invocations.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn oversized_original_task_ends_with_the_budget_error_before_dispatch() -> Result<()> {
    let fixture = Fixture::new(0).await?;
    let task = fixture.oversized_task();
    let run = fixture.run(&task).await?;
    assert_eq!(run.status, "failed");
    let error = run.error.clone().unwrap_or_default();
    assert!(error.contains("exceeds the context budget"), "{error}");
    assert!(fixture.provider.requests.lock().unwrap().is_empty());
    assert_eq!(fixture.bulky.invocations.load(Ordering::SeqCst), 0);
    Ok(())
}
