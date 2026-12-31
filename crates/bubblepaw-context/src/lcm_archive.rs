//! Stored episode summaries, their archive and standing list, and episode memory sizes.
use crate::lcm_tokens::text_tokens;
use bubblepaw_core::ContextEpisode;
use std::ops::RangeInclusive;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub title: String,
    pub episode: String,
    pub archive: Option<(usize, String)>,
    pub list: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySizes {
    pub total: usize,
    pub recent: usize,
    pub keep: usize,
    pub episode: usize,
    pub archive: usize,
    pub list: usize,
}
impl MemorySizes {
    pub fn for_window(usable_window: usize) -> Self {
        let total = (usable_window / 16).clamp(4_000, 24_000);
        Self {
            total,
            recent: total / 2,
            keep: total * 24 / 100,
            episode: total / 10,
            archive: total * 35 / 100,
            list: total * 15 / 100,
        }
    }
}
pub trait EpisodeSummary {
    fn summary(&self) -> &str;
    fn title(&self) -> &str;
    fn ordinal(&self) -> usize;
    fn rendered(&self) -> String {
        let parsed = parse(self.summary(), self.title());
        format!(
            "## Episode {}: {}\n{}",
            self.ordinal(),
            parsed.title,
            parsed.episode
        )
    }
}
impl EpisodeSummary for ContextEpisode {
    fn summary(&self) -> &str {
        &self.summary
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn ordinal(&self) -> usize {
        self.ordinal
    }
}

fn is_unchanged(text: &str) -> bool {
    let text = text.trim();
    text.eq_ignore_ascii_case("unchanged") || text.eq_ignore_ascii_case("(unchanged)")
}

enum Marker {
    Archive(usize),
    List,
}

fn marker(line: &str) -> Option<Marker> {
    let cleaned = line
        .trim()
        .trim_matches(|c: char| matches!(c, '*' | '#' | '=' | ':' | ' ' | '\t'));
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower == "still applies" {
        return Some(Marker::List);
    }
    if lower == "archive" {
        return Some(Marker::Archive(0));
    }
    let rest = lower.strip_prefix("archive")?;
    let rest = rest.trim_start_matches([' ', ':']);
    if rest.is_empty() {
        return Some(Marker::Archive(0));
    }
    if !rest.starts_with("of episode") && !rest.starts_with("episode") {
        return None;
    }
    let digits = cleaned
        .chars()
        .rev()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    Some(Marker::Archive(digits.parse().unwrap_or(0)))
}

/// `text` with every line quoted that would read as the start of a stored section.
pub fn quote_markers(text: &str) -> String {
    let lines: Vec<_> = text
        .lines()
        .map(|line| match marker(line) {
            Some(_) => format!("> {line}"),
            None => line.to_owned(),
        })
        .collect();
    lines.join("\n")
}

/// The text without a code fence around all of it.
pub fn strip_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(first_end) = trimmed.find('\n') else {
        return trimmed;
    };
    let first = trimmed[..first_end].trim();
    let fence = if first.starts_with("```") {
        "```"
    } else if first.starts_with("~~~") {
        "~~~"
    } else {
        return trimmed;
    };
    let rest = trimmed[first_end + 1..].trim_end();
    match rest.strip_suffix(fence) {
        Some(inner) => inner.trim(),
        None => trimmed,
    }
}

/// What the summary keeps up to date beside the episodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    /// The index of the episodes that left the context.
    Index,
    /// What the user said that still applies.
    List,
}

/// The block of a reply to the request for `record`, without a preface or another
/// part. `None` when the part is missing or empty, so that it never replaces what
/// is stored with nothing.
pub fn record_reply(text: &str, record: Record) -> Option<String> {
    let (mut lines, mut part) = (Vec::new(), None);
    for line in strip_fence(text).lines() {
        match marker(line) {
            Some(found) => part = Some(found),
            None => {
                let wanted = match record {
                    Record::Index => matches!(part, Some(Marker::Archive(_))),
                    Record::List => matches!(part, Some(Marker::List)),
                };
                if wanted {
                    lines.push(line);
                }
            }
        }
    }
    let body = lines.join("\n").trim().to_owned();
    // Unlike the list, the index has no `unchanged`: episodes were leaving.
    if body.is_empty() || record == Record::Index && is_unchanged(&body) {
        return None;
    }
    Some(match record {
        Record::Index => format!("=== ARCHIVE ===\n{body}"),
        Record::List => format!("=== STILL APPLIES ===\n{body}"),
    })
}

fn split_title(body: &str, stored_title: &str) -> (String, String) {
    let Some((first, rest)) = body.split_once('\n') else {
        let first = body.trim();
        if let Some(title) = first.strip_prefix('#') {
            let title = title.trim_start_matches('#').trim();
            return (
                if title.is_empty() {
                    stored_title.to_owned()
                } else {
                    title.to_owned()
                },
                String::new(),
            );
        }
        return (stored_title.to_owned(), first.to_owned());
    };
    let first = first.trim();
    if let Some(title) = first.strip_prefix('#') {
        let title = title.trim_start_matches('#').trim();
        (
            if title.is_empty() {
                stored_title.to_owned()
            } else {
                title.to_owned()
            },
            rest.trim().to_owned(),
        )
    } else {
        (stored_title.to_owned(), body.trim().to_owned())
    }
}

fn is_turn_heading(line: &str) -> bool {
    let decoration = |c: char| c == '*' || c == ' ';
    let Some(rest) = line.trim().strip_prefix("##") else {
        return false;
    };
    if rest.starts_with('#') {
        return false;
    }
    let rest = rest.trim_matches(decoration);
    if !rest
        .get(..4)
        .is_some_and(|word| word.eq_ignore_ascii_case("turn"))
    {
        return false;
    }
    rest[4..]
        .trim_start_matches(decoration)
        .starts_with(|c: char| c.is_ascii_digit())
}

fn rules_label(line: &str) -> Option<&str> {
    let (head, rest) = line.split_once(':').unwrap_or((line, ""));
    let head = head.trim_matches(['#', '*', ' ']);
    if !head.eq_ignore_ascii_case("rules") {
        return None;
    }
    Some(rest.trim_start_matches(['*', ' ']))
}

fn rules_part(text: &str) -> Option<String> {
    let mut rules: Option<Vec<&str>> = None;
    for line in text.lines() {
        if is_turn_heading(line) {
            break;
        }
        if let Some(lines) = rules.as_mut() {
            lines.push(line);
        } else if let Some(rest) = rules_label(line) {
            rules = Some(vec![rest]);
        }
    }
    let rules = rules?.join("\n").trim().to_owned();
    if rules.is_empty() {
        return None;
    }
    let bare = rules.trim_matches(|c: char| !c.is_alphanumeric());
    if bare.eq_ignore_ascii_case("none") {
        Some(String::new())
    } else {
        Some(rules)
    }
}

pub fn parse(text: &str, stored_title: &str) -> Parsed {
    let text = strip_fence(text);
    let mut body_lines = Vec::new();
    let mut archive: Option<(usize, Vec<&str>)> = None;
    let mut list_lines = Vec::new();
    let mut list_seen = false;
    let mut marked = false;
    enum Part {
        Body,
        Archive,
        List,
    }
    let mut part = Part::Body;
    for line in text.lines() {
        if let Some(found) = marker(line) {
            marked = true;
            match found {
                Marker::Archive(through) => {
                    if archive.is_none() {
                        archive = Some((through, Vec::new()));
                    }
                    part = Part::Archive;
                }
                Marker::List => {
                    list_seen = true;
                    part = Part::List;
                }
            }
            continue;
        }
        match part {
            Part::Body => body_lines.push(line),
            Part::Archive => {
                if let Some((_, lines)) = archive.as_mut() {
                    lines.push(line);
                }
            }
            Part::List => list_lines.push(line),
        }
    }
    if !marked {
        return Parsed {
            title: stored_title.to_owned(),
            episode: text.trim().to_owned(),
            archive: None,
            list: rules_part(text),
        };
    }
    let (title, episode) = split_title(body_lines.join("\n").trim(), stored_title);
    let archive = archive.and_then(|(through, lines)| {
        let content = lines.join("\n").trim().to_owned();
        (!content.is_empty()).then_some((through, content))
    });
    let list = if list_seen {
        let content = list_lines.join("\n").trim().to_owned();
        (!content.is_empty() && !is_unchanged(&content)).then_some(content)
    } else {
        None
    };
    Parsed {
        title,
        episode,
        archive,
        list,
    }
}
pub fn stored_summary(parsed: &Parsed, archive_through: Option<usize>) -> String {
    let list = parsed
        .list
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty() && !is_unchanged(text))
        .unwrap_or("unchanged");
    let title = format!("# {}", parsed.title.trim());
    let first = parsed.episode.trim().lines().next().map(str::trim);
    let mut text = if first == Some(title.as_str()) {
        parsed.episode.trim().to_owned()
    } else {
        format!("{title}\n{}", parsed.episode.trim())
    };
    if let Some(through) = archive_through
        && let Some((_, archive)) = &parsed.archive
    {
        let archive = archive.trim();
        if !archive.is_empty() {
            text.push_str(&format!(
                "\n\n=== ARCHIVE of episodes 1-{through} ===\n{archive}"
            ));
        }
    }
    text.push_str(&format!("\n\n=== STILL APPLIES ===\n{list}"));
    text
}
pub fn current_archive<E: EpisodeSummary>(episodes: &[E]) -> Option<(usize, String)> {
    episodes
        .iter()
        .rev()
        .find_map(|episode| parse(episode.summary(), episode.title()).archive)
}

pub fn current_list<E: EpisodeSummary>(episodes: &[E]) -> String {
    for episode in episodes.iter().rev() {
        if let Some(list) = parse(episode.summary(), episode.title()).list {
            let text = list.trim();
            if text.is_empty()
                || text.eq_ignore_ascii_case("none")
                || text.eq_ignore_ascii_case("(empty)")
            {
                return String::new();
            }
            return text.to_owned();
        }
    }
    String::new()
}
pub fn leaving<E: EpisodeSummary>(episodes: &[E], sizes: &MemorySizes) -> RangeInclusive<usize> {
    let through = current_archive(episodes).map_or(0, |(through, _)| through);
    let visible = episodes
        .iter()
        .filter(|episode| episode.ordinal() > through)
        .collect::<Vec<_>>();
    if visible.is_empty() {
        return RangeInclusive::new(1, 0);
    }
    let tokens = visible
        .iter()
        .map(|episode| text_tokens(&episode.rendered()))
        .collect::<Vec<_>>();
    let mut remaining: usize = tokens.iter().sum();
    if sizes.episode.saturating_add(remaining) <= sizes.recent {
        return RangeInclusive::new(1, 0);
    }
    // An old chat can hold far more than one request can fold in; the rest follows next time.
    let most = sizes.total.saturating_mul(2);
    let mut folded = 0_usize;
    let mut first_kept = 0;
    while first_kept + 1 < visible.len()
        && sizes.episode.saturating_add(remaining) > sizes.keep
        && (first_kept == 0 || folded.saturating_add(tokens[first_kept]) <= most)
    {
        folded = folded.saturating_add(tokens[first_kept]);
        remaining = remaining.saturating_sub(tokens[first_kept]);
        first_kept += 1;
    }
    if first_kept == 0 {
        return RangeInclusive::new(1, 0);
    }
    visible[0].ordinal()..=visible[first_kept - 1].ordinal()
}
