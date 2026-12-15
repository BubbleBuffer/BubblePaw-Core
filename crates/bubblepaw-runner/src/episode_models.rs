//! Episode model adapters. Credentials and HTTP payloads never enter the archive or trace.
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{
    BranchView, CancellationToken, Message, MessageOrigin, ModelRequest, RequestKind, Role, Usage,
};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub use bubblepaw_context::episode_models::*;

use crate::{
    model_roles::ModelRoles,
    provider::{LiveProviderConfig, ProviderRegistry, decision_error_usage},
    trace::JsonlTrace,
};

#[path = "episode_models_chat.rs"]
mod chat_requests;
#[path = "episode_models_fork.rs"]
mod fork_requests;
#[path = "episode_models_output.rs"]
mod output;
use fork_requests::summarize_fork_attempt;

#[derive(Clone)]
pub struct EpisodeModelConfig {
    pub roles: ModelRoles,
    pub retry_base_delay: Duration,
}
impl Default for EpisodeModelConfig {
    fn default() -> Self {
        Self {
            roles: ModelRoles::default(),
            retry_base_delay: Duration::from_millis(500),
        }
    }
}

/// Tells whether a session's main toolset offers history lookup.
type HistoryToolsResolver = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct HttpEpisodeModels {
    config: EpisodeModelConfig,
    episode_config: crate::episodes::EpisodeConfig,
    registry: Arc<ProviderRegistry>,
    roles: ModelRoles,
    live: Option<Arc<LiveProviderConfig>>,
    trace: Option<JsonlTrace>,
    context_route: crate::context_routes::ContextRoute,
    history_tools: bool,
    history_tools_resolver: Option<HistoryToolsResolver>,
}
struct ChatResult {
    text: String,
    model: String,
    usage: Usage,
    reasoning: Option<String>,
}
#[derive(Debug)]
struct InvalidMemoryOutput(String);
impl std::fmt::Display for InvalidMemoryOutput {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "invalid episode memory: {}", self.0)
    }
}
impl std::error::Error for InvalidMemoryOutput {}
impl HttpEpisodeModels {
    pub fn from_registry(
        config: EpisodeModelConfig,
        registry: Arc<ProviderRegistry>,
        trace: Option<JsonlTrace>,
    ) -> Result<Self> {
        config.roles.validate()?;
        let roles = config.roles.clone();
        if let Some(trace) = &trace {
            registry.set_context_observation(Some(trace.observation()));
        }
        let context_route = registry.context_route();
        Ok(Self {
            config,
            episode_config: crate::episodes::EpisodeConfig::default(),
            registry,
            roles,
            live: None,
            context_route,
            trace,
            history_tools: false,
            history_tools_resolver: None,
        })
    }
    /// Resolve role models and their transport together for each new request.
    pub fn from_live(
        config: EpisodeModelConfig,
        live: Arc<LiveProviderConfig>,
        trace: Option<JsonlTrace>,
    ) -> Result<Self> {
        let snapshot = live.snapshot();
        let mut models = Self::from_registry(config, snapshot.registry.clone(), trace)?;
        models.live = Some(live);
        Ok(models)
    }
    pub fn with_episode_config(mut self, config: crate::episodes::EpisodeConfig) -> Result<Self> {
        config.validate()?;
        self.episode_config = config;
        Ok(self)
    }
    pub fn with_history_tools(mut self, enabled: bool) -> Self {
        self.history_tools = enabled;
        self.history_tools_resolver = None;
        self
    }
    pub fn with_history_tools_resolver(mut self, resolver: HistoryToolsResolver) -> Self {
        self.history_tools_resolver = Some(resolver);
        self
    }
    pub(crate) fn history_tools_for(&self, session_id: &str) -> bool {
        self.history_tools_resolver
            .as_ref()
            .map_or(self.history_tools, |resolver| resolver(session_id))
    }
    fn current_models(&self) -> (ModelRoles, Arc<ProviderRegistry>) {
        match &self.live {
            Some(live) => {
                let snapshot = live.snapshot();
                (snapshot.settings.roles.clone(), snapshot.registry.clone())
            }
            None => (self.roles.clone(), self.registry.clone()),
        }
    }
    fn trace_call(&self, kind: &str, model: &str, usage: &Usage, started: Instant, outcome: &str) {
        trace_call(
            self.trace.as_ref(),
            kind,
            model,
            usage,
            started,
            outcome,
            None,
        );
    }
    fn fork_unavailable(&self, session: &str, model: &str, reason: &str) -> anyhow::Error {
        if let Some(trace) = &self.trace {
            trace.runtime_info(
                json!({"event":"episode_fork_unavailable", "session_id":session,
                "model":model,"mode":"fork","reason":reason,"outcome":"error"}),
            );
        }
        let message = format!(
            "Full-prefix episode summary unavailable ({reason}) for {model}; raw source remains uncovered. Configure summary_input=auto or summary_input=episode to use episode-only input"
        );
        // A fork over the window or byte limit can never fit at this cut, so
        // `auto` falls back to episode-only input; an explicit `fork` keeps the error.
        let mut source = bubblepaw_core::ProviderError::new(
            bubblepaw_core::ProviderErrorKind::Fatal,
            message.clone(),
        );
        source.fork_impossible = matches!(reason, "request_byte_limit" | "context_window_limit");
        anyhow!(message).context(source)
    }
    async fn run_fork_routes(
        &self,
        session_id: &str,
        prompt: fork_requests::ForkSummary<'_>,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        let roles = self.current_models().0;
        let mut total = Usage::default();
        let mut last_error = None;
        let mut attempt = 0;
        let routes = fork.provider.branch(&fork.request.model).map_or_else(
            || vec![fork.request.model.clone()],
            |branch| branch.routes(&fork.request.model),
        );
        for (route_index, route) in routes.iter().enumerate() {
            let mut output_attempt = 1;
            loop {
                attempt += 1;
                match summarize_fork_attempt(self, prompt, &fork, route, attempt).await {
                    Ok(mut result) => {
                        total.add(&result.usage);
                        result.usage = total;
                        return Ok(result);
                    }
                    Err(error) => {
                        if let Some(usage) = bubblepaw_core::ProviderError::of(&error)
                            .and_then(|error| error.usage.as_ref())
                        {
                            total.add(usage);
                        }
                        if bubblepaw_core::ProviderError::of(&error)
                            .is_some_and(|error| error.message == "cancelled")
                        {
                            return Err(with_episode_usage(error, total));
                        }
                        let invalid = error.downcast_ref::<InvalidMemoryOutput>().is_some();
                        let retry_output =
                            invalid && output_attempt < roles.summary.repeats.unwrap_or(1);
                        if let Some(trace) = &self.trace {
                            trace.runtime_info(json!({"event":"episode_fork_attempt_failed",
                                "mode":"fork","session_id":session_id,"model":route,"attempt":attempt,
                                "reason":if invalid { "invalid_memory_output" } else { "request_failed" },
                                "error":format!("{error:#}").chars().take(600).collect::<String>(),
                                "outcome":if retry_output { "retry_output" }
                                    else if routes.get(route_index+1).is_some() { "next_full_fork_route" } else { "exhausted" },
                                "next_route":routes.get(route_index+1),"input_policy_unchanged":true}));
                        }
                        last_error = Some(error);
                        if retry_output {
                            output_attempt += 1;
                            continue;
                        }
                        break;
                    }
                }
            }
        }
        Err(with_episode_usage(
            last_error.unwrap_or_else(|| {
                anyhow!("No compatible full-prefix episode route is configured")
            }),
            total,
        ))
    }
}
/// Preserve decision-error consumers and the complete LLM billing record. The
/// decision usage type carries only input/output totals, not cache or reasoning.
fn with_episode_usage(error: anyhow::Error, usage: Usage) -> anyhow::Error {
    let error = crate::provider::with_decision_usage(error, usage.clone().into());
    let mut source = bubblepaw_core::ProviderError::of(&error)
        .cloned()
        .expect("with_decision_usage always supplies a classified provider error");
    source.usage = Some(usage);
    error.context(source)
}
#[cfg(test)]
#[path = "episode_models_tests.rs"]
mod tests;
fn trace_call(
    trace: Option<&JsonlTrace>,
    kind: &str,
    model: &str,
    usage: &Usage,
    started: Instant,
    outcome: &str,
    extra: Option<Value>,
) {
    if let Some(trace) = trace {
        let mut record = json!({"event":"episode_model_call","kind":kind,"model":model,"input_tokens":usage.input_tokens,"output_tokens":usage.output_tokens,"cache_read_tokens":usage.cache_read_tokens,"cache_creation_tokens":usage.cache_creation_tokens,"reasoning_tokens":usage.reasoning_tokens,"latency_ms":started.elapsed().as_millis(),"outcome":outcome});
        // Extra fields (for example cache accounting metrics) merge into the record.
        if let (Some(Value::Object(fields)), Some(map)) = (extra, record.as_object_mut()) {
            map.extend(fields);
        }
        trace.runtime_info(record);
    }
}
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn summary_parts(text: &str, fallback: Option<&str>) -> (String, String) {
    if let Some((first, body)) = text.trim().split_once('\n')
        && let Some(title) = first.strip_prefix("# ").map(str::trim)
        && !title.is_empty()
        && !body.trim().is_empty()
    {
        return (title.into(), body.trim().into());
    }
    // A heading is presentation, not evidence. Derive bounded metadata without
    // rewriting accepted prose or fabricating a body.
    let title = text
        .lines()
        .chain(fallback.into_iter().flat_map(str::lines))
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
        .map(collapse)
        .unwrap_or_else(|| "Summary".into())
        .chars()
        .take(120)
        .collect();
    (title, text.into())
}

#[async_trait]
impl EpisodeModels for HttpEpisodeModels {
    fn gather_revision(&self) -> u64 {
        self.live.as_ref().map_or(0, |live| live.snapshot().id())
    }
    fn record_pressure_gather(&self, session: &str, force: bool) {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({"event":"episode_pressure_gather", "session_id":session,
                "force":force,"source_policy":if force { "short_complete_range" } else { "ordinary" }}));
        }
    }
    fn record_fork_fallback(&self, session: &str, reason: &str) {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({
                "event":"episode_fork_unavailable", "session_id":session,
                "reason":reason, "mode":"fork", "outcome":"error",
            }));
        }
    }
    fn has_history_tools(&self, session: &str) -> bool {
        self.history_tools_for(session)
    }
    async fn summarize_basic_fork(
        &self,
        input: BasicSummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        self.run_fork_routes(
            &input.session_id,
            fork_requests::ForkSummary::Basic(&input),
            fork,
        )
        .await
    }
    async fn summarize_fork(
        &self,
        input: SummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        self.run_fork_routes(
            &input.session_id,
            fork_requests::ForkSummary::Episode(&input),
            fork,
        )
        .await
    }
    fn record_shutdown_abort(
        &self,
        aborted_calls: usize,
        completed_results_uncommitted: usize,
        drain_timeout: std::time::Duration,
    ) {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({
                "event":"episode_drain_timeout", "aborted_calls":aborted_calls,
                "completed_results_uncommitted":completed_results_uncommitted,
                "drain_timeout_seconds":drain_timeout.as_secs_f64(),
                "usage_note":"Unfinished physical calls have unknown usage. Completed attempt usage is retained in the chat ledger even when the derived result is not committed.",
                "outcome":"error",
            }));
        }
    }
    fn record_drain_failure(&self, session: &str, error: &anyhow::Error) {
        let Some(trace) = &self.trace else { return };
        let provider = bubblepaw_core::ProviderError::of(error);
        let kind = match provider.map(|error| &error.kind) {
            Some(bubblepaw_core::ProviderErrorKind::Auth) => "auth",
            Some(bubblepaw_core::ProviderErrorKind::RateLimit { .. }) => "rate_limit",
            Some(bubblepaw_core::ProviderErrorKind::Context) => "context",
            Some(bubblepaw_core::ProviderErrorKind::Transient) => "transient",
            Some(bubblepaw_core::ProviderErrorKind::Fatal) => "fatal",
            None => "internal",
        };
        let usage = provider
            .and_then(|error| error.usage.clone())
            .or_else(|| decision_error_usage(error).map(Usage::from));
        // Error strings can contain provider payloads. Keep only categorical
        // metadata; trace queue/write failures remain visible via TraceStatus.
        trace.runtime_info(json!({
            "event":"episode_drain_failed", "session_id":session,
            "error_kind":kind, "usage":usage, "usage_scope":"failed_operation",
        }));
    }
    fn record_fork_context(&self, session: &str, request: &ModelRequest, cold: &[usize]) {
        self.context_route.record_fork(session, request, cold);
    }
    async fn summarize_basic(&self, input: BasicSummaryInput) -> Result<SummaryResult> {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({"event":"episode_summary_input", "mode":"episode",
                "policy":"basic", "session_id":input.session_id}));
        }
        let system = fork_requests::basic_summary_instructions(
            &input,
            self.history_tools_for(&input.session_id),
        );
        let user = format!(
            "SPAN TO SUMMARIZE:\n{}\n\nEND OF SPAN. Summarize the span above. Do not continue it and do not call tools.",
            input.span_text
        );
        let response = self
            .chat(
                "summary",
                &input.session_id,
                system,
                user,
                Some(bubblepaw_core::ContextState::SIDE_CALL_EPISODE_INPUT),
            )
            .await?;
        self.validate_summary_output("summary", &input.session_id, &response, &response.text)?;
        let (title, _) = summary_parts(&response.text, None);
        Ok(SummaryResult {
            title,
            summary: response.text,
            model: response.model,
            usage: response.usage,
            reasoning: response.reasoning,
        })
    }
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({"event":"episode_summary_input", "mode":"episode",
                "policy":"explicit", "session_id":input.session_id}));
        }
        let system =
            fork_requests::summary_instructions(&input, self.history_tools_for(&input.session_id));
        let turn = input
            .turn_request
            .as_ref()
            .map(|request| format!("TASK ANCHOR (read-only, may be a child task):\n{request}\n\n"))
            .unwrap_or_default();
        let user = format!(
            "{turn}PREVIOUS EPISODE (read-only):\n{}\n\nCURRENT EPISODE:\n{}\n\n{EPISODE_SUMMARY_CLOSE}",
            input.previous_summary.as_deref().unwrap_or("none"),
            input.episode_text
        );
        let response = self
            .chat(
                "summary",
                &input.session_id,
                system,
                user,
                Some(bubblepaw_core::ContextState::SIDE_CALL_EPISODE_INPUT),
            )
            .await?;
        self.validate_summary_output("summary", &input.session_id, &response, &response.text)?;
        let (title, _) = summary_parts(&response.text, input.turn_request.as_deref());
        Ok(SummaryResult {
            title,
            summary: response.text,
            model: response.model,
            usage: response.usage,
            reasoning: response.reasoning,
        })
    }
}
