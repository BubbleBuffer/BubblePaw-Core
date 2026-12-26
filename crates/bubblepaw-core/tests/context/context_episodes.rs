#[path = "context_episodes/facts.rs"]
mod facts;
use crate::support;
use crate::support::legacy_checkpoint::insert_context_checkpoint;
use anyhow::Result;
use bubblepaw_core::{
    ContextCheckpoint, ContextEpisode, ContextView, InputKind, Message, MessageOrigin, Role,
    RunOptions, Store, SubjectChapterStatus, Usage, is_typed_user,
};
use support::harness;
#[path = "context_episodes/fixtures.rs"]
mod fixtures;
use fixtures::{canonical_history, episode, persisted_context, view};

#[tokio::test]
async fn context_views_replace_atomically_freeze_restart_and_start_empty_on_fork() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("views.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("views")?;
    let history = canonical_history(&store, &session.id, 3).await?;
    let canonical = serde_json::to_value(&history)?;
    store.save_episode_with_events(&episode(&session.id, 1, &history[..2]), None, &[])?;
    store.save_episode_with_events(
        &episode(&session.id, 2, &history[2..4]),
        Some(&history[1].id),
        &[],
    )?;
    let seq = store.message_seq(&session.id, &history[1].id)?;
    assert_eq!(
        store.context_view_frontier_message_id(&session.id, Some(seq))?,
        Some(history[1].id.clone())
    );
    assert!(
        store
            .context_view_frontier_message_id(&session.id, None)?
            .is_none()
    );
    let mut saved = view(&session.id, Some(seq), history[0].clone());
    assert!(store.context_view(&session.id)?.is_none());
    let before = store.storage_stats()?.serving_transaction_count;
    store.save_context_view(&saved)?;
    assert_eq!(store.storage_stats()?.serving_transaction_count, before);
    assert_eq!(
        serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
        serde_json::to_value(&saved)?
    );
    store.flush_serving()?;
    assert_eq!(store.storage_stats()?.serving_transaction_count, before + 1);
    let conn = rusqlite::Connection::open(Store::legacy_data_dir(&path).join("serving.db"))?;
    let data: String = conn.query_row(
        "SELECT data FROM context_views WHERE session_id=?1",
        [&session.id],
        |row| row.get(0),
    )?;
    assert!(!data.contains(&*history[0].text()));
    drop(conn);
    let baseline = serde_json::to_value(&saved)?;
    for _ in 0..4 {
        assert_eq!(
            serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
            baseline
        );
    }
    assert_eq!(store.storage_stats()?.serving_transaction_count, before + 1);
    for invalid in [
        Some(store.message_seq(&session.id, &history[0].id)?),
        Some(i64::MAX),
    ] {
        let mut bad = saved.clone();
        bad.frontier = invalid;
        assert!(store.save_context_view(&bad).is_err());
        assert_eq!(
            serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
            baseline
        );
        assert_eq!(store.storage_stats()?.serving_transaction_count, before + 1);
    }
    for bad in [
        ContextView {
            session_id: "missing".into(),
            ..saved.clone()
        },
        ContextView {
            masked_tool_output_ids: vec![history[4].id.clone()],
            ..saved.clone()
        },
        ContextView {
            clipped_tool_call_ids: vec!["missing".into()],
            ..saved.clone()
        },
    ] {
        assert!(store.save_context_view(&bad).is_err());
        assert_eq!(
            serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
            baseline
        );
    }
    store.flush_serving()?;
    let before = store.storage_stats()?.serving_transaction_count;
    saved.frontier = Some(store.message_seq(&session.id, &history[3].id)?);
    saved.prefix[0].content = bubblepaw_core::text_blocks("replacement summary");
    saved.system_prompt = "Replacement instructions".into();
    saved.created_at = "2026-10-08T01:00:00Z".into();
    saved.tokens = 30_000;
    let conn = rusqlite::Connection::open(Store::legacy_data_dir(&path).join("serving.db"))?;
    conn.execute_batch("CREATE TRIGGER reject_view_replacement BEFORE UPDATE ON context_views BEGIN SELECT RAISE(ABORT,'scripted replacement failure'); END;")?;
    assert!(store.save_context_view(&saved).is_err());
    assert_eq!(
        serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
        baseline
    );
    assert_eq!(store.storage_stats()?.serving_transaction_count, before);
    conn.execute_batch("DROP TRIGGER reject_view_replacement;")?;
    drop(conn);
    store.save_context_view(&saved)?;
    assert_eq!(store.storage_stats()?.serving_transaction_count, before);
    store.flush_serving()?;
    assert_eq!(store.storage_stats()?.serving_transaction_count, before + 1);
    assert_eq!(
        serde_json::to_value(store.messages(&session.id)?)?,
        canonical
    );
    harness(&store)
        .prompt(
            &session.id,
            "append after compaction",
            RunOptions::default(),
        )
        .await?;
    assert_eq!(
        serde_json::to_value(store.context_view(&session.id)?.unwrap())?,
        serde_json::to_value(&saved)?
    );
    let fork = store.fork(&session.id, "fork")?;
    assert!(store.context_view(&fork.id)?.is_none());
    assert!(store.context_checkpoint(&fork.id)?.is_none());
    assert!(store.context_chapters(&fork.id)?.is_empty());
    assert!(store.context_episodes(&fork.id)?.is_empty());
    assert!(store.context_subject_chapters(&fork.id)?.is_empty());
    drop(store);
    let reopened = Store::open(&path)?;
    assert_eq!(
        serde_json::to_value(reopened.context_view(&session.id)?.unwrap())?,
        serde_json::to_value(saved)?
    );
    let conn = rusqlite::Connection::open(Store::legacy_data_dir(&path).join("serving.db"))?;
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM context_views", [], |row| row
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn scripted_two_hundred_episodes_and_twenty_views_have_bounded_storage() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("storage.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("storage")?;
    let history = canonical_history(&store, &session.id, 200).await?;
    let canonical = serde_json::to_value(&history)?;
    let before = store.storage_stats()?.chat_transaction_count;
    for ordinal in 1..=200 {
        let start = (ordinal - 1) * 2;
        let mut next = episode(&session.id, ordinal, &history[start..start + 2]);
        next.summary = "S".repeat(8_000);
        let prev = start.checked_sub(1).map(|index| history[index].id.as_str());
        store.save_episode_with_events(&next, prev, &[])?;
        if ordinal % 10 == 0 {
            let mut prefix = history[0].clone();
            prefix.content = bubblepaw_core::text_blocks("P".repeat(96_000));
            let saved = view(
                &session.id,
                Some(store.message_seq(&session.id, &history[start + 1].id)?),
                prefix,
            );
            store.save_context_view(&saved)?;
        }
    }
    let stats = store.storage_stats()?;
    assert_eq!(stats.chat_transaction_count - before, 220);
    assert_eq!(store.context_episodes(&session.id)?.len(), 200);
    assert_eq!(
        serde_json::to_value(store.messages(&session.id)?)?,
        canonical
    );
    assert!(stats.page_bytes < 6 * 1024 * 1024);
    assert!(stats.database_bytes < 6 * 1024 * 1024);
    // A checkpoint runs at the commit that reaches 256 pages, so the file holds
    // up to 255 frames plus that transaction. A frame is a page and 24 bytes.
    let wal_limit = 32 + (256 + 64) * (4096 + 24);
    for database in [
        store.chat_path(&session.id)?.unwrap(),
        Store::legacy_data_dir(&path).join("serving.db"),
        Store::legacy_data_dir(&path).join("catalog.db"),
    ] {
        let wal = std::path::PathBuf::from(format!("{}-wal", database.display()));
        let bytes = std::fs::metadata(&wal).map_or(0, |metadata| metadata.len());
        assert!(
            bytes <= wal_limit,
            "retained WAL {}: {bytes} bytes",
            wal.display()
        );
    }
    store.idle_checkpoint()?;
    assert_eq!(store.storage_stats()?.wal_bytes, 0);
    Ok(())
}

#[tokio::test]
async fn origin_round_trips_admission_queue_restart_and_consumption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("origins.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("origin")?;
    let typed = store.queue(&session.id, InputKind::Followup, "typed")?;
    let generated = store.queue_with_origin(
        &session.id,
        InputKind::Steer,
        "generated",
        MessageOrigin::Generated,
    )?;
    let child = store.queue_with_origin(
        &session.id,
        InputKind::Followup,
        "Task:\nchild",
        MessageOrigin::ChildTask,
    )?;
    assert_eq!(typed.origin, Some(MessageOrigin::Typed));
    assert_eq!(generated.origin, Some(MessageOrigin::Generated));
    assert_eq!(child.origin, Some(MessageOrigin::ChildTask));
    drop(store);
    let store = Store::open(&path)?;
    assert_eq!(store.queued_inputs(&session.id)?[2].origin, child.origin);
    let agent = harness(&store);
    agent.resume(&session.id, RunOptions::default()).await?;
    let messages = store.messages(&session.id)?;
    let users: Vec<_> = messages.iter().filter(|m| m.role == Role::User).collect();
    assert_eq!(users.len(), 3);
    assert!(is_typed_user(users[0]));
    assert!(!is_typed_user(users[1]));
    assert!(!is_typed_user(users[2]));
    agent
        .prompt(
            &session.id,
            "Task:\nchild admitted",
            RunOptions {
                origin: MessageOrigin::ChildTask,
                ..Default::default()
            },
        )
        .await?;
    let admitted = store.messages(&session.id)?;
    assert_eq!(
        admitted[admitted.len() - 2].origin,
        Some(MessageOrigin::ChildTask)
    );
    assert!(!is_typed_user(&admitted[admitted.len() - 2]));
    Ok(())
}

#[tokio::test]
async fn missing_origin_counts_as_typed_regardless_of_text() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("no origin")?;
    let mut message = canonical_history(&store, &session.id, 1).await?.remove(0);
    message.origin = None;
    let json = serde_json::to_value(&message)?;
    assert!(json.get("origin").is_none());
    let mut restored: Message = serde_json::from_value(json)?;
    assert!(is_typed_user(&restored));
    restored.content = bubblepaw_core::text_blocks("Task:\nlooks like a wrapper");
    assert!(is_typed_user(&restored));
    restored.role = Role::Assistant;
    restored.origin = Some(MessageOrigin::Typed);
    assert!(!is_typed_user(&restored));
    Ok(())
}

#[tokio::test]
async fn episodes_extend_reopen_fork_and_reject_invalid_ranges_atomically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("episodes.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("source")?;
    let history = canonical_history(&store, &session.id, 3).await?;
    let foreign = store.create_session("foreign endpoint")?;
    harness(&store)
        .prompt(&foreign.id, "other", RunOptions::default())
        .await?;
    let foreign_history = store.messages(&foreign.id)?;

    let before = store.storage_stats()?.chat_transaction_count;
    let first = episode(&session.id, 1, &history[..2]);
    store.save_episode_with_events(&first, None, &[])?;
    assert_eq!(store.storage_stats()?.chat_transaction_count, before + 1);

    let next = episode(&session.id, 2, &history[2..4]);
    let baseline = persisted_context(&store, &session.id)?;
    let reject = |bad: &ContextEpisode, prev: Option<&str>| -> Result<()> {
        assert!(store.save_episode_with_events(bad, prev, &[]).is_err());
        assert_eq!(persisted_context(&store, &session.id)?, baseline);
        assert_eq!(store.storage_stats()?.chat_transaction_count, before + 1);
        Ok(())
    };
    for expected in [None, Some(history[0].id.as_str()), Some("missing")] {
        reject(&next, expected)?;
    }
    for first_id in [&history[0].id, &history[3].id, &foreign_history[0].id] {
        let mut bad = next.clone();
        bad.first_message_id = first_id.clone();
        reject(&bad, Some(&history[1].id))?;
    }
    for last_id in [&history[1].id, &foreign_history[1].id, &"missing".into()] {
        let mut bad = next.clone();
        bad.last_message_id = last_id.clone();
        reject(&bad, Some(&history[1].id))?;
    }
    for ordinal in [0, 1, 3, usize::MAX] {
        let mut bad = next.clone();
        bad.ordinal = ordinal;
        reject(&bad, Some(&history[1].id))?;
    }
    let mut bad = next.clone();
    bad.id = first.id.clone();
    reject(&bad, Some(&history[1].id))?;
    bad = next.clone();
    bad.summary = String::new();
    reject(&bad, Some(&history[1].id))?;
    bad = next.clone();
    bad.title = "first\nsecond".into();
    reject(&bad, Some(&history[1].id))?;

    store.save_episode_with_events(&next, Some(&history[1].id), &[])?;
    assert_eq!(
        store.episode_coverage_token(&session.id)?,
        Some(history[3].id.clone())
    );
    let fork = store.fork(&session.id, "fork")?;
    assert!(store.context_episodes(&fork.id)?.is_empty());
    assert!(store.episode_coverage_token(&fork.id)?.is_none());
    let persisted = persisted_context(&store, &session.id)?;
    drop(store);
    let reopened = Store::open(&path)?;
    assert_eq!(persisted_context(&reopened, &session.id)?, persisted);
    Ok(())
}

#[tokio::test]
async fn episode_coverage_can_start_after_checkpoint_and_closed_legacy_chapters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-chapters.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("checkpoint")?;
    let history = canonical_history(&store, &session.id, 2).await?;
    let checkpoint = ContextCheckpoint {
        files_touched: Vec::new(),
        id: "cutoff".into(),
        session_id: session.id.clone(),
        through_message_id: history[1].id.clone(),
        model: "legacy".into(),
        summary: "legacy".into(),
        created_at: history[1].created_at.clone(),
        usage: None,
    };
    // Seed a closed legacy subject chapter to verify episode writes add an open FK placeholder.
    let conn = rusqlite::Connection::open(store.chat_path(&session.id)?.unwrap())?;
    insert_context_checkpoint(&conn, &checkpoint)?;
    let closed_json = serde_json::json!({
        "id": "closed-1",
        "session_id": session.id,
        "ordinal": 1,
        "first_episode_ordinal": 1,
        "last_episode_ordinal": 1,
        "status": "closed",
        "description": "Legacy",
        "summary": "Legacy closed summary",
        "related_ids": [],
        "related_evidence": [],
        "model": "legacy"
    })
    .to_string();
    conn.execute(
        "INSERT INTO context_subject_chapters(id,session_id,ordinal,first_episode_ordinal,last_episode_ordinal,status,data) VALUES('closed-1',?1,1,1,1,'closed',?2)",
        rusqlite::params![session.id, closed_json],
    )?;
    drop(conn);

    store.save_episode_with_events(
        &episode(&session.id, 1, &history[2..4]),
        Some(&history[1].id),
        &[],
    )?;
    let chapters = store.context_subject_chapters(&session.id)?;
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].status, SubjectChapterStatus::Closed);
    assert_eq!(chapters[1].status, SubjectChapterStatus::Open);
    assert_eq!(chapters[1].ordinal, 2);
    Ok(())
}
