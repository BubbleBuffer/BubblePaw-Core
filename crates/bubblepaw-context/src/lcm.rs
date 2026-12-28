//! Single-stage LCM configuration, cut planning, verbatim user extraction, and rendering.

use crate::lcm_tokens::{text_tokens, token_excerpt};
use anyhow::{Result, ensure};
use bubblepaw_ai::{Message, MessageOrigin, Role, is_typed_user};
use bubblepaw_core::{config_schema::RESTART, config_section};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, path::Path, time::Duration};

pub const DEFAULT_RAW_TAIL_TOKENS: usize = 32_000;
pub const MIN_SUMMARY_TARGET_TOKENS: usize = 1_500;
pub const MAX_SUMMARY_TARGET_TOKENS: usize = 5_000;

pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");

pub const HISTORY_RETRIEVAL_WITH_TOOLS: &str = "History lookup: history_read and history_search are available, so the next agent can retrieve original messages and tool results using their exact source message and tool-call IDs.";

pub const HISTORY_RETRIEVAL_WITHOUT_TOOLS: &str = "History lookup: history retrieval tools are not available to the next agent, so it cannot inspect earlier messages by ID. Treat source/call IDs as compact provenance labels only, and include the actual values, rules, definitions, snippets and working details needed to continue inside this summary.";

pub const HISTORY_RETRIEVAL_INSTRUCTION: &str = "Continue from this memory. Original messages remain available through the history_search and history_read tools. Retrieve only when a needed detail is missing, ambiguous or conflicting, or original wording is required; a fact being summarized does not itself require a lookup.";

/// Follows the runtime inventory after an applied compaction, so the last thing
/// the model reads is to go on and not a status line that invites a recap.
pub const RESUME_AFTER_COMPACTION: &str = "The conversation was just summarized to save space. That is not the end of the task, and the messages after the summary are newer than it. Carry on with the user's latest request from where you were until it is finished. Do not stop to recap.";

/// Input policy for span summary calls.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeSummaryInput {
    /// Fork the main request's prefix when the captured route's provider supports
    /// summary forks; otherwise fall back to span-only input.
    #[default]
    Auto,
    /// Always fork the main prefix; an unsupported provider is an error.
    Fork,
    /// Always summarize from the rendered span input.
    Episode,
}

config_section! {
    /// Single-stage LCM configuration under `[context.lcm]`.
    #[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
    #[serde(default)]
    pub struct LcmConfig {
        pub summary_input: EpisodeSummaryInput => RESTART,
        /// Target tokens per span summary; 0 scales as `clamp(span_tokens / 40, 1500, 5000)`.
        pub summary_target_tokens: usize => RESTART,
        /// 0 retains complete tool results/arguments in span-only input; positive values budget lossy excerpts.
        pub tool_evidence_tokens: usize => RESTART,
        pub raw_tail_tokens: usize => RESTART,
        pub output_reserve_tokens: usize => RESTART,
        #[serde(default)]
        pub child_compact_threshold_tokens: Option<usize> => RESTART,
    }
}

impl Default for LcmConfig {
    fn default() -> Self {
        Self {
            summary_input: EpisodeSummaryInput::Auto,
            summary_target_tokens: 0,
            tool_evidence_tokens: 0,
            raw_tail_tokens: DEFAULT_RAW_TAIL_TOKENS,
            output_reserve_tokens: 16_000,
            child_compact_threshold_tokens: Some(100_000),
        }
    }
}

impl LcmConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.raw_tail_tokens > 0,
            "context.lcm.raw_tail_tokens must be positive"
        );
        ensure!(
            self.child_compact_threshold_tokens != Some(0),
            "context.lcm.child_compact_threshold_tokens must be positive"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct SummaryConfig {
    pub lcm: LcmConfig,
    pub context_window: Option<usize>,
    pub threshold_cap: usize,
    /// Tokens this one request needs besides the prepared context.
    pub pressure_tokens: usize,
    pub timeout: Duration,
    pub max_request_bytes: usize,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            lcm: LcmConfig::default(),
            context_window: None,
            threshold_cap: 200_000,
            pressure_tokens: 0,
            timeout: Duration::from_secs(180),
            max_request_bytes: 2 * 1024 * 1024,
        }
    }
}

impl SummaryConfig {
    pub fn threshold(&self) -> usize {
        self.usable_window()
            .saturating_sub(self.lcm.output_reserve_tokens)
            .saturating_sub(self.pressure_tokens)
    }

    fn usable_window(&self) -> usize {
        self.context_window
            .unwrap_or(self.threshold_cap)
            .min(self.threshold_cap)
    }

    /// Room for the user's own messages in one summarized span: an eighth of the
    /// window. It leaves out what differs between requests of a chat, so its
    /// rendered summaries stay byte-identical.
    pub fn user_message_budget(&self) -> usize {
        (self.usable_window() / 8).max(2_000)
    }
}

/// Local metadata is a capacity hint, not a tokenizer or an effective-window multiplier.
pub fn cached_context_window(path: &Path, model: &str) -> Option<usize> {
    let cache: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    cache["models"]
        .as_array()?
        .iter()
        .find(|entry| entry["slug"].as_str() == Some(model))?["context_window"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
}

#[doc(hidden)]
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[doc(hidden)]
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerbatimUsers {
    pub entries: Vec<(String, String)>,
    pub omitted: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LcmSpan {
    pub ordinal: usize,
    pub first_message_id: String,
    pub last_message_id: String,
    pub body: String,
}

/// Target summary tokens for a span: honors positive explicit targets, else
/// scales as `span_tokens / 40` clamped to `[1_500, 5_000]`.
pub fn summary_target_tokens(span_tokens: usize, configured_target: usize) -> usize {
    if configured_target > 0 {
        configured_target
    } else {
        (span_tokens / 40).clamp(MIN_SUMMARY_TARGET_TOKENS, MAX_SUMMARY_TARGET_TOKENS)
    }
}

/// Upper semantic token bound `target + target / 3`.
pub fn summary_limit_tokens(target: usize) -> usize {
    target.saturating_add(target / 3)
}

/// Effective raw tail kept during automatic compaction: `min(raw_tail_tokens, threshold / 4)`.
pub fn effective_raw_tail(raw_tail_tokens: usize, threshold: usize) -> usize {
    raw_tail_tokens.min(threshold / 4)
}

/// Largest exclusive prefix end `<= limit` with no pending tool calls.
pub fn complete_prefix_end(history: &[Message], limit: usize) -> usize {
    let mut pending = HashSet::new();
    let mut end = 0;
    for (index, message) in history.iter().take(limit).enumerate() {
        for call in &message.tool_calls {
            pending.insert(call.id.as_str());
        }
        if let Some(call_id) = &message.tool_call_id {
            pending.remove(call_id.as_str());
        }
        if pending.is_empty() {
            end = index + 1;
        }
    }
    end
}

/// Index where the raw tail begins inside `prev_end..counts.len()` so the tail
/// has at least `tail_budget` tokens (or `prev_end` if total < budget).
pub fn tail_start(counts: &[usize], prev_end: usize, tail_budget: usize) -> usize {
    if prev_end >= counts.len() || tail_budget == 0 {
        return counts.len();
    }
    let mut tokens = 0_usize;
    for index in (prev_end..counts.len()).rev() {
        tokens = tokens.saturating_add(counts[index]);
        if tokens >= tail_budget {
            return index;
        }
    }
    prev_end
}

/// Plan the exclusive cut index `> prev_end` for a single compaction span.
pub fn plan_cut(
    history: &[Message],
    counts: &[usize],
    prev_end: usize,
    raw_tail_tokens: usize,
    threshold: usize,
    manual: bool,
) -> Option<usize> {
    if prev_end >= history.len() || prev_end >= counts.len() {
        return None;
    }
    let tail_budget = effective_raw_tail(raw_tail_tokens, threshold);
    let mut limit = tail_start(counts, prev_end, tail_budget);
    if manual {
        if let Some(last_user) = history.iter().rposition(is_typed_user) {
            limit = limit.max(last_user);
        }
        let cut = complete_prefix_end(history, limit);
        return (cut > prev_end).then_some(cut);
    }
    let mut cut = complete_prefix_end(history, limit);
    let kept_tokens: usize = counts.get(cut..).map_or(0, |slice| slice.iter().sum());
    if cut <= prev_end || kept_tokens >= threshold {
        cut = complete_prefix_end(history, history.len());
    }
    (cut > prev_end).then_some(cut)
}

/// Smallest complete prefix end `>= limit`: a tool group that straddles `limit`
/// goes wholly before the cut, so a call is never split from its result.
fn next_complete_boundary(history: &[Message], limit: usize) -> usize {
    let mut pending = HashSet::new();
    for (index, message) in history.iter().enumerate() {
        for call in &message.tool_calls {
            pending.insert(call.id.as_str());
        }
        if let Some(call_id) = &message.tool_call_id {
            pending.remove(call_id.as_str());
        }
        if index + 1 >= limit && pending.is_empty() {
            return index + 1;
        }
    }
    history.len()
}

/// Cut for pressure compaction (provider overflow or a request over the byte
/// cap). Like `plan_cut`, but when the retained tail overshoots its budget by
/// more than the span being summarized could free, the cut moves past the
/// message or tool group that straddles the budget so the raw tail fits it.
pub fn plan_cut_squeezed(
    history: &[Message],
    counts: &[usize],
    prev_end: usize,
    raw_tail_tokens: usize,
    threshold: usize,
) -> Option<usize> {
    if prev_end >= history.len() || prev_end >= counts.len() {
        return None;
    }
    let budget = effective_raw_tail(raw_tail_tokens, threshold);
    let mut cut = complete_prefix_end(history, tail_start(counts, prev_end, budget));
    let kept: usize = counts.get(cut..).map_or(0, |slice| slice.iter().sum());
    if kept > budget {
        let span: usize = counts.get(prev_end..cut).map_or(0, |s| s.iter().sum());
        if cut <= prev_end || kept >= threshold || span < kept - budget {
            let mut fit = counts.len();
            let mut tokens = 0_usize;
            for index in (prev_end..counts.len()).rev() {
                if tokens.saturating_add(counts[index]) > budget {
                    break;
                }
                tokens += counts[index];
                fit = index;
            }
            cut = cut.max(next_complete_boundary(history, fit));
        }
    } else if cut <= prev_end {
        cut = complete_prefix_end(history, history.len());
    }
    (cut > prev_end).then_some(cut)
}

/// Step `cut` backward once to the largest complete boundary whose span tokens fit
/// within `max_span_tokens`, provided it still covers at least 25% of the planned span.
pub fn shrink_cut_for_fork(
    history: &[Message],
    counts: &[usize],
    prev_end: usize,
    cut: usize,
    max_span_tokens: usize,
) -> Option<usize> {
    if cut <= prev_end || cut > history.len() || cut > counts.len() {
        return None;
    }
    let original_tokens: usize = counts[prev_end..cut].iter().sum();
    if original_tokens == 0 {
        return None;
    }
    let min_tokens = original_tokens.div_ceil(4);
    let mut acc = 0_usize;
    let mut limit = prev_end;
    for (offset, &tokens) in counts[prev_end..cut].iter().enumerate() {
        if acc.saturating_add(tokens) > max_span_tokens {
            break;
        }
        acc = acc.saturating_add(tokens);
        limit = prev_end + offset + 1;
    }
    if limit <= prev_end || limit >= cut {
        return None;
    }
    let shrunk = complete_prefix_end(history, limit);
    if shrunk <= prev_end || shrunk >= cut {
        return None;
    }
    let shrunk_tokens: usize = counts[prev_end..shrunk].iter().sum();
    (shrunk_tokens >= min_tokens).then_some(shrunk)
}

/// Whether `message` is a human request or delegated `ChildTask` instruction
/// that should be preserved verbatim inside its span.
pub fn is_verbatim_user(message: &Message) -> bool {
    is_typed_user(message)
        || (message.role == Role::User && message.origin == Some(MessageOrigin::ChildTask))
}

/// The user's messages of a span, whole as long as they fit `budget` tokens
/// together. Beyond that the longest are shortened in the middle first, so one
/// huge paste never pushes out a short instruction. Only when that would leave
/// every message a few words are the oldest omitted.
pub fn extract_verbatim_users(messages: &[Message], budget: usize) -> VerbatimUsers {
    const SHORTEST_EXCERPT: usize = 100;
    let mut kept: Vec<_> = messages
        .iter()
        .filter(|message| is_verbatim_user(message))
        .map(|message| (message.id.clone(), message.text().into_owned()))
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(id, text)| (text_tokens(&text), id, text))
        .collect();
    let mut omitted = 0;
    let mut cap = longest_within(kept.iter().map(|entry| entry.0), budget);
    while cap < SHORTEST_EXCERPT && kept.len() > 1 {
        kept.remove(0);
        omitted += 1;
        cap = longest_within(kept.iter().map(|entry| entry.0), budget);
    }
    let entries = kept
        .into_iter()
        .map(|(_, id, text)| (id, token_excerpt(&text, cap)))
        .collect();
    VerbatimUsers { entries, omitted }
}

/// The largest length to which texts can be shortened so that all fit `budget`.
fn longest_within(lengths: impl Iterator<Item = usize>, budget: usize) -> usize {
    let mut lengths: Vec<_> = lengths.collect();
    lengths.sort_unstable();
    let mut left = budget;
    for (index, length) in lengths.iter().enumerate() {
        let share = left / (lengths.len() - index);
        if *length > share {
            return share;
        }
        left -= length;
    }
    usize::MAX
}

/// Render one span's body from its verbatim user messages and model summary.
pub fn render_span_body(users: &VerbatimUsers, summary: &str) -> String {
    let summary = summary.trim();
    if users.entries.is_empty() && users.omitted == 0 {
        return format!("### State & progress\n{summary}");
    }
    let mut out = String::from("### User messages (verbatim)\n");
    for (id, text) in &users.entries {
        out.push_str(&format!("- [{id}] {text}\n"));
    }
    if users.omitted > 0 {
        out.push_str(&format!(
            "- [+{} more user message(s) omitted at span cap; retrieve via history_read]\n",
            users.omitted
        ));
    }
    out.push_str("\n### State & progress\n");
    out.push_str(summary);
    out
}

/// Render all immutable spans into the single `<harness kind="lcm_memory">` message
/// and return the byte end offsets of each span within that text.
pub fn render_lcm_message(spans: &[LcmSpan], has_history_tools: bool) -> (String, Vec<usize>) {
    let mut out = String::from("<harness kind=\"lcm_memory\">\n");
    let mut span_ends = Vec::with_capacity(spans.len());
    for (index, span) in spans.iter().enumerate() {
        if index > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format!(
            "## Summary {} ({}..{})\n{}",
            span.ordinal, span.first_message_id, span.last_message_id, span.body
        ));
        span_ends.push(out.len());
    }
    if has_history_tools {
        out.push_str("\n\n");
        out.push_str(HISTORY_RETRIEVAL_INSTRUCTION);
    }
    out.push_str("\n</harness>");
    (out, span_ends)
}

/// Render the single-stage LCM summary system prompt.
pub fn render_summary_prompt(
    target: usize,
    limit: usize,
    has_history_tools: bool,
    has_prior_summaries: bool,
    focus: Option<&str>,
) -> String {
    let retrieval = if has_history_tools {
        HISTORY_RETRIEVAL_WITH_TOOLS
    } else {
        HISTORY_RETRIEVAL_WITHOUT_TOOLS
    };
    let prior_note = if has_prior_summaries {
        "Earlier span summaries remain visible verbatim above. Record only new or updated standing facts from this span (explicitly noting when an update supersedes an earlier fact); do not re-copy unchanged standing facts from earlier spans."
    } else {
        "Record all durable standing facts established in this span."
    };
    let mut prompt = SUMMARY_PROMPT
        .replace("{target}", &target.to_string())
        .replace("{limit}", &limit.to_string())
        .replace("{retrieval}", retrieval)
        .replace("{prior_note}", prior_note);
    if let Some(focus) = focus.map(str::trim).filter(|text| !text.is_empty()) {
        prompt.push_str(&format!(
            "\n\nFor this manual compaction, preserve the details needed for this user focus while retaining the summary requirements above:\n{focus}"
        ));
    }
    prompt
}
