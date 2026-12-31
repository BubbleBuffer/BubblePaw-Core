//! The `<harness kind="lcm_memory">` message: archive, recent episodes and the standing list.
use crate::{
    lcm::{HISTORY_RETRIEVAL_INSTRUCTION, extract_verbatim_users, is_verbatim_user},
    lcm_archive::{self, EpisodeSummary, MemorySizes},
    lcm_tokens::text_tokens,
};
use anyhow::Result;
use bubblepaw_ai::{Message, Role};
use bubblepaw_core::ContextEpisode;

const OPENING: &str = "<harness kind=\"lcm_memory\">\n";
const ARCHIVE_HEADING: &str =
    "## Index of earlier episodes (abridged; open an episode or its messages for exact details)";
const LIST_HEADING: &str = "## What the user said that still applies";

/// A stored summary and the messages `start..end` it covers.
pub struct MemoryEpisode<'a> {
    pub episode: &'a ContextEpisode,
    pub start: usize,
    pub end: usize,
}

impl EpisodeSummary for MemoryEpisode<'_> {
    fn summary(&self) -> &str {
        &self.episode.summary
    }
    fn title(&self) -> &str {
        &self.episode.title
    }
    fn ordinal(&self) -> usize {
        self.episode.ordinal
    }
    fn rendered(&self) -> String {
        render_episode(self)
    }
}

pub(crate) fn render_episode(item: &MemoryEpisode<'_>) -> String {
    let parsed = lcm_archive::parse(&item.episode.summary, &item.episode.title);
    format!(
        "## Episode {} (messages {}-{}): {}\n{}",
        item.episode.ordinal,
        item.start,
        item.end.saturating_sub(1),
        parsed.title,
        parsed.episode
    )
}

struct Turn {
    first: usize,
    end: usize,
}

fn turns(messages: &[Message]) -> Vec<Turn> {
    let mut starts = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if is_verbatim_user(message) && (starts.is_empty() || after_answer(&messages[..index])) {
            starts.push(if starts.is_empty() { 0 } else { index });
        }
    }
    if starts.is_empty() && !messages.is_empty() {
        starts.push(0);
    }
    starts
        .iter()
        .enumerate()
        .map(|(position, &first)| Turn {
            first,
            end: starts.get(position + 1).copied().unwrap_or(messages.len()),
        })
        .collect()
}

pub(crate) fn running_span(metadata: &[Message], cut: usize) -> bool {
    turns(metadata)
        .iter()
        .any(|turn| turn.first < cut && cut < turn.end)
}

/// Whether the latest turn is still open: the assistant or a tool has acted in
/// it and it does not end with an answer.
pub(crate) fn has_open_work(metadata: &[Message]) -> bool {
    turns(metadata).last().is_some_and(|turn| {
        metadata[turn.first..turn.end]
            .iter()
            .rev()
            .find(|message| matches!(message.role, Role::Assistant | Role::Tool))
            .is_some_and(|message| message.role == Role::Tool || !message.tool_calls.is_empty())
    })
}

fn after_answer(earlier: &[Message]) -> bool {
    earlier
        .iter()
        .rev()
        .find(|message| {
            matches!(message.role, Role::Assistant | Role::Tool) || is_verbatim_user(message)
        })
        .is_some_and(|message| message.role == Role::Assistant)
}

/// Render the archive, the visible episodes, the standing list and the running request.
pub fn render_memory(
    metadata: &[Message],
    episodes: &[MemoryEpisode<'_>],
    load: &mut dyn FnMut(usize) -> Result<Message>,
    sizes: &MemorySizes,
    user_budget: usize,
    has_history_tools: bool,
) -> Result<(String, Vec<usize>)> {
    let archive =
        lcm_archive::current_archive(episodes).filter(|(_, text)| !text.trim().is_empty());
    let list = lcm_archive::current_list(episodes);
    let covered = episodes.last().map_or(0, |item| item.end);
    let running = running_request(metadata, covered, load, user_budget)?;
    let visible = episodes
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            archive
                .as_ref()
                .is_none_or(|(through, _)| item.episode.ordinal > *through)
        })
        .collect::<Vec<_>>();
    let rendered = visible
        .iter()
        .map(|(index, item)| (*index, render_episode(item)))
        .collect::<Vec<_>>();
    let tokens = rendered
        .iter()
        .map(|(_, text)| text_tokens(text))
        .collect::<Vec<_>>();
    let total: usize = tokens.iter().sum();
    let mut first_shown = 0;
    let mut hidden = None;
    if total > sizes.recent.saturating_add(sizes.episode) && rendered.len() > 1 {
        first_shown = rendered.len() - 1;
        let mut used = tokens[first_shown];
        while first_shown > 0 {
            let next = tokens[first_shown - 1];
            if used.saturating_add(next) > sizes.recent {
                break;
            }
            used += next;
            first_shown -= 1;
        }
        if first_shown > 0 {
            let first = visible[0].1.episode.ordinal;
            let last = visible[first_shown - 1].1.episode.ordinal;
            hidden = Some(if first == last {
                format!("Episode {first} is not shown here; history_read opens it.")
            } else {
                format!("Episodes {first}-{last} are not shown here; history_read opens them.")
            });
        }
    }
    let mut out = String::from(OPENING);
    let mut ends = vec![0; episodes.len()];
    if let Some((through, text)) = &archive {
        push_block(&mut out, &format!("{ARCHIVE_HEADING}\n{}", text.trim()));
        let archive_end = out.len();
        for (index, item) in episodes.iter().enumerate() {
            if item.episode.ordinal <= *through {
                ends[index] = archive_end;
            }
        }
    }
    if let Some(line) = &hidden {
        push_block(&mut out, line);
        let hidden_end = out.len();
        for (index, _) in &visible[..first_shown] {
            ends[*index] = hidden_end;
        }
    }
    for (position, (index, text)) in rendered.iter().enumerate() {
        if position < first_shown {
            continue;
        }
        push_block(&mut out, text);
        ends[*index] = out.len();
    }
    if !list.trim().is_empty() {
        push_block(&mut out, &format!("{LIST_HEADING}\n{}", list.trim()));
    }
    if let Some(running) = running.as_deref() {
        push_block(&mut out, running);
    }
    if has_history_tools {
        push_block(&mut out, HISTORY_RETRIEVAL_INSTRUCTION);
    }
    out.push_str("\n</harness>");
    let mut reached = 0;
    for end in &mut ends {
        reached = reached.max(*end);
        *end = reached;
    }
    Ok((out, ends))
}

/// The user's messages of the turn that goes on after the summarized part.
fn running_request(
    metadata: &[Message],
    covered: usize,
    load: &mut dyn FnMut(usize) -> Result<Message>,
    budget: usize,
) -> Result<Option<String>> {
    let turns = turns(metadata);
    let Some(turn) = turns
        .iter()
        .find(|turn| turn.first < covered && covered <= turn.end)
    else {
        return Ok(None);
    };
    let answered = |last: &Message| last.role == Role::Assistant && last.tool_calls.is_empty();
    if turn.end == covered && (covered < metadata.len() || metadata.last().is_some_and(answered)) {
        return Ok(None);
    }
    let messages = (turn.first..covered)
        .filter(|index| is_verbatim_user(&metadata[*index]))
        .map(load)
        .collect::<Result<Vec<_>>>()?;
    if messages.is_empty() {
        return Ok(None);
    }
    let users = extract_verbatim_users(&messages, budget);
    let mut block = String::from("## The running request, word for word");
    for (id, text) in &users.entries {
        block.push_str(&format!("\n- [{id}] {text}"));
    }
    if users.omitted > 0 {
        block.push_str(&format!(
            "\n- [+{} more user message(s) omitted; retrieve via history_read]",
            users.omitted
        ));
    }
    Ok(Some(block))
}

fn push_block(out: &mut String, block: &str) {
    if out.len() > OPENING.len() {
        out.push_str("\n\n");
    }
    out.push_str(block);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bubblepaw_core::ToolCall;

    #[test]
    fn open_work_is_a_latest_turn_without_its_answer() {
        let message = |role, call: bool| {
            let mut message = Message::new("session", role, "text".into());
            if call {
                message.tool_calls.push(ToolCall {
                    id: "call".into(),
                    name: "read".into(),
                    arguments: serde_json::Value::Null,
                });
            }
            message
        };
        let ask = || message(Role::User, false);
        let call = || message(Role::Assistant, true);
        let result = || message(Role::Tool, false);
        let answer = || message(Role::Assistant, false);
        for (history, open) in [
            (vec![ask(), call(), result()], true),
            (vec![ask(), answer(), ask(), call(), result()], true),
            (vec![ask(), call(), result(), answer(), ask()], false),
            (vec![ask(), call(), result(), answer()], false),
        ] {
            assert_eq!(has_open_work(&history), open, "{history:?}");
        }
    }
}
