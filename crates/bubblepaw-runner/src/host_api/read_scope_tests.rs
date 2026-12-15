use super::*;
use anyhow::Result;

async fn read(ctx: &HostCtx, method: &str, params: Value) -> Result<Value, HostError> {
    dispatch(ctx, Profile::Read, method, params).await
}

#[tokio::test]
async fn host_reads_foreign_sessions_while_workspace_reads_and_mutations_stay_separate()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let (a, b) = (root.path().join("a"), root.path().join("b"));
    std::fs::create_dir_all(&a)?;
    std::fs::create_dir_all(&b)?;
    let store = Store::open_data_dir(root.path().join("data"))?;
    let first = store.create_session_with_workspace("a one", &a)?;
    let second = store.create_session_with_workspace("a two", &a)?;
    let foreign = store.create_session_with_workspace("foreign", &b)?;
    let child =
        store.create_session_with_parent("foreign child", Default::default(), Some(&foreign.id))?;
    store.update_host_state(&child.id, "fixture", "question", |_| {
        Ok(json!({"id":"pending","status":"pending","text":"foreign question","options":[],"parent_session_id":foreign.id}))
    })?;
    let mut scoped = HostCtx::for_store(store, &a);
    scoped.views = Some(Arc::new(std::sync::Mutex::new(views::ServingView::new()?)));
    let params = json!({"session_id":foreign.id,"id":"missing","kind":"episode","limit":10});
    for method in [
        "session.state",
        "session.view",
        "session.history",
        "history.messages",
        "context.view",
        "context.structure",
        "context.summary",
        "context.events",
        "history.range",
        "environment.inspect",
        "process.list",
        "approval.list",
        "todo.list",
        "attachments.read",
        "artifacts.list",
        "artifacts.read",
        "events.after",
        "run.wait",
    ] {
        assert_eq!(
            read(&scoped, method, params.clone())
                .await
                .unwrap_err()
                .http_status(),
            409,
            "{method}"
        );
    }
    assert_eq!(
        read(
            &scoped,
            "question.pending_child",
            json!({"session_id":child.id})
        )
        .await
        .unwrap_err()
        .http_status(),
        409
    );

    let mut host = scoped.clone();
    host.read_scope = ReadScope::Host;
    assert_eq!(
        read(&host, "session.state", json!({"session_id":foreign.id})).await?["session"]["id"],
        foreign.id
    );
    assert_eq!(
        read(&host, "session.view", json!({"session_id":foreign.id})).await?["view"]["session"]["id"],
        foreign.id
    );
    assert_eq!(
        read(&host, "process.list", json!({"session_id":foreign.id})).await?,
        json!({"jobs":[]})
    );
    assert_eq!(
        read(
            &host,
            "question.pending_child",
            json!({"session_id":child.id})
        )
        .await?["id"],
        "pending"
    );
    assert_eq!(
        dispatch(
            &host,
            Profile::Edit,
            "session.rename",
            json!({"session_id":foreign.id,"title":"no"})
        )
        .await
        .unwrap_err()
        .http_status(),
        409
    );

    let mut diff_ws = scoped.clone();
    diff_ws.workspace = b;
    assert_eq!(
        read(&diff_ws, "process.list", json!({"session_id":foreign.id}))
            .await
            .unwrap_err()
            .http_status(),
        409
    );

    assert_eq!(
        read(&host, "session.sidebar", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        read(&scoped, "session.sidebar", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let page = read(&scoped, "session.list", json!({"limit":1})).await?;
    let next = read(
        &scoped,
        "session.list",
        json!({"limit":1,"cursor":page["next_cursor"]}),
    )
    .await?;
    let mut ids = vec![
        page["sessions"][0]["id"].as_str().unwrap().to_owned(),
        next["sessions"][0]["id"].as_str().unwrap().to_owned(),
    ];
    ids.sort();
    let mut expected = vec![first.id, second.id];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(next["next_cursor"].is_null());
    assert_eq!(
        read(&host, "session.sidebar", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn events_search_and_title_search_respect_scope_unicode_and_cold_archives() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (a, b) = (root.path().join("a"), root.path().join("b"));
    std::fs::create_dir_all(&a)?;
    std::fs::create_dir_all(&b)?;
    let store = Store::open_data_dir(root.path().join("data"))?;
    let first = store.create_session_with_workspace("Shared Résumé 100%_ [draft]", &a)?;
    let foreign = store.create_session_with_workspace("Shared project B", &b)?;
    store.create_session_with_visibility(
        "Shared internal",
        Default::default(),
        Some(&first.id),
        true,
    )?;
    let scoped = HostCtx::for_store(store.clone(), &a);
    let mut other = scoped.clone();
    other.workspace = b.clone();
    other.read_scope = ReadScope::Workspace(b.clone());
    let mut live = events::subscribe(&scoped, None, None)?.receiver;
    for (ctx, id) in [(&scoped, &first.id), (&other, &foreign.id)] {
        dispatch(
            ctx,
            Profile::Edit,
            "run.start",
            json!({"session_id":id,"text":"synthetic needle"}),
        )
        .await?;
        dispatch(ctx, Profile::Read, "run.wait", json!({"session_id":id})).await?;
    }
    let mut host = scoped.clone();
    host.read_scope = ReadScope::Host;
    let all_ev = read(&host, "events.after", json!({"after":0})).await?;
    assert!(
        all_ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["session_id"] == foreign.id)
    );
    let local_ev = read(&scoped, "events.after", json!({"after":0})).await?;
    assert!(!local_ev["events"].as_array().unwrap().is_empty());
    assert!(
        local_ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["session_id"] == first.id)
    );
    assert!(
        events::subscribe(&scoped, Some(0), None)?
            .replay
            .iter()
            .all(|e| e.session_id == first.id)
    );
    assert_eq!(
        events::subscribe(&scoped, Some(0), Some(&foreign.id))
            .err()
            .unwrap()
            .http_status(),
        409
    );
    let foreign_ev = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let ev = live.recv().await?;
            if ev.session_id == foreign.id {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert!(
        !events::visible(&scoped, &foreign_ev, None) && events::visible(&host, &foreign_ev, None)
    );

    assert_eq!(
        read(&host, "session.search", json!({"query":"needle"}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let local_hits = read(&scoped, "session.search", json!({"query":"needle"})).await?;
    assert_eq!(local_hits.as_array().unwrap().len(), 1);
    assert_eq!(local_hits[0]["session_id"], first.id);
    assert_eq!(
        read(
            &scoped,
            "session.search",
            json!({"query":"needle","session_id":foreign.id})
        )
        .await
        .unwrap_err()
        .http_status(),
        409
    );

    for q in ["RÉSUMÉ", "100%_", "[draft]", " 100"] {
        let page = read(&scoped, "session.list", json!({"query":q})).await?;
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1, "{q}");
        assert_eq!(page["sessions"][0]["id"], first.id);
    }
    assert!(
        read(&scoped, "session.list", json!({"query":null}))
            .await?
            .is_array()
    );
    let archived_path = store.chat_path(&foreign.id)?.unwrap();
    assert!(store.archive_chat(&foreign.id)? && !archived_path.exists());
    let host_rows =
        read(&host, "session.list", json!({"query":"SHARED","limit":10})).await?["sessions"]
            .as_array()
            .unwrap()
            .clone();
    assert_eq!(host_rows.len(), 2);
    let row = host_rows.iter().find(|r| r["id"] == foreign.id).unwrap();
    assert!(row["usage"].is_null() && row["needs_you"] == false && row["running"] == false);
    assert_eq!(row["workspace"], json!(b.canonicalize()?));
    assert!(
        !archived_path.exists(),
        "search must not restore an archive"
    );
    let scoped_rows = read(&scoped, "session.list", json!({"query":"shared","limit":1})).await?;
    assert_eq!(scoped_rows["sessions"].as_array().unwrap().len(), 1);
    assert!(scoped_rows["next_cursor"].is_null());
    for bad in [
        json!({"query":true}),
        json!({"query":"shared","limit":0}),
        json!({"query":"shared","cursor":"bad"}),
    ] {
        assert_eq!(
            read(&scoped, "session.list", bad)
                .await
                .unwrap_err()
                .rpc_code(),
            -32000
        );
    }
    Ok(())
}

#[test]
fn read_checks_do_not_bind_legacy_chats_restore_archives_or_commit_transactions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let store = Store::open_data_dir(root.path().join("data"))?;
    let legacy = store.create_session("unbound legacy")?;
    let bound = store.create_session_with_workspace("archived", &workspace)?;
    let active = store.chat_path(&bound.id)?.unwrap();
    let archive = active.with_extension("db.zst");
    assert!(store.archive_chat(&bound.id)? && archive.exists() && !active.exists());
    let ctx = HostCtx::for_store(store.clone(), workspace);
    let before = store.storage_stats()?;
    ctx.ensure_read_session(&legacy.id)?;
    ctx.ensure_read_session(&bound.id)?;
    assert!(ctx.read_scope.allows(&store, &legacy.id)?);
    assert!(ctx.read_scope.allows(&store, &bound.id)?);
    assert!(store.session_workspace(&legacy.id)?.is_none());
    assert!(store.bound_workspace()?.is_none());
    assert!(archive.exists() && !active.exists());
    let after = store.storage_stats()?;
    assert_eq!(after.transaction_count, before.transaction_count);
    assert_eq!(
        after.catalog_transaction_count,
        before.catalog_transaction_count
    );
    Ok(())
}

#[tokio::test]
async fn context_reads_reject_cross_session_summaries_and_invalid_ranges_without_writes()
-> Result<()> {
    use bubblepaw_core::{
        ContextEpisode, ContextSubjectChapter, EpisodeBatch, Message, Role, SubjectChapterStatus,
    };
    let root = tempfile::tempdir()?;
    let store = Store::open_data_dir(root.path().join("data"))?;
    let own = store.create_session_with_workspace("own", root.path())?;
    let other = store.create_session_with_workspace("other", root.path())?;
    let first = Message::new(&own.id, Role::User, "question".into());
    let last = Message::new(&own.id, Role::Assistant, "answer".into());
    store.append_batch(&[first.clone(), last.clone()])?;
    store.save_episode_batch(&EpisodeBatch {
        episode: ContextEpisode {
            id: "episode".into(),
            session_id: own.id.clone(),
            ordinal: 1,
            first_message_id: first.id.clone(),
            last_message_id: last.id.clone(),
            source_tokens: 100,
            cap: 20,
            origin_request_id: None,
            title: "Episode".into(),
            summary: "Retained facts".into(),
            model: "scripted".into(),
            usage: None,
            reasoning: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            chapter_id: "chapter".into(),
        },
        decisions: Vec::new(),
        open_chapter: ContextSubjectChapter {
            id: "chapter".into(),
            session_id: own.id.clone(),
            ordinal: 1,
            first_episode_ordinal: 1,
            last_episode_ordinal: 1,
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
        },
        closed_chapter: None,
        close_after_episode: None,
        expected_previous_coverage: None,
    })?;
    let ctx = HostCtx::for_store(store.clone(), root.path());
    let summary = json!({"session_id":own.id,"kind":"episode","id":"episode"});
    assert_eq!(
        read(&ctx, "context.summary", summary.clone()).await?["summary"],
        "Retained facts"
    );
    let (s0, s1) = (
        store.message_seq(&own.id, &first.id)?,
        store.message_seq(&own.id, &last.id)?,
    );
    let before = store.storage_stats()?;
    let (sid, mid) = (&own.id, &first.id);
    for (method, params) in [
        // An episode id from another session, an unknown kind and a blank id.
        (
            "context.summary",
            json!({"session_id":other.id,"kind":"episode","id":"episode"}),
        ),
        (
            "context.summary",
            json!({"session_id":sid,"kind":"unsupported","id":"episode"}),
        ),
        (
            "context.summary",
            json!({"session_id":sid,"kind":"episode","id":" "}),
        ),
        // Ranges: one bound, reversed, negative, mixed seq and ids, unknown id, bad limits.
        ("history.range", json!({"session_id":sid,"first_seq":s0})),
        (
            "history.range",
            json!({"session_id":sid,"first_seq":s1,"last_seq":s0}),
        ),
        (
            "history.range",
            json!({"session_id":sid,"first_seq":-1,"last_seq":1}),
        ),
        (
            "history.range",
            json!({"session_id":sid,"first_seq":0,"last_seq":10,"first_message_id":mid,"last_message_id":last.id}),
        ),
        (
            "history.range",
            json!({"session_id":sid,"first_message_id":mid,"last_message_id":"missing"}),
        ),
        (
            "history.range",
            json!({"session_id":sid,"first_seq":0,"last_seq":10,"limit":0}),
        ),
        (
            "history.range",
            json!({"session_id":sid,"first_seq":0,"last_seq":10,"limit":1001}),
        ),
    ] {
        assert!(
            read(&ctx, method, params.clone()).await.is_err(),
            "{method} {params}"
        );
    }
    let after = store.storage_stats()?;
    assert_eq!(after.transaction_count, before.transaction_count);
    assert_eq!(after.chat_transaction_count, before.chat_transaction_count);
    Ok(())
}
