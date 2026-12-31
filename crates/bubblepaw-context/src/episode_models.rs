//! Summary model trait, request/response types, and output validation.
use crate::lcm_archive::Record;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bubblepaw_core::{ModelRequest, Provider, Usage};
use serde_json::Value;
use std::sync::Arc;

/// Closes every span-only summary request after the transcript so the model
/// does not treat the final tool output as its turn to act.
pub const SUMMARY_CLOSE: &str =
    "END OF SPAN. Summarize the span above. Do not continue it and do not call tools.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryInput {
    pub session_id: String,
    /// Extra instruction for this explicit compaction only.
    pub focus: Option<String>,
    pub span_text: String,
    pub first: usize,
    pub last: usize,
    /// The typed messages of the span with their numbers: previews for the
    /// one-piece request, whole for the request that follows a forked report.
    pub users: String,
    pub episode: usize,
    pub episode_tokens: usize,
    pub list_tokens: usize,
    pub list: String,
    pub running: bool,
    pub leaving: String,
    /// The leaving episodes in full.
    pub leaving_text: String,
    pub archive_tokens: usize,
    pub archive: String,
}

impl SummaryInput {
    /// The typed messages of the span, if there are any.
    pub fn typed_users(&self) -> Option<&str> {
        let users = self.users.trim();
        (!users.is_empty() && users != "(none)").then_some(users)
    }

    /// Whether `record` can change: the list after typed messages in the span,
    /// the index when episodes leave the context now.
    pub fn can_change(&self, record: Record) -> bool {
        match record {
            Record::List => self.typed_users().is_some(),
            Record::Index => !self.leaving.trim().is_empty(),
        }
    }
}

#[derive(Clone)]
pub struct EpisodeFork {
    pub request: ModelRequest,
    pub first_message_id: String,
    pub last_message_id: String,
    /// The last message the fork sees: `last_message_id` or a later one.
    pub end_message_id: String,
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
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult>;

    fn has_history_tools(&self, _session: &str) -> bool {
        true
    }

    /// Completes a forked report with the list and the index, each in a request of
    /// its own when it can change. `fork` is the one that wrote the report. The default is for adapters whose fork summary
    /// already carries them.
    async fn complete_report(
        &self,
        _input: SummaryInput,
        _fork: EpisodeFork,
        report: SummaryResult,
    ) -> Result<SummaryResult> {
        Ok(report)
    }

    /// A short note on the open work and what it cost, from a fork at the end of
    /// the chat.
    async fn note_fork(
        &self,
        _input: SummaryInput,
        _fork: EpisodeFork,
    ) -> Result<Option<(String, Usage)>> {
        Ok(None)
    }

    async fn summarize_fork(
        &self,
        _input: SummaryInput,
        _fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        Err(anyhow!(
            "This summary adapter does not support full-prefix summary forks; configure summary_input=auto or summary_input=episode to use span-only input"
        ))
    }

    /// Preserve host-owned tier annotations without changing the public fork payload.
    fn record_fork_context(&self, _session: &str, _request: &ModelRequest, _cold: &[usize]) {}

    fn record_fork_fallback(&self, _session: &str, _reason: &str) {}
}

/// Reject executable/protocol responses without imposing a cosmetic length or
/// requiring one heading style. Prose may quote protocol evidence in a fenced
/// block or inline code span; unquoted markup anywhere is not memory.
pub fn summary_output_reason(_kind: &str, text: &str) -> Option<&'static str> {
    let text = text.trim().trim_start_matches('\u{feff}').trim();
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
    if ACTION
        .get_or_init(|| {
            regex::Regex::new(
                r"^(?:(?:const|let|var)\s+[A-Za-z_$][A-Za-z0-9_$]*\s*=\s*)?(?:(?:return|await)\s+)*tools\.[A-Za-z_$][A-Za-z0-9_$]*\s*\(",
            )
            .unwrap()
        })
        .is_match(body)
    {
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
