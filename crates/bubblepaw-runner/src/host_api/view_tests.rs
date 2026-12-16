use super::*;
use anyhow::Result;

#[tokio::test]
async fn bounded_views_strip_private_fields_reuse_cache_and_cap_sidebar_and_lru() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::in_memory()?;
    let session = store.create_session_with_workspace("bounded view", root.path())?;
    let mut ctx = HostCtx::for_store(store.clone(), root.path());
    ctx.views = Some(Arc::new(std::sync::Mutex::new(views::ServingView::new()?)));
    dispatch(
        &ctx,
        Profile::Edit,
        "run.start",
        json!({"session_id":session.id,"text":"hello"}),
    )
    .await?;
    dispatch(
        &ctx,
        Profile::Read,
        "run.wait",
        json!({"session_id":session.id}),
    )
    .await?;
    let messages = (0..205)
        .map(|index| bubblepaw_core::Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.id.clone(),
            role: bubblepaw_core::Role::Assistant,
            origin: None,
            content: bubblepaw_core::text_blocks(format!("message {index}")),
            tool_calls: Vec::new(),
            tool_call_id: None,
            provider_state: Some(json!({"private":"provider-only"})),
            is_error: false,
            created_at: "2026-10-29T00:00:00Z".into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    store.append_batch(&messages)?;
    let first: views::SessionViewResult = serde_json::from_value(
        dispatch(
            &ctx,
            Profile::Read,
            "session.view",
            json!({"session_id":session.id}),
        )
        .await?,
    )?;
    assert_eq!(first.view.messages.len(), 200);
    assert!(first.view.limits.messages_truncated);
    assert!(
        first
            .view
            .messages
            .iter()
            .all(|m| m.provider_state.is_none())
    );
    assert!(first.view.runs.iter().all(|r| r.get("text").is_none()));
    assert_eq!(first.view.session.message_count, 207);
    let writes = ctx
        .views
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .db
        .total_changes();
    let second = dispatch(
        &ctx,
        Profile::Read,
        "session.view",
        json!({"session_id":session.id}),
    )
    .await?;
    assert_eq!(second["revision"], first.revision);
    assert_eq!(
        ctx.views
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .db
            .total_changes(),
        writes
    );
    assert_eq!(
        dispatch(&ctx, Profile::Read, "session.sidebar", json!({})).await?[0]["id"],
        session.id
    );

    store.update_host_state(&session.id, "question-fixture", "question", |_| {
        Ok(json!({"id":"question","status":"pending","text":"answer?"}))
    })?;
    let view = dispatch(
        &ctx,
        Profile::Read,
        "session.view",
        json!({"session_id":session.id}),
    )
    .await?;
    assert_eq!(view["view"]["session"]["status"], "waiting_for_answer");
    assert_eq!(
        dispatch(&ctx, Profile::Read, "session.sidebar", json!({})).await?[0]["status"],
        "waiting_for_answer"
    );

    let mut ids = Vec::new();
    for index in 0..70 {
        ids.push(
            store
                .create_session_with_workspace(format!("session {index}"), root.path())?
                .id,
        );
    }
    assert_eq!(
        dispatch(&ctx, Profile::Read, "session.sidebar", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        64
    );
    for id in ids.iter().take(6) {
        dispatch(
            &ctx,
            Profile::Read,
            "session.view",
            json!({"session_id":id}),
        )
        .await?;
    }
    let cache = ctx.views.as_ref().unwrap().lock().unwrap();
    assert_eq!(
        cache
            .db
            .query_row("SELECT COUNT(*) FROM views", [], |row| row.get::<_, i64>(0))?,
        4
    );
    Ok(())
}
