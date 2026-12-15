//! Gather facts are committed with their episode, never as a separate write.
use super::*;

pub(super) fn gather_events(
    batch: &EpisodeBatch,
    trigger: ContextTrigger,
    config: &EpisodeConfig,
) -> Vec<ContextEvent> {
    let episode = &batch.episode;
    let (source_target_tokens, source_max_tokens) = config.resolved_source_bounds();
    let trigger_text = match trigger {
        ContextTrigger::Manual => "user asked to compact".into(),
        ContextTrigger::Pressure => format!(
            "pressure gather: {} source tokens, target {}, maximum {}",
            episode.source_tokens, source_target_tokens, source_max_tokens
        ),
        ContextTrigger::Emergency => format!(
            "emergency gather: {} source tokens, target {}, maximum {}",
            episode.source_tokens, source_target_tokens, source_max_tokens
        ),
        ContextTrigger::SourceSize | ContextTrigger::SubjectChange => format!(
            "episode reached {} source tokens, target {}",
            episode.source_tokens, source_target_tokens
        ),
    };
    vec![ContextEvent {
        id: new_id(),
        session_id: episode.session_id.clone(),
        kind: ContextEventKind::EpisodeWritten,
        created_at: episode.created_at.clone(),
        trigger,
        trigger_text,
        first_message_id: episode.first_message_id.clone(),
        last_message_id: episode.last_message_id.clone(),
        episode_ids: vec![episode.id.clone()],
        summary_id: Some(episode.id.clone()),
        tokens_before: Some(episode.source_tokens as u64),
        tokens_after: text_tokens(&episode.summary) as u64,
        input_before: None,
        input_after: None,
        input_estimated: true,
    }]
}
