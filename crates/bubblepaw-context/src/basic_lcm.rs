//! Pure single-stage LCM cut planning, verbatim user extraction, and rendering.
//! Contains no store, async runtime, or host types.

use crate::episodes::{
    HISTORY_RETRIEVAL_WITH_TOOLS, HISTORY_RETRIEVAL_WITHOUT_TOOLS, text_tokens, token_excerpt,
};
use crate::summarization::HISTORY_RETRIEVAL_INSTRUCTION;
use bubblepaw_ai::{Message, MessageOrigin, Role, is_typed_user};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const DEFAULT_RAW_TAIL_TOKENS: usize = 32_000;
pub const MIN_SUMMARY_TARGET_TOKENS: usize = 1_500;
pub const MAX_SUMMARY_TARGET_TOKENS: usize = 5_000;
pub const MAX_USER_MESSAGE_TOKENS: usize = 2_000;
pub const MAX_SPAN_USER_TOKENS: usize = 4_000;
pub const BASIC_SUMMARY_PROMPT: &str = include_str!("basic_summary_prompt.txt");

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LcmCompactor {
    #[default]
    Episodes,
    Basic,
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
    if prev_end >= counts.len() {
        return counts.len();
    }
    if tail_budget == 0 {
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

/// Extract verbatim user messages from a span, enforcing per-message and per-span
/// token budgets via head+tail clipping (`token_excerpt`).
pub fn extract_verbatim_users(
    messages: &[Message],
    per_msg_cap: usize,
    per_span_cap: usize,
) -> VerbatimUsers {
    let mut entries = Vec::new();
    let mut omitted = 0_usize;
    let mut remaining = per_span_cap;
    for message in messages.iter().filter(|message| is_verbatim_user(message)) {
        let text = message.text();
        if text.trim().is_empty() {
            continue;
        }
        let budget = per_msg_cap.min(remaining);
        if budget == 0 {
            omitted += 1;
            continue;
        }
        let clipped = if text_tokens(&text) <= budget {
            text.into_owned()
        } else {
            token_excerpt(&text, budget)
        };
        remaining = remaining.saturating_sub(text_tokens(&clipped));
        entries.push((message.id.clone(), clipped));
    }
    VerbatimUsers { entries, omitted }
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
pub fn render_basic_summary_prompt(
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
    let mut prompt = BASIC_SUMMARY_PROMPT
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
