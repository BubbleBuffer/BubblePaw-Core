use super::*;
use crate::common::append_tool_calls;

#[tokio::test]
async fn restart_marks_unknown_reattaches_and_never_replays() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (parent_id, child_id, chat) = {
        let store = Store::open_data_dir(dir.path())?;
        let parent = store.create_session("interrupted parent")?;
        let child = store.create_session_with_parent(
            "interrupted child",
            Default::default(),
            Some(&parent.id),
        )?;
        append_tool_calls(
            &store,
            &[
                (&parent.id, vec![("spawn-interrupted", "agent", json!({}))]),
                (&child.id, vec![("effect-interrupted", "effect", json!({}))]),
            ],
        )?;
        (
            parent.id.clone(),
            child.id,
            store.chat_path(&parent.id)?.unwrap(),
        )
    };
    insert_interrupted_effect(
        &chat,
        &parent_id,
        "parent-int",
        "spawn-interrupted",
        "agent",
    )?;
    insert_interrupted_effect(
        &chat,
        &child_id,
        "child-int",
        "effect-interrupted",
        "effect",
    )?;

    let store = Store::open_data_dir(dir.path())?;
    assert!(store.pending_effects(&parent_id)?[0]["state"] == "unknown");
    assert!(store.pending_effects(&child_id)?[0]["state"] == "unknown");
    assert_eq!(store.run("child-int")?.status, "interrupted");
    let (entered, _rx) = mpsc::unbounded_channel();
    let probe = Arc::new(Probe(entered));
    let effects = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CounterTool {
        name: "effect",
        approval: Approval::Confirm,
        calls: effects.clone(),
    }))?;
    let mgr = Arc::new(AgentTools::new(
        store.clone(),
        Harness::new(store.clone(), probe, tools, Default::default()),
        None,
    ));
    let st = mgr.status(&parent_id, &json!({"sessionId": child_id}))?;
    assert!(st["handle"].as_str().unwrap().starts_with("agent:"));
    let mut owner = owner_ctx(&parent_id);
    owner.extensions = allow().into_extensions();
    mgr.send(&owner, json!({"sessionId": child_id, "text": "resume"}))?;
    assert_eq!(
        mgr.wait(&parent_id, &child_id, Some(crate::eventually::wait_ms()))
            .await?["text"],
        "answer:resume"
    );
    assert!(
        effects.load(Ordering::SeqCst) == 0
            && store.pending_effects(&child_id)?[0]["state"] == "unknown"
    );
    mgr.shutdown().await
}

#[tokio::test]
async fn eviction_preserves_terminal_states_and_subtree_cancel() -> Result<()> {
    let limits = Agents {
        max_depth: Some(2),
        max_retained: Some(1),
        ..Default::default()
    };
    let f = Fixture::new(limits.clone(), allow(), None)?;
    let owner = f.owner.session_id.clone();

    let first = f.spawn("first answer")?;
    let orig = first["handle"].as_str().unwrap().to_owned();
    f.wait(&first).await?;
    f.wait(&f.spawn("second evicts first")?).await?;
    assert!(f.manager.wait(&owner, &orig, Some(0)).await.is_err());
    assert_eq!(
        f.manager
            .status(&owner, &json!({"sessionId": sid(&first)}))?["text"],
        "answer:first answer"
    );
    f.manager
        .send(&f.owner, json!({"sessionId": sid(&first), "text": "again"}))?;
    assert_eq!(f.wait(&first).await?["text"], "answer:again");

    let branch = f.spawn("branch")?;
    f.wait(&branch).await?;
    let bid = sid(&branch).to_owned();
    let b_owner = ToolContext {
        session_id: bid.clone(),
        ..f.owner.clone()
    };
    let leaf = f.manager.start(&b_owner, json!({"task": "idle leaf"}))?;
    let lid = sid(&leaf).to_owned();
    f.manager
        .wait(&bid, &lid, Some(crate::eventually::wait_ms()))
        .await?;
    f.wait(&f.spawn("evicts leaf")?).await?;
    assert!(f.parent.cancel(&owner));
    let profs = vec![f.manager.profile("read-only").unwrap().clone()];
    let rep = AgentTools::from_profiles(f.store.clone(), profs)?.with_limits(limits);
    assert_eq!(
        rep.status(&owner, &json!({"sessionId": bid}))?["status"],
        "cancelled"
    );
    assert_eq!(
        rep.status(&bid, &json!({"sessionId": lid}))?["status"],
        "cancelled"
    );
    rep.send(
        &b_owner,
        json!({"sessionId": lid, "text": "continue cancelled"}),
    )?;
    assert_eq!(
        rep.wait(&bid, &lid, Some(crate::eventually::wait_ms()))
            .await?["status"],
        "completed"
    );
    f.manager.shutdown().await?;
    rep.shutdown().await
}
