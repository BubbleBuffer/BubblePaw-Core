use super::{integer, optional_id};
use anyhow::{Context, Result, bail, ensure};
use bubblepaw_core::{ContextChapter, ContextEpisode, ContextSubjectChapter};
use serde_json::Value;

pub(super) struct ChapterRange {
    pub(super) chapter: ContextChapter,
    pub(super) from: usize,
    pub(super) to: usize,
}

pub(super) struct EpisodeRange {
    pub(super) episode: ContextEpisode,
    pub(super) from: usize,
    pub(super) to: usize,
}

pub(super) struct Selection {
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) episode: Option<ContextEpisode>,
}

enum EpisodeChoice {
    Ordinal(usize),
    Id(String),
}

fn parsed_ordinal(text: &str) -> Result<Option<usize>> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(None);
    }
    text.parse::<usize>()
        .map(Some)
        .context("episode number is too large")
}

fn episode_choice(input: &Value) -> Result<Option<EpisodeChoice>> {
    let Some(value) = input.get("episode") else {
        return Ok(None);
    };
    match value {
        Value::Number(number) => {
            let ordinal = number
                .as_u64()
                .context("episode must be an episode number (3, \"3\", \"E3\") or an episode ID")?;
            let ordinal = usize::try_from(ordinal).context("episode number is too large")?;
            Ok(Some(EpisodeChoice::Ordinal(ordinal)))
        }
        Value::String(text) => {
            ensure!(
                !text.is_empty(),
                "episode must be a nonempty episode number or ID"
            );
            if let Some(rest) = text.strip_prefix('E').or_else(|| text.strip_prefix('e'))
                && let Some(ordinal) = parsed_ordinal(rest)?
            {
                return Ok(Some(EpisodeChoice::Ordinal(ordinal)));
            }
            if let Some(ordinal) = parsed_ordinal(text)? {
                return Ok(Some(EpisodeChoice::Ordinal(ordinal)));
            }
            Ok(Some(EpisodeChoice::Id(text.clone())))
        }
        _ => bail!("episode must be an episode number (3, \"3\", \"E3\") or an episode ID"),
    }
}

fn existing_numbers(episodes: &[EpisodeRange]) -> String {
    if episodes.is_empty() {
        return "none".to_owned();
    }
    episodes
        .iter()
        .map(|range| range.episode.ordinal.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn find_episode<'a>(
    episodes: &'a [EpisodeRange],
    choice: &EpisodeChoice,
) -> Result<&'a EpisodeRange> {
    let found = match choice {
        EpisodeChoice::Ordinal(ordinal) => episodes
            .iter()
            .find(|range| range.episode.ordinal == *ordinal),
        EpisodeChoice::Id(id) => episodes
            .iter()
            .find(|range| range.episode.id.as_str() == id.as_str()),
    };
    found.with_context(|| {
        format!(
            "episode must be an existing episode number or ID in the calling session; existing episode numbers: {}",
            existing_numbers(episodes)
        )
    })
}

pub(super) fn selected_range(
    input: &Value,
    task: Option<(usize, usize)>,
    legacy: &[ChapterRange],
    chapters: &[ContextSubjectChapter],
    episodes: &[EpisodeRange],
) -> Result<Option<Selection>> {
    let ordinal = if input["chapter"].is_string() {
        None
    } else {
        integer(input, "chapter")?
    };
    let chapter_id = if input["chapter"].is_string() {
        optional_id(input, "chapter")?
    } else {
        None
    };
    let episode_choice = episode_choice(input)?;
    ensure!(
        usize::from(ordinal.is_some())
            + usize::from(chapter_id.is_some())
            + usize::from(episode_choice.is_some())
            + usize::from(task.is_some())
            <= 1,
        "chapter, episode and task are mutually exclusive"
    );
    if let Some((from, to)) = task {
        return Ok(Some(Selection {
            from,
            to,
            episode: None,
        }));
    }
    if let Some(ordinal) = ordinal {
        let range = legacy.iter().find(|range| range.chapter.ordinal == ordinal)
            .context("chapter must be an existing 1-based legacy ordinal in the calling session; use its string ID for subject chapters")?;
        return Ok(Some(Selection {
            from: range.from,
            to: range.to,
            episode: None,
        }));
    }
    if let Some(choice) = episode_choice {
        let range = find_episode(episodes, &choice)?;
        return Ok(Some(Selection {
            from: range.from,
            to: range.to,
            episode: Some(range.episode.clone()),
        }));
    }
    if let Some(id) = chapter_id {
        if let Some(range) = legacy.iter().find(|range| range.chapter.id == id) {
            return Ok(Some(Selection {
                from: range.from,
                to: range.to,
                episode: None,
            }));
        }
        ensure!(
            chapters.iter().any(|chapter| chapter.id == id),
            "chapter must be an existing ID in the calling session"
        );
        let mut members = episodes
            .iter()
            .filter(|range| range.episode.chapter_id == id);
        let first = members
            .next()
            .context("chapter has no episodes in the calling session")?;
        return Ok(Some(Selection {
            from: first.from,
            to: members.next_back().map_or(first.to, |last| last.to),
            episode: None,
        }));
    }
    Ok(None)
}
