//! Episode planning and open chapter creation.
use super::*;
use crate::episodes::PlannedEpisode;

pub(super) fn next_episode(
    snapshot: &HistorySnapshot,
    coverage_end: usize,
    end_limit: Option<usize>,
    manual: bool,
    config: &EpisodeConfig,
) -> Result<Option<PlannedEpisode>> {
    let ordinary = snapshot
        .plan_with_config(coverage_end, config)?
        .episodes
        .into_iter()
        .next();
    Ok(match ordinary {
        Some(planned) if end_limit.is_none_or(|limit| planned.message_range.end <= limit) => {
            Some(planned)
        }
        _ if manual => snapshot.manual_episode(coverage_end, end_limit.unwrap()),
        _ => None,
    })
}

pub(super) fn new_open_chapter(
    session: &str,
    chapter_ordinal: usize,
    episode_ordinal: usize,
) -> ContextSubjectChapter {
    ContextSubjectChapter {
        id: new_id(),
        session_id: session.into(),
        ordinal: chapter_ordinal,
        first_episode_ordinal: episode_ordinal,
        last_episode_ordinal: episode_ordinal,
        status: SubjectChapterStatus::Open,
        description: None,
        summary: None,
        related_ids: Vec::new(),
        related_evidence: Vec::new(),
        decisions: None,
        sections: None,
        model: None,
        usage: None,
        reasoning: None,
    }
}
