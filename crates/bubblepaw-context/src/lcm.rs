//! Single-stage LCM configuration, cut planning, verbatim user extraction, and the summary prompt.

use crate::{
    episode_models::SummaryInput,
    lcm_archive::MemorySizes,
    lcm_tokens::{text_tokens, token_excerpt},
};
use anyhow::{Result, ensure};
use bubblepaw_ai::{Message, MessageOrigin, Role, is_typed_user};
use bubblepaw_core::{config_schema::RESTART, config_section};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, path::Path, sync::OnceLock, time::Duration};

pub const DEFAULT_RAW_TAIL_TOKENS: usize = 32_000;

pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.txt");

pub const HISTORY_RETRIEVAL_INSTRUCTION: &str = "Continue from this memory. It is shortened and covers only what came before the messages below, which are newer. It keeps the gist and pointers like [E3, messages 40-52], not every exact error, command, number or earlier version. When you need something about earlier work that is not stated here exactly, or two notes differ, open the episode or messages with history_read, or find them with history_search, before you answer or act on it. A file in the workspace does not tell you what the user said.";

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
        /// Target tokens per episode; 0 uses the window's memory size.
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

    pub fn memory_sizes(&self) -> MemorySizes {
        let mut sizes = MemorySizes::for_window(self.usable_window());
        if self.lcm.summary_target_tokens > 0 {
            sizes.episode = self.lcm.summary_target_tokens;
        }
        sizes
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
        let cut = before_fresh_request(history, complete_prefix_end(history, limit), prev_end);
        return (cut > prev_end).then_some(cut);
    }
    let mut cut = complete_prefix_end(history, limit);
    let kept_tokens: usize = counts.get(cut..).map_or(0, |slice| slice.iter().sum());
    if cut <= prev_end || kept_tokens >= threshold {
        cut = complete_prefix_end(history, history.len());
    }
    cut = before_fresh_request(history, cut, prev_end);
    (cut > prev_end).then_some(cut)
}

/// A request the model has not acted on yet stays in the live chat.
fn before_fresh_request(history: &[Message], mut cut: usize, prev_end: usize) -> usize {
    while cut > 0 && cut < history.len() && is_typed_user(&history[cut - 1]) && cut - 1 > prev_end {
        cut -= 1;
    }
    cut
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
    let shrunk = before_fresh_request(history, complete_prefix_end(history, limit), prev_end);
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

fn prompt_template() -> &'static [String; 4] {
    static TEMPLATE: OnceLock<[String; 4]> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        // A Windows checkout can hold CRLF line ends.
        let prompt = SUMMARY_PROMPT.replace("\r\n", "\n");
        let (base, rest) = prompt.split_once("@@ running\n").unwrap();
        let (running, rest) = rest.split_once("@@ archive_task\n").unwrap();
        let (task, form) = rest.split_once("@@ archive_form\n").unwrap();
        [
            base,
            running.trim_end_matches('\n'),
            task.trim_end_matches('\n'),
            form,
        ]
        .map(str::to_owned)
    })
}

fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &rest[start + 1..start + end];
        if let Some((_, value)) = values.iter().find(|(name, _)| *name == key) {
            out.push_str(value);
        } else {
            out.push_str(&rest[start..start + end + 1]);
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}
pub fn render_summary_prompt(input: &SummaryInput) -> String {
    let [base, running_tpl, task_tpl, form_tpl] = prompt_template();
    let first = input.first.to_string();
    let last = input.last.to_string();
    let episode = input.episode.to_string();
    let episode_tokens = input.episode_tokens.to_string();
    let list_tokens = input.list_tokens.to_string();
    let running = if input.running {
        fill(running_tpl, &[("{last}", &last)])
    } else {
        String::new()
    };
    let has_archive = !input.leaving.trim().is_empty();
    let archive_task = if has_archive {
        let archive = if input.archive.trim().is_empty() {
            "(empty)"
        } else {
            input.archive.trim()
        };
        let archive_tokens = input.archive_tokens.to_string();
        let leaving_text = if input.leaving_text.is_empty() {
            "The leaving episodes stand in the memory above under their numbers.".to_owned()
        } else {
            format!(
                "Leaving episodes that are not in the memory above:\n{}",
                input.leaving_text
            )
        };
        fill(
            task_tpl,
            &[
                ("{leaving}", input.leaving.trim()),
                ("{archive_tokens}", &archive_tokens),
                ("{archive}", archive),
                ("{leaving_text}", &leaving_text),
            ],
        )
    } else {
        String::new()
    };
    let archive_form = if has_archive { form_tpl } else { "" };
    let users = if input.users.trim().is_empty() {
        "(none)"
    } else {
        input.users.trim()
    };
    let list = if input.list.trim().is_empty() {
        "(empty)"
    } else {
        input.list.trim()
    };
    let mut prompt = fill(
        base,
        &[
            ("{first}", &first),
            ("{last}", &last),
            ("{users}", users),
            ("{episode}", &episode),
            ("{episode_tokens}", &episode_tokens),
            ("{list_tokens}", &list_tokens),
            ("{list}", list),
            ("{running}", &running),
            ("{archive_task}", &archive_task),
            ("{archive_form}", &archive_form),
        ],
    );
    if let Some(focus) = input
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        prompt.push_str(&format!(
            "\n\nFor this manual compaction, preserve the details needed for this user focus while retaining the summary requirements above:\n{focus}"
        ));
    }
    prompt
}
