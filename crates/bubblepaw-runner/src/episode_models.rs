//! Episode model adapters. Credentials and HTTP payloads never enter the archive or trace.
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_context::lcm_archive::{Record, quote_markers, record_reply};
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
use fork_requests::{note_fork_attempt, summarize_fork_attempt};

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
        prompt: &SummaryInput,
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
    async fn summarize_fork(
        &self,
        input: SummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        self.run_fork_routes(&input.session_id, &input, fork).await
    }
    async fn complete_report(
        &self,
        input: SummaryInput,
        fork: EpisodeFork,
        mut report: SummaryResult,
    ) -> Result<SummaryResult> {
        let written = report.summary.clone();
        // The report is stored beside the list and the index: none of its own
        // lines may read as the start of one.
        report.summary = quote_markers(&written);
        let mut blocks = Vec::new();
        // One after the other: the request log holds one open request per kind.
        for record in [Record::Index, Record::List] {
            let Some(prompt) = crate::lcm::render_record_prompt(record, &input, &written) else {
                continue;
            };
            let response = self
                .chat(
                    "summary",
                    &input.session_id,
                    prompt,
                    Some(bubblepaw_core::ContextState::SIDE_CALL_EPISODE_INPUT),
                    &|text| record_reply(text, record).is_some(),
                    Some(&fork),
                )
                .await?;
            blocks.push(record_reply(&response.text, record).expect("the reply was accepted"));
            report.usage.add(&response.usage);
        }
        if !input.can_change(Record::List) {
            blocks.push("=== STILL APPLIES ===\nunchanged".to_owned());
        }
        report.summary.push_str("\n\n");
        report.summary.push_str(&blocks.join("\n\n"));
        Ok(report)
    }
    async fn note_fork(
        &self,
        input: SummaryInput,
        fork: EpisodeFork,
    ) -> Result<Option<(String, Usage)>> {
        note_fork_attempt(self, &input, &fork).await.map(Some)
    }
    fn record_fork_context(&self, session: &str, request: &ModelRequest, cold: &[usize]) {
        self.context_route.record_fork(session, request, cold);
    }
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        if let Some(trace) = &self.trace {
            trace.runtime_info(json!({"event":"episode_summary_input", "mode":"episode",
                "session_id":input.session_id}));
        }
        let system = crate::lcm::render_summary_prompt(&input);
        let user = format!("SPAN TO SUMMARIZE:\n{}\n\n{SUMMARY_CLOSE}", input.span_text);
        let response = self
            .chat(
                "summary",
                &input.session_id,
                (system, user),
                Some(bubblepaw_core::ContextState::SIDE_CALL_EPISODE_INPUT),
                &|_| true,
                None,
            )
            .await?;
        // The last resort: a reply without a report is kept as it is.
        let text = match fork_requests::report_start(&response.text) {
            Some(at) => response.text[at..].to_owned(),
            None => response.text.clone(),
        };
        self.validate_summary_output("summary", &input.session_id, &response, &text)?;
        let (title, _) = summary_parts(&text, None);
        Ok(SummaryResult {
            title,
            summary: text,
            model: response.model,
            usage: response.usage,
            reasoning: response.reasoning,
        })
    }
}
