//! Query words and excerpts for `history_search`.
use anyhow::{Result, ensure};

const WINDOW: usize = 300;
const CONTEXT: usize = 100;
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

/// The 300-character excerpt centered on the rarest query word, preferring a
/// place covering more different terms and then the earliest place. Returns
/// `None` unless every term occurs in `text`.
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
    let rarest = *frequency.iter().min()?;
    let mut best: Option<(usize, usize, usize)> = None;
    for position in positions
        .iter()
        .filter(|position| frequency[position.term] == rarest)
    {
        let start = position.at.saturating_sub(CONTEXT);
        let end = start + WINDOW;
        let mut counts = vec![0usize; terms.len()];
        let mut distinct = 0usize;
        let mut rarity = 0usize;
        for other in positions
            .iter()
            .filter(|other| other.at >= start && other.at < end)
        {
            if counts[other.term] == 0 {
                distinct += 1;
                rarity += frequency[other.term];
            }
            counts[other.term] += 1;
        }
        let better = match best {
            None => true,
            Some((_, most, least)) => distinct > most || (distinct == most && rarity < least),
        };
        if better {
            best = Some((start, distinct, rarity));
        }
    }
    let start = best?.0;
    Some(text.chars().skip(start).take(WINDOW).collect())
}
