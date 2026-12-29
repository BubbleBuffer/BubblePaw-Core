//! The `<harness kind="lcm_memory">` message: stored summaries, the older the shorter.
use crate::lcm::{HISTORY_RETRIEVAL_INSTRUCTION, extract_verbatim_users, is_verbatim_user};
use crate::lcm_tokens::{text_tokens, token_excerpt};
use crate::lcm_turns::{Turn, covered_turns, parse_summary, standing_rules, turns};
use anyhow::Result;
use bubblepaw_ai::{Message, Role};
use bubblepaw_core::ContextEpisode;

/// Stands in for a result the model did not write.
const EXCERPT_TOKENS: usize = 200;
const OPENING: &str = "<harness kind=\"lcm_memory\">\n";

/// A stored summary and the messages `start..end` it covers.
pub struct MemoryEpisode<'a> {
    pub episode: &'a ContextEpisode,
    pub start: usize,
    pub end: usize,
}

/// How much of a section is shown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Notes,
    Result,
    Dropped,
}

struct Section {
    episode: usize,
    /// `Turn 7`, or `Turns 3-7` for an old summary that covers several.
    name: String,
    title: String,
    result: String,
    notes: String,
    range: (usize, usize),
    turn_range: (usize, usize),
    level: Level,
}

impl Section {
    fn render(&self) -> String {
        let heading = format!(
            "{} (messages {}-{}): {}",
            self.name,
            self.range.0,
            self.range.1 - 1,
            self.title
        );
        match self.level {
            Level::Dropped => String::new(),
            Level::Result if self.result.is_empty() => {
                format!(
                    "## {heading}\n{}",
                    token_excerpt(&self.notes, EXCERPT_TOKENS)
                )
            }
            Level::Result => format!("## {heading}\n{}", self.result),
            Level::Notes if self.result.is_empty() => format!("## {heading}\n{}", self.notes),
            Level::Notes => format!("## {heading}\n{}\n\n{}", self.result, self.notes),
        }
    }
}

/// Render the stored summaries into the text of the memory message, with the
/// exclusive byte end of each episode's part. Turn sections fade from newest to
/// oldest: the newest always shows its notes; following sections show notes
/// while the rendered notes fit `notes_budget`, then title and result while the
/// rendered results fit `turn_list_budget`, then are dropped. The rules, the
/// newest section and the running request always stay.
pub fn render_memory(
    metadata: &[Message],
    episodes: &[MemoryEpisode<'_>],
    load: &mut dyn FnMut(usize) -> Result<Message>,
    user_budget: usize,
    notes_budget: usize,
    turn_list_budget: usize,
    has_history_tools: bool,
) -> Result<(String, Vec<usize>)> {
    let turns = turns(metadata);
    let rules = standing_rules(episodes.iter().map(|item| item.episode.summary.as_str()));
    let covered = episodes.last().map_or(0, |item| item.end);
    let running = running_request(metadata, &turns, covered, load, user_budget)?;
    let mut sections = sections(&turns, episodes);
    fade(&mut sections, notes_budget, turn_list_budget);
    Ok(render(
        &sections,
        &rules,
        running.as_deref(),
        episodes.len(),
        has_history_tools,
    ))
}

fn sections(turns: &[Turn], episodes: &[MemoryEpisode<'_>]) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for (episode, item) in episodes.iter().enumerate() {
        let covered = covered_turns(turns, item.start, item.end);
        let mut summary = parse_summary(&item.episode.summary, &item.episode.title);
        summary.place(&covered);
        for section in summary.sections {
            let turn = &turns[section.turn - 1];
            let mut range = (turn.first.max(item.start), turn.end.min(item.end));
            let mut name = format!("Turn {}", section.turn);
            let mut turn_range = (section.turn, section.turn);
            if summary.old_format {
                range = (item.start, item.end);
                turn_range = (*covered.start(), *covered.end());
                if covered.start() < covered.end() {
                    name = format!("Turns {}-{}", covered.start(), covered.end());
                }
            }
            sections.push(Section {
                episode,
                name,
                title: section.title,
                result: section.result,
                notes: section.notes,
                range,
                turn_range,
                level: Level::Notes,
            });
        }
    }
    sections
}

/// Set each section's level from newest to oldest: notes while they fit
/// `notes_budget`, then results while they fit `list_budget`, then dropped.
fn fade(sections: &mut [Section], notes_budget: usize, list_budget: usize) {
    let mut notes_used = 0usize;
    let mut results_used = 0usize;
    let mut results = false;
    let mut dropping = false;
    for (newest, section) in sections.iter_mut().rev().enumerate() {
        if dropping {
            section.level = Level::Dropped;
            continue;
        }
        if !results {
            section.level = Level::Notes;
            let tokens = text_tokens(&section.render());
            if newest == 0 || notes_used.saturating_add(tokens) <= notes_budget {
                notes_used = notes_used.saturating_add(tokens);
                continue;
            }
            results = true;
        }
        section.level = Level::Result;
        let tokens = text_tokens(&section.render());
        if results_used.saturating_add(tokens) <= list_budget {
            results_used += tokens;
        } else {
            section.level = Level::Dropped;
            dropping = true;
        }
    }
}

/// The first and last turn with no visible section at all.
fn dropped_turn_span(sections: &[Section]) -> Option<(usize, usize)> {
    let mut span: Option<(usize, usize)> = None;
    for section in sections
        .iter()
        .filter(|section| section.level == Level::Dropped)
    {
        for turn in section.turn_range.0..=section.turn_range.1 {
            let visible = sections.iter().any(|other| {
                other.level != Level::Dropped
                    && other.turn_range.0 <= turn
                    && turn <= other.turn_range.1
            });
            if !visible {
                span = Some(match span {
                    Some((first, last)) => (first.min(turn), last.max(turn)),
                    None => (turn, turn),
                });
            }
        }
    }
    span
}

/// The user's messages of the turn that goes on after the summarized part.
fn running_request(
    metadata: &[Message],
    turns: &[Turn],
    covered: usize,
    load: &mut dyn FnMut(usize) -> Result<Message>,
    budget: usize,
) -> Result<Option<String>> {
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

fn render(
    sections: &[Section],
    rules: &str,
    running: Option<&str>,
    episodes: usize,
    has_history_tools: bool,
) -> (String, Vec<usize>) {
    let mut out = String::from(OPENING);
    let mut ends = vec![0; episodes];
    if !rules.is_empty() {
        push_block(
            &mut out,
            &format!("## What the user said that still applies\n{rules}"),
        );
    }
    if let Some((first, last)) = dropped_turn_span(sections) {
        let mut block = String::from("## Earlier turns\n");
        if first == last {
            block.push_str(&format!("Turn {first} is not shown here."));
            if has_history_tools {
                block.push_str(" history_search finds its summary and messages.");
            }
        } else {
            block.push_str(&format!("Turns {first}-{last} are not shown here."));
            if has_history_tools {
                block.push_str(" history_search finds their summaries and messages.");
            }
        }
        push_block(&mut out, &block);
    }
    for section in sections
        .iter()
        .filter(|section| matches!(section.level, Level::Result | Level::Notes))
    {
        push_block(&mut out, &section.render());
        ends[section.episode] = out.len();
    }
    if let Some(running) = running {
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
    (out, ends)
}

fn push_block(out: &mut String, block: &str) {
    if out.len() > OPENING.len() {
        out.push_str("\n\n");
    }
    out.push_str(block);
}
