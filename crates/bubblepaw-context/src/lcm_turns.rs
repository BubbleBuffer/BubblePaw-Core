//! Turns of a chat and the summary text the model writes about them.
use crate::lcm::is_verbatim_user;
use anyhow::Result;
use bubblepaw_ai::{Message, Role};
use std::ops::RangeInclusive;

/// A user request with everything done for it: messages `first..end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Counted from 1 across the whole session.
    pub number: usize,
    pub first: usize,
    pub end: usize,
}

/// Split a history into turns. A user message starts one, unless the model was
/// still working (a steer) or another user message came directly before it.
/// Messages before the first turn belong to it.
pub fn turns(messages: &[Message]) -> Vec<Turn> {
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
            number: position + 1,
            first,
            end: starts.get(position + 1).copied().unwrap_or(messages.len()),
        })
        .collect()
}

/// Whether the model had answered last. Messages the harness added in the
/// user's role don't count.
fn after_answer(earlier: &[Message]) -> bool {
    earlier
        .iter()
        .rev()
        .find(|message| {
            matches!(message.role, Role::Assistant | Role::Tool) || is_verbatim_user(message)
        })
        .is_some_and(|message| message.role == Role::Assistant)
}

/// The numbers of the turns that messages `start..end` touch.
pub(crate) fn covered_turns(turns: &[Turn], start: usize, end: usize) -> RangeInclusive<usize> {
    let first = turns.partition_point(|turn| turn.end <= start) + 1;
    let last = turns.partition_point(|turn| turn.first < end);
    first..=last.max(first)
}

/// One line per turn the span touches, for the summary prompt.
pub fn span_turns(
    metadata: &[Message],
    start: usize,
    end: usize,
    load: &mut dyn FnMut(usize) -> Result<Message>,
) -> Result<String> {
    let turns = turns(metadata);
    let mut lines = Vec::new();
    for turn in turns
        .iter()
        .filter(|turn| turn.end > start && turn.first < end)
    {
        let mut request = String::new();
        if let Some(index) = (turn.first..turn.end).find(|i| is_verbatim_user(&metadata[*i])) {
            let text = load(index)?.text().into_owned();
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            request = words.chars().take(200).collect();
        }
        let state = match (turn.first < start, turn.end > end) {
            (true, true) => " (started earlier, still running)",
            (true, false) => " (started earlier)",
            (false, true) => " (still running)",
            (false, false) => "",
        };
        lines.push(format!(
            "- Turn {}, messages {}-{}{state}: \"{request}\"",
            turn.number,
            turn.first.max(start),
            turn.end.min(end) - 1,
        ));
    }
    Ok(lines.join("\n"))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummarySection {
    pub turn: usize,
    pub title: String,
    pub result: String,
    pub notes: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSummary {
    /// `None` when the text has no list, `Some("")` for `Rules: none`.
    pub rules: Option<String>,
    pub sections: Vec<SummarySection>,
    /// Text without turns, as written before turns existed: one section whose
    /// turn number is unset and whose notes are the whole text.
    pub old_format: bool,
}

impl ParsedSummary {
    /// Correct turn numbers that lie outside the turns the summary covers.
    pub(crate) fn place(&mut self, covered: &RangeInclusive<usize>) {
        if self.old_format {
            self.sections[0].turn = *covered.end();
        }
        if self.sections.iter().all(|s| covered.contains(&s.turn)) {
            return;
        }
        let one_each = self.sections.len() == covered.end() + 1 - covered.start();
        for (offset, section) in self.sections.iter_mut().enumerate() {
            section.turn = if one_each {
                covered.start() + offset
            } else {
                section.turn.clamp(*covered.start(), *covered.end())
            };
        }
    }
}

/// `## Turn 7: Title` as its number and title.
fn turn_heading(line: &str) -> Option<(usize, String)> {
    let decoration = |c: char| c == '*' || c == ' ';
    let rest = line.trim().strip_prefix("##")?;
    if rest.starts_with('#') {
        return None;
    }
    let rest = rest.trim_matches(decoration);
    if !rest.get(..4)?.eq_ignore_ascii_case("turn") {
        return None;
    }
    let rest = rest[4..].trim_start_matches(decoration);
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let title = rest[digits..].trim_start_matches([':', '*', ' ', '-', '–', '—']);
    Some((rest[..digits].parse().ok()?, title.to_owned()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Rules,
    Result,
    Notes,
}

/// `Rules:`, `Result:` or `Notes:` at the start of a line, with what follows it.
fn label(line: &str) -> Option<(Part, &str)> {
    let (head, rest) = line.split_once(':').unwrap_or((line, ""));
    let head = head.trim_matches(['#', '*', ' ']);
    let part = [
        ("rules", Part::Rules),
        ("result", Part::Result),
        ("notes", Part::Notes),
    ]
    .into_iter()
    .find(|(name, _)| head.eq_ignore_ascii_case(name))?
    .1;
    Some((part, rest.trim_start_matches(['*', ' '])))
}

/// Read a stored summary. Whatever the model left out or misplaced ends up in
/// the notes, never lost.
pub fn parse_summary(text: &str, stored_title: &str) -> ParsedSummary {
    let mut rules: Option<Vec<&str>> = None;
    let mut preamble = Vec::new();
    let mut sections: Vec<SummarySection> = Vec::new();
    let mut part = None;
    for line in text.lines() {
        if let Some((turn, title)) = turn_heading(line) {
            sections.push(SummarySection {
                turn,
                title: if title.is_empty() {
                    stored_title.to_owned()
                } else {
                    title
                },
                ..Default::default()
            });
            part = None;
            continue;
        }
        let labelled = label(line);
        let Some(section) = sections.last_mut() else {
            if let Some(rules) = &mut rules {
                rules.push(line);
            } else if let Some((Part::Rules, rest)) = labelled {
                rules = Some(vec![rest]);
            } else if !line.starts_with("# ") {
                preamble.push(line);
            }
            continue;
        };
        // Only the first label of each kind counts: the notes may well contain
        // a line such as "Result: 14 of 18 passed".
        let content = match labelled {
            Some((Part::Result, rest)) if part.is_none() => {
                part = Some(Part::Result);
                rest
            }
            Some((Part::Notes, rest)) if part != Some(Part::Notes) => {
                part = Some(Part::Notes);
                rest
            }
            _ => line,
        };
        let target = if part == Some(Part::Result) {
            &mut section.result
        } else {
            &mut section.notes
        };
        target.push_str(content);
        target.push('\n');
    }
    let old_format = sections.is_empty();
    if old_format {
        let body = match text.trim().split_once('\n') {
            Some((first, body)) if first.starts_with("# ") => body,
            _ => text,
        };
        return ParsedSummary {
            rules: None,
            sections: vec![SummarySection {
                title: stored_title.to_owned(),
                notes: body.trim().to_owned(),
                ..Default::default()
            }],
            old_format,
        };
    }
    let first = &mut sections[0];
    first.notes = format!("{}\n\n{}", preamble.join("\n"), first.notes);
    for section in &mut sections {
        section.result = section.result.trim().to_owned();
        section.notes = section.notes.trim().to_owned();
    }
    let rules = rules
        .map(|lines| lines.join("\n").trim().to_owned())
        .filter(|rules| !rules.is_empty())
        .map(|rules| {
            let bare = rules.trim_matches(|c: char| !c.is_alphanumeric());
            if bare.eq_ignore_ascii_case("none") {
                String::new()
            } else {
                rules
            }
        });
    ParsedSummary {
        rules,
        sections,
        old_format,
    }
}

/// The user's rules as the newest summary with a list has them, or empty.
pub fn standing_rules<'a>(summaries: impl DoubleEndedIterator<Item = &'a str>) -> String {
    summaries
        .rev()
        .find_map(|summary| parse_summary(summary, "").rules)
        .unwrap_or_default()
}
