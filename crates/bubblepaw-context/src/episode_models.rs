//! Episode model trait, request/response types, and output validation.
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{ModelRequest, Provider, Usage};
use serde_json::Value;
use std::sync::Arc;

/// Closes every episode-only summary request, after the transcript, so the
/// model does not take the transcript's last tool output as its turn to act.
pub const EPISODE_SUMMARY_CLOSE: &str = "END OF CURRENT EPISODE. Summarize the episode above. Do not continue it and do not call tools.";

#[derive(Clone, Debug)]
pub struct BasicSummaryInput {
    pub session_id: String,
    pub focus: Option<String>,
    pub span_text: String,
    pub target_tokens: usize,
    pub has_prior_summaries: bool,
}

#[derive(Clone, Debug)]
pub struct SummaryInput {
    /// Extra instruction for this explicit compaction only.
    pub focus: Option<String>,
    pub session_id: String,
    pub previous_summary: Option<String>,
    pub turn_request: Option<String>,
    pub episode_text: String,
    pub cap: usize,
}

#[derive(Clone)]
pub struct EpisodeFork {
    pub request: ModelRequest,
    pub first_message_id: String,
    pub last_message_id: String,
    /// The immutable provider generation used to prepare the captured request.
    pub provider: Arc<dyn Provider>,
    pub max_request_bytes: usize,
    pub context_window: Option<usize>,
    /// Physical output reservation when the provider request has no hard limit.
    pub output_reserve_tokens: usize,
    /// False for a cold candidate captured before a main dispatch was possible.
    pub dispatched: bool,
}

#[derive(Clone, Debug)]
pub struct SummaryResult {
    pub title: String,
    pub summary: String,
    pub model: String,
    pub usage: Usage,
    pub reasoning: Option<String>,
}

#[async_trait]
pub trait EpisodeModels: Send + Sync {
    /// Stable model/config generation for automatic gather failure suppression.
    fn gather_revision(&self) -> u64 {
        0
    }
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult>;
    fn has_history_tools(&self, _session: &str) -> bool {
        true
    }
    async fn summarize_basic(&self, input: BasicSummaryInput) -> Result<SummaryResult> {
        self.summarize(SummaryInput {
            focus: input.focus,
            session_id: input.session_id,
            previous_summary: None,
            turn_request: None,
            episode_text: input.span_text,
            cap: input.target_tokens,
        })
        .await
    }
    async fn summarize_basic_fork(
        &self,
        input: BasicSummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        self.summarize_fork(
            SummaryInput {
                focus: input.focus,
                session_id: input.session_id,
                previous_summary: None,
                turn_request: None,
                episode_text: input.span_text,
                cap: input.target_tokens,
            },
            fork,
        )
        .await
    }
    async fn summarize_fork(
        &self,
        _input: SummaryInput,
        _fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        Err(anyhow!(
            "This episode adapter does not support full-prefix summary forks; configure summary_input=auto or summary_input=episode to use episode-only input"
        ))
    }
    /// Preserve host-owned tier annotations without changing the public fork payload.
    fn record_fork_context(&self, _session: &str, _request: &ModelRequest, _cold: &[usize]) {}
    fn record_fork_fallback(&self, _session: &str, _reason: &str) {}
    fn record_pressure_gather(&self, _session: &str, _force: bool) {}
    /// Best-effort diagnostic only; failure to write observations must not change
    /// canonical coverage or turn a successful model result into a failure.
    fn record_drain_failure(&self, _session: &str, _error: &anyhow::Error) {}
    /// Best-effort diagnostic before a timed-out shutdown aborts gathering.
    fn record_shutdown_abort(
        &self,
        _aborted_calls: usize,
        _completed_results_uncommitted: usize,
        _drain_timeout: std::time::Duration,
    ) {
    }
}

/// Reject executable/protocol responses, without imposing a cosmetic length or
/// requiring one heading style. Prose may quote protocol evidence in a fenced
/// block or inline code span; unquoted markup anywhere is not memory.
pub fn summary_output_reason(kind: &str, text: &str) -> Option<&'static str> {
    let cleaned = if kind == "chapter" {
        text.lines()
            .filter(|line| !line.trim_start().starts_with("Related:"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_owned()
    };
    let text = cleaned.trim().trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Some("empty_output");
    }
    let body = if text.starts_with('#') {
        let (title, body) = text.split_once('\n').unwrap_or((text, ""));
        if title.trim_start_matches('#').trim().is_empty() {
            return Some("empty_title");
        }
        if body.trim().is_empty() {
            return Some("empty_summary_body");
        }
        body.trim()
    } else {
        text
    };
    let body = if body.starts_with("```") && body.ends_with("```") {
        body.split_once('\n')
            .map(|(_, value)| value[..value.len().saturating_sub(3)].trim())
            .unwrap_or(body)
    } else {
        body
    };
    let lower = body.to_lowercase();
    if ["[tool_calls]", "<|tool_call", "<|python_tag|>"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Some("tool_protocol_output");
    }
    if let Some(reason) = embedded_markup_reason(&unquoted_text(body)) {
        return Some(reason);
    }
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let is_call = |value: &Value| {
            value.get("tool_calls").is_some()
                || value.get("function_call").is_some()
                || ((value.get("name").is_some()
                    || value.get("tool").is_some()
                    || value.get("function").is_some())
                    && (value.get("arguments").is_some() || value.get("args").is_some()))
        };
        if is_call(&value)
            || value
                .as_array()
                .is_some_and(|items| !items.is_empty() && items.iter().all(is_call))
        {
            return Some("tool_action_output");
        }
    }
    static ACTION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if ACTION.get_or_init(|| regex::Regex::new(r"^(?:(?:const|let|var)\s+[A-Za-z_$][A-Za-z0-9_$]*\s*=\s*)?(?:(?:return|await)\s+)*tools\.[A-Za-z_$][A-Za-z0-9_$]*\s*\(").unwrap()).is_match(body) {
        return Some("tool_action_output");
    }
    None
}

fn embedded_markup_reason(text: &str) -> Option<&'static str> {
    static PROTOCOL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TRANSCRIPT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let protocol = PROTOCOL.get_or_init(|| {
        regex::Regex::new(
            r"(?i)<\s*/?\s*[|｜]*\s*dsml|</?\s*(?:invoke|tool_calls?|function_calls?)\b|<function=|<\|tool_call|<\|python_tag\|>|\*\*\*\s*begin patch",
        )
        .unwrap()
    });
    if protocol.is_match(text) {
        return Some("tool_protocol_output");
    }
    let transcript = TRANSCRIPT.get_or_init(|| {
        regex::Regex::new(
            r"(?m)^[ \t]*(?:Tool call \S+ \([^)\n]*\) arguments\b|Tool call ID: \S|\[tool output \S+, \d+ chars, (?:ok|error)\]|\[\S+ (?:User|Assistant|Tool|System)\][ \t]*$|\[source \S+: (?:Typed request|ChildTask instruction|Generated context))",
        )
        .unwrap()
    });
    transcript.is_match(text).then_some("transcript_output")
}

fn unquoted_text(text: &str) -> String {
    let mut kept = Vec::new();
    let mut fence: Option<(&str, Vec<&str>)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"]
            .into_iter()
            .find(|marker| trimmed.starts_with(marker));
        match (&mut fence, marker) {
            (Some((open, _)), Some(marker)) if *open == marker => fence = None,
            (Some((_, held)), _) => held.push(line),
            (None, Some(marker)) => fence = Some((marker, vec![line])),
            (None, None) => kept.push(line),
        }
    }
    if let Some((_, held)) = fence {
        kept.extend(held);
    }
    static INLINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let inline = INLINE.get_or_init(|| regex::Regex::new(r"``[^\n]+?``|`[^`\n]+`").unwrap());
    inline.replace_all(&kept.join("\n"), "").into_owned()
}
