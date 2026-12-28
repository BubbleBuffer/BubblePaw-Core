//! The `<harness kind="lcm_memory">` message: stored summaries, the older the shorter.
use crate::lcm::{HISTORY_RETRIEVAL_INSTRUCTION, extract_verbatim_users, is_verbatim_user};
use crate::lcm_tokens::{text_tokens, token_excerpt};
use crate::lcm_turns::{Turn, covered_turns, parse_summary, standing_rules, turns};
use anyhow::Result;
use bubblepaw_ai::{Message, Role};
use bubblepaw_core::ContextEpisode;

/// Turns before the latest summarized one that still show their result.
const RECENT_TURNS: usize = 5;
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
    Line,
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
            Level::Line => format!("- {heading}"),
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
/// exclusive byte end of each episode's part. Past `budget` tokens the oldest
/// parts shrink first; the rules, the newest section and the running request
/// always stay.
pub fn render_memory(
    metadata: &[Message],
    episodes: &[MemoryEpisode<'_>],
    load: &mut dyn FnMut(usize) -> Result<Message>,
    user_budget: usize,
    budget: usize,
    has_history_tools: bool,
) -> Result<(String, Vec<usize>)> {
    let turns = turns(metadata);
    let rules = standing_rules(episodes.iter().map(|item| item.episode.summary.as_str()));
    let covered = episodes.last().map_or(0, |item| item.end);
    let running = running_request(metadata, &turns, covered, load, user_budget)?;
    let mut sections = sections(&turns, episodes);
    loop {
        let rendered = render(
            &sections,
            &rules,
            running.as_deref(),
            episodes.len(),
            has_history_tools,
        );
        let size = text_tokens(&rendered.0);
        if size <= budget || !shrink(&mut sections, size - budget) {
            return Ok(rendered);
        }
    }
}

fn sections(turns: &[Turn], episodes: &[MemoryEpisode<'_>]) -> Vec<Section> {
    let latest = episodes
        .last()
        .map_or(0, |item| *covered_turns(turns, item.start, item.end).end());
    let mut sections: Vec<Section> = Vec::new();
    for (episode, item) in episodes.iter().enumerate() {
        let covered = covered_turns(turns, item.start, item.end);
        let mut summary = parse_summary(&item.episode.summary, &item.episode.title);
        summary.place(&covered);
        for section in summary.sections {
            let turn = &turns[section.turn - 1];
            let mut range = (turn.first.max(item.start), turn.end.min(item.end));
            let mut name = format!("Turn {}", section.turn);
            let mut level = Level::Notes;
            if summary.old_format {
                range = (item.start, item.end);
                if covered.start() < covered.end() {
                    name = format!("Turns {}-{}", covered.start(), covered.end());
                }
            }
            if section.turn + RECENT_TURNS < latest || (summary.old_format && section.turn < latest)
            {
                level = Level::Line;
            } else if section.turn < latest {
                level = Level::Result;
            }
            if level == Level::Line && !summary.old_format {
                // An older turn takes one line, however often it was summarized.
                range = (turn.first, turn.end);
                if sections
                    .last()
                    .is_some_and(|previous| previous.name == name)
                {
                    sections.pop();
                }
            }
            sections.push(Section {
                episode,
                name,
                title: section.title,
                result: section.result,
                notes: section.notes,
                range,
                level,
            });
        }
    }
    sections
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
        push_block(&mut out, &format!("## The user's standing rules\n{rules}"));
    }
    let mut lines = sections
        .iter()
        .filter(|section| section.level == Level::Line)
        .peekable();
    if lines.peek().is_some() {
        push_block(&mut out, "## Earlier turns");
    }
    for section in lines {
        out.push('\n');
        out.push_str(&section.render());
        ends[section.episode] = out.len();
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

/// Shorten the oldest parts by about `excess` tokens: first notes to results,
/// then results to lines, then lines go. Returns whether anything changed.
fn shrink(sections: &mut [Section], excess: usize) -> bool {
    let Some((_, older)) = sections.split_last_mut() else {
        return false;
    };
    let mut saved = 0;
    let mut changed = false;
    for (from, to) in [
        (Level::Notes, Level::Result),
        (Level::Result, Level::Line),
        (Level::Line, Level::Dropped),
    ] {
        for section in older.iter_mut().filter(|section| section.level == from) {
            if saved >= excess {
                return changed;
            }
            let before = text_tokens(&section.render());
            section.level = to;
            saved += before.saturating_sub(text_tokens(&section.render()));
            changed = true;
        }
    }
    changed
}
