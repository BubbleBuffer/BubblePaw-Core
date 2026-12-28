//! Query words and excerpts for `history_search`.
use anyhow::{Result, ensure};

const WINDOW: usize = 300;
const CONTEXT: usize = 100;
/// What stays visible from the first match on, after the context before it.
const VISIBLE: usize = WINDOW - CONTEXT;
const QUOTES: [char; 3] = ['"', '\'', '`'];

struct Position {
    at: usize,
    term: usize,
}

/// Case-folded query words after dropping surrounding quotation marks and
/// punctuation-only words that are not the only words left.
pub(super) fn query_terms(query: &str) -> Result<Vec<String>> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.trim_matches(QUOTES).to_lowercase())
        .filter(|word| !word.is_empty())
        .collect();
    let has_word = words
        .iter()
        .any(|word| word.chars().any(char::is_alphanumeric));
    let mut terms: Vec<String> = Vec::new();
    for word in words {
        if (!has_word || word.chars().any(char::is_alphanumeric)) && !terms.contains(&word) {
            terms.push(word);
        }
    }
    ensure!(
        !terms.is_empty(),
        "query must contain at least one non-whitespace term"
    );
    Ok(terms)
}

/// The 300-character excerpt around the place with the most different query
/// words, preferring rarer words and then the earliest place. Returns `None`
/// unless every term occurs in `text`.
pub(super) fn excerpt(text: &str, terms: &[String]) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let folded = text.to_lowercase();
    let mut offsets = Vec::with_capacity(text.chars().count() + 1);
    let mut folded_bytes = 0;
    offsets.push(folded_bytes);
    for character in text.chars() {
        folded_bytes += character.to_lowercase().map(char::len_utf8).sum::<usize>();
        offsets.push(folded_bytes);
    }
    let mut positions = Vec::new();
    let mut frequency = vec![0usize; terms.len()];
    for (term, word) in terms.iter().enumerate() {
        for (byte, _) in folded.match_indices(word) {
            let at = offsets.partition_point(|&offset| offset <= byte) - 1;
            positions.push(Position { at, term });
            frequency[term] += 1;
        }
        if frequency[term] == 0 {
            return None;
        }
    }
    positions.sort_unstable_by_key(|position| (position.at, position.term));
    let mut counts = vec![0usize; terms.len()];
    let mut distinct = 0usize;
    let mut rarity = 0usize;
    let mut best: Option<(usize, usize, usize)> = None;
    let mut left = 0;
    let mut right = 0;
    while left < positions.len() {
        let start = positions[left].at;
        while right < positions.len() && positions[right].at < start + VISIBLE {
            let term = positions[right].term;
            if counts[term] == 0 {
                distinct += 1;
                rarity += frequency[term];
            }
            counts[term] += 1;
            right += 1;
        }
        if best.is_none_or(|(_, most, rarest)| {
            distinct > most || (distinct == most && rarity < rarest)
        }) {
            best = Some((start, distinct, rarity));
        }
        while left < positions.len() && positions[left].at == start {
            let term = positions[left].term;
            counts[term] -= 1;
            if counts[term] == 0 {
                distinct -= 1;
                rarity -= frequency[term];
            }
            left += 1;
        }
    }
    let start = best?.0.saturating_sub(CONTEXT);
    Some(text.chars().skip(start).take(WINDOW).collect())
}
