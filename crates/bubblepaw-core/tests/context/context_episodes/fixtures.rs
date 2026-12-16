use super::*;

pub(super) async fn canonical_history(
    store: &Store,
    session: &str,
    turns: usize,
) -> Result<Vec<Message>> {
    let foreign = store.create_session_with_parent("foreign", Default::default(), Some(session))?;
    let agent = harness(store);
    for index in 0..turns {
        agent
            .prompt(session, format!("request {index}"), RunOptions::default())
            .await?;
        agent
            .prompt(&foreign.id, "foreign request", RunOptions::default())
            .await?;
    }
    store.messages(session)
}

pub(super) fn episode(session: &str, ordinal: usize, range: &[Message]) -> ContextEpisode {
    ContextEpisode {
        id: format!("{session}:episode:{ordinal}"),
        session_id: session.into(),
        ordinal,
        first_message_id: range.first().unwrap().id.clone(),
        last_message_id: range.last().unwrap().id.clone(),
        source_tokens: 32_000,
        cap: 2_000,
        origin_request_id: None,
        title: format!("Episode {ordinal}"),
        summary: format!("Facts retained from episode {ordinal}."),
        model: "summary-model".into(),
        usage: Some(Usage {
            input_tokens: 32_000,
            output_tokens: 2_100,
            ..Default::default()
        }),
        reasoning: None,
        created_at: range.last().unwrap().created_at.clone(),
        chapter_id: String::new(),
    }
}

pub(super) fn persisted_context(store: &Store, session: &str) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "episodes": store.context_episodes(session)?,
        "chapters": store.context_subject_chapters(session)?,
    }))
}

pub(super) fn view(session: &str, frontier: Option<i64>, prefix: Message) -> ContextView {
    ContextView {
        session_id: session.into(),
        frontier,
        system_prompt: "Frozen fixture instructions".into(),
        prefix: vec![prefix],
        masked_tool_output_ids: Vec::new(),
        clipped_tool_call_ids: Vec::new(),
        created_at: "2026-10-08T00:00:00Z".into(),
        threshold: 200_000,
        budget: 100_000,
        tokens: 40_000,
        blocks: Vec::new(),
        blocks_estimated: true,
    }
}
