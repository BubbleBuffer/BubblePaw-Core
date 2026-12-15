use super::*;
use bubblepaw_context::episodes::EpisodeConfig;
use bubblepaw_core::{ContextEpisode, ContextEvent, ContextEventKind, ContextTrigger};

fn assert_safe_fact(event: &ContextEvent, session: &str) {
    assert_eq!(event.session_id, session);
    assert!(!event.id.is_empty());
    assert!(!event.created_at.is_empty());
    assert!(!event.trigger_text.trim().is_empty());
    assert!(event.trigger_text.chars().count() <= 160);
    for private_text in ["request 0", "datum", "Retained summary", "PRIVATE_FOCUS"] {
        assert!(!event.trigger_text.contains(private_text));
    }
    assert_eq!(event.input_before, None);
    assert_eq!(event.input_after, None);
    assert!(event.input_estimated);
}

fn text_tokens(text: &str) -> Result<u64> {
    let tokenizer = tiktoken_rs::bpe_for_tokenizer(tiktoken_rs::tokenizer::Tokenizer::O200kBase)?;
    Ok(tokenizer.encode_ordinary(text).len() as u64)
}

fn assert_episode_fact(event: &ContextEvent, episode: &ContextEpisode) -> Result<()> {
    assert_safe_fact(event, &episode.session_id);
    assert_eq!(event.kind, ContextEventKind::EpisodeWritten);
    assert_eq!(event.first_message_id, episode.first_message_id);
    assert_eq!(event.last_message_id, episode.last_message_id);
    assert_eq!(event.episode_ids, vec![episode.id.clone()]);
    assert_eq!(event.summary_id.as_deref(), Some(episode.id.as_str()));
    assert_eq!(event.tokens_before, Some(episode.source_tokens as u64));
    assert_eq!(event.tokens_after, text_tokens(&episode.summary)?);
    Ok(())
}

async fn short_fixture() -> Result<Fixture> {
    let fixture = Fixture::new(0).await?;
    let messages = [
        ("short-user", "user", "request 0 PRIVATE_SOURCE"),
        ("short-assistant", "assistant", "Completed the short task."),
    ]
    .into_iter()
    .map(|(id, role, content)| {
        serde_json::from_value(serde_json::json!({
            "id":id, "session_id":fixture.session, "role":role, "content":content,
            "created_at":"2026-10-27T00:00:00Z"
        }))
    })
    .collect::<serde_json::Result<Vec<Message>>>()?;
    fixture.store.append_batch(&messages)?;
    Ok(fixture)
}

#[tokio::test]
async fn ordinary_gathers_commit_source_size_facts_with_no_added_transactions() -> Result<()> {
    let fixture = Fixture::new(4).await?;
    let worker = fixture.worker(Arc::new(Models::default()));
    let before = fixture.store.storage_stats()?.transaction_count;
    worker.precompute(&fixture.session).await?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    let events = fixture.store.context_events(&fixture.session)?;
    assert!(!episodes.is_empty());
    assert_eq!(events.len(), episodes.len());
    for (event, episode) in events.iter().zip(&episodes) {
        assert_episode_fact(event, episode)?;
        assert_eq!(event.trigger, ContextTrigger::SourceSize);
        assert_eq!(
            event.trigger_text,
            format!(
                "episode reached {} source tokens, target {}",
                episode.source_tokens,
                bubblepaw_context::episodes::EPISODE_TARGET_TOKENS
            )
        );
    }
    let after = fixture.store.storage_stats()?.transaction_count;
    assert_eq!(after, before + episodes.len() as u64);
    worker.precompute(&fixture.session).await?;
    assert_eq!(fixture.store.context_events(&fixture.session)?, events);
    assert_eq!(fixture.store.storage_stats()?.transaction_count, after);
    Ok(())
}

#[tokio::test]
async fn pressure_gather_records_pressure_and_stale_coverage_records_nothing() -> Result<()> {
    let fixture = Fixture::new(4).await?;
    let worker = fixture.worker(Arc::new(Models::default()));
    let end = fixture.store.messages(&fixture.session)?.len();
    let before = fixture.store.storage_stats()?.transaction_count;
    worker
        .gather_pressure_step(&fixture.session, end, false, None)
        .await?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    let events = fixture.store.context_events(&fixture.session)?;
    assert_eq!(episodes.len(), 1);
    assert_eq!(events.len(), 1);
    assert_episode_fact(&events[0], &episodes[0])?;
    assert_eq!(events[0].trigger, ContextTrigger::Pressure);
    assert!(events[0].trigger_text.starts_with("pressure gather: "));
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before + 1);
    worker
        .gather_pressure_step(&fixture.session, end, false, None)
        .await?;
    assert_eq!(fixture.store.context_events(&fixture.session)?, events);
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before + 1);
    Ok(())
}

#[tokio::test]
async fn forced_short_gather_records_emergency_with_no_added_transaction() -> Result<()> {
    let fixture = short_fixture().await?;
    let worker = fixture.worker(Arc::new(Models::default()));
    let before = fixture.store.storage_stats()?.transaction_count;
    worker
        .gather_pressure_step(&fixture.session, 2, false, None)
        .await?;
    assert!(fixture.store.context_events(&fixture.session)?.is_empty());
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before);
    worker
        .gather_pressure_step(&fixture.session, 2, true, None)
        .await?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    let events = fixture.store.context_events(&fixture.session)?;
    assert_eq!(episodes.len(), 1);
    assert_eq!(events.len(), 1);
    assert_episode_fact(&events[0], &episodes[0])?;
    assert_eq!(events[0].trigger, ContextTrigger::Emergency);
    assert!(events[0].trigger_text.starts_with("emergency gather: "));
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before + 1);
    Ok(())
}

#[tokio::test]
async fn manual_gather_fact_does_not_persist_focus_or_source_contents() -> Result<()> {
    let fixture = short_fixture().await?;
    let models = Arc::new(Models::default());
    let worker = fixture.worker(models.clone());
    let before = fixture.store.storage_stats()?.transaction_count;
    worker
        .compact_until(&fixture.session, 2, Some("PRIVATE_FOCUS"))
        .await?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    let events = fixture.store.context_events(&fixture.session)?;
    assert_eq!(episodes.len(), 1);
    assert_eq!(events.len(), 1);
    assert_episode_fact(&events[0], &episodes[0])?;
    assert_eq!(events[0].trigger, ContextTrigger::Manual);
    assert_eq!(events[0].trigger_text, "user asked to compact");
    assert!(!events[0].trigger_text.contains("PRIVATE_SOURCE"));
    assert_eq!(
        models.summaries.lock().unwrap()[0].focus.as_deref(),
        Some("PRIVATE_FOCUS")
    );
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before + 1);
    Ok(())
}

#[tokio::test]
async fn failed_episode_gather_commits_no_partial_facts() -> Result<()> {
    let fixture = Fixture::new(4).await?;
    let models = Arc::new(Models::default());
    models.blank_summary.store(true, Ordering::SeqCst);
    let worker = fixture.worker(models.clone());
    let before = fixture.store.storage_stats()?.transaction_count;
    assert!(worker.precompute(&fixture.session).await.is_err());
    assert!(fixture.store.context_events(&fixture.session)?.is_empty());
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before);
    Ok(())
}
