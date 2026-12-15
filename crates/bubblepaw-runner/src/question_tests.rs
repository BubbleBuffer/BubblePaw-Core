use super::*;
use bubblepaw_core::{
    CancellationToken, EventKind, HarnessConfig, HarnessEvent, ModelRequest, ModelResponse,
    Provider, StreamCallback,
};
use std::time::Duration;

struct Idle;
#[async_trait]
impl Provider for Idle {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse::default())
    }
}
/// Answers queue through this harness, so it must share the test store.
fn test_harness(store: &Store) -> Harness {
    Harness::new(
        store.clone(),
        Arc::new(Idle),
        ToolRegistry::new(),
        HarnessConfig::default(),
    )
}
fn context(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: "question-test".into(),
        invocation_id: "question-call".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}
async fn pending(tools: &QuestionTools, session: &str) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(value) = tools.pending(session)? {
                return Ok(value);
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}
fn question_events(harness: &Harness, parent: &str, cursor: u64) -> Result<Vec<HarnessEvent>> {
    let _ = harness.last_sequence();
    Ok(harness
        .events_after(cursor, Some(parent), 100)?
        .into_iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::HostStateChanged { key, .. }
                    if key == "child_question" || key == "child_question_answer"
            )
        })
        .collect())
}

#[tokio::test]
async fn root_and_child_question_lifecycle_cancel_and_validation() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("question")?.id;
    let tools = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
    let task_tools = tools.clone();
    let call_context = context(&session);
    let task = tokio::spawn(async move {
        task_tools
            .ask(
                call_context,
                json!({"text": "Choose", "options": ["A", "B"]}),
            )
            .await
    });
    let question = pending(&tools, &session).await?;
    let harness = test_harness(&store);
    assert!(tools.answer(&harness, &session, "wrong-id", "C").is_err());
    assert!(
        tools
            .ask(context(&session), json!({"text": "duplicate"}))
            .await
            .is_err()
    );
    let answer = tools.answer(
        &harness,
        &session,
        question["id"].as_str().unwrap(),
        "C, with details",
    )?;
    assert!(answer.live);
    let result: Value = serde_json::from_str(&task.await??.body())?;
    assert_eq!(result["answer"], "C, with details");
    assert!(tools.pending(&session)?.is_none());

    let cancelled_session = store.create_session("cancel question")?.id;
    let task_tools = tools.clone();
    let call_context = context(&cancelled_session);
    let token = call_context.cancellation.clone();
    let task = tokio::spawn(async move {
        task_tools
            .ask(call_context, json!({"text": "Again?"}))
            .await
    });
    pending(&tools, &cancelled_session).await?;
    token.cancel();
    let result: Value = serde_json::from_str(&task.await??.body())?;
    assert!(result["status"] == "cancelled" && tools.pending(&cancelled_session)?.is_none());

    let root = store.create_session("root")?.id;
    let child = store.fork(&root, "child")?.id;
    let grandchild = store.fork(&child, "grandchild")?.id;
    let wake = Arc::new(WakeCoordinator::default());
    let unattended = Arc::new(QuestionTools::new(store.clone(), wake.clone(), false));
    let before = store.storage_stats()?.transaction_count;
    let res: Value = serde_json::from_str(
        &unattended
            .ask(context(&root), json!({"text": "Unavailable?"}))
            .await?
            .body(),
    )?;
    assert!(
        res["status"] == "no_user_available" && store.storage_stats()?.transaction_count == before
    );
    let utools = unattended.clone();
    let gc_ctx = context(&grandchild);
    let gtask = tokio::spawn(async move { utools.ask(gc_ctx, json!({"text": "Parent?"})).await });
    pending(&unattended, &grandchild).await?;
    assert!(wake.take_reminders(&root, "question:").is_empty());
    let notices = wake.take_reminders(&child, "question:");
    assert!(notices.len() == 1 && notices[0].text.contains("waiting_for_answer"));
    assert!(unattended.cancel(&grandchild)? && gtask.await??.text_has("cancelled"));

    let other = store.create_session("other")?.id;
    let vchild = store.fork(&root, "validation-child")?.id;
    let vq = json!({
        "id": "question-id",
        "status": "pending",
        "text": "Choose?",
        "run_id": "old-run",
        "parent_session_id": root
    });
    store.update_host_state(&vchild, "old-run", KEY, |_| Ok(vq.clone()))?;
    let before = store.storage_stats()?.transaction_count;
    for (p, c, q, text, expected) in [
        (
            &other,
            &vchild,
            "question-id",
            "",
            ChildQuestionAnswerError::NotFound,
        ),
        (
            &root,
            &other,
            "question-id",
            "",
            ChildQuestionAnswerError::NotFound,
        ),
        (
            &root,
            &"missing-child".to_owned(),
            "question-id",
            "",
            ChildQuestionAnswerError::NotFound,
        ),
        (
            &root,
            &vchild,
            "wrong-id",
            "",
            ChildQuestionAnswerError::NotFound,
        ),
        (
            &root,
            &vchild,
            "question-id",
            "  ",
            ChildQuestionAnswerError::Invalid,
        ),
    ] {
        assert_eq!(
            tools.answer_child_as_user(p, c, q, text).await.unwrap_err(),
            expected
        );
    }
    assert!(matches!(
        tools
            .answer_child_as_user(&root, &vchild, "question-id", &"x".repeat(MAX_TEXT + 1))
            .await,
        Err(ChildQuestionAnswerError::Invalid)
    ));
    assert!(
        store.host_state(&vchild, KEY)? == Some(vq)
            && store.storage_stats()?.transaction_count == before
    );
    for status in ["answered", "cancelled"] {
        store.update_host_state(&vchild, "old-run", KEY, |v| {
            let mut v = v.unwrap();
            v["status"] = json!(status);
            Ok(v)
        })?;
        let before = store.storage_stats()?.transaction_count;
        assert!(matches!(
            tools
                .answer_child_as_user(&root, &vchild, "question-id", "")
                .await,
            Err(ChildQuestionAnswerError::Conflict)
        ));
        assert_eq!(store.storage_stats()?.transaction_count, before);
    }
    assert_eq!(answered_by(&json!({"status": "answered"})), "parent");

    let ewake = Arc::new(WakeCoordinator::new(false, Duration::ZERO));
    let etools = Arc::new(QuestionTools::new(store.clone(), ewake.clone(), true));
    let eharness = Arc::new(test_harness(&store));
    etools.set_child_answer_harness(eharness.clone())?;
    etools.set_child_answer_harness(eharness.clone())?;
    for mode in ["parent", "user", "cancelled"] {
        let mchild = store
            .create_session_with_parent(mode, Default::default(), Some(&root))?
            .id;
        let cursor = eharness.last_sequence();
        let ttools = etools.clone();
        let mc = mchild.clone();
        let task = tokio::spawn(async move {
            ttools
                .ask(
                    context(&mc),
                    json!({"text": "Which colour?", "options": ["Red", "Blue"]}),
                )
                .await
        });
        let q = pending(&etools, &mchild).await?;
        assert!(q["asked_at"].as_str().is_some());
        let id = q["id"].as_str().unwrap();
        let asked_events = question_events(&eharness, &root, cursor)?;
        assert_eq!(asked_events.len(), 1);
        let EventKind::HostStateChanged { key, value: asked } = &asked_events[0].kind else {
            unreachable!()
        };
        assert!(
            key == "child_question"
                && asked["status"] == "pending"
                && asked.as_object().unwrap().len() == 8
                && asked_events[0].durable
        );
        match mode {
            "parent" => assert!(
                etools
                    .answer(&eharness, &mchild, id, "Blue with stripes")?
                    .live
            ),
            "user" => {
                etools
                    .answer_child_as_user(&root, &mchild, id, "Blue with stripes")
                    .await?;
            }
            _ => assert!(etools.cancel(&mchild)?),
        }
        let res: Value = serde_json::from_str(&task.await??.body())?;
        let resolved_events = question_events(&eharness, &root, asked_events[0].sequence)?;
        assert_eq!(resolved_events.len(), 1);
        let EventKind::HostStateChanged {
            key,
            value: resolved,
        } = &resolved_events[0].kind
        else {
            unreachable!()
        };
        let expected_status = if mode == "cancelled" {
            "cancelled"
        } else {
            "answered"
        };
        assert_eq!(
            key,
            if mode == "cancelled" {
                "child_question"
            } else {
                "child_question_answer"
            }
        );
        assert!(resolved["status"] == expected_status && res["status"] == expected_status);
        assert!(resolved.get("delivery").is_none() && resolved_events[0].durable);
        assert!(store.host_state(&root, KEY)?.is_none());
        if mode == "user" {
            let notices = ewake.take_reminders(&root, "question:");
            assert!(
                notices.len() == 1
                    && notices[0].kind.starts_with("question_answered_by_user:")
                    && !notices[0].text.contains("waiting_for_answer")
                    && ewake.take_reminders(&root, "question:").is_empty()
            );
            assert!(
                eharness
                    .events_after(0, Some(&mchild), 100)?
                    .iter()
                    .any(|e| matches!(
                        &e.kind,
                        EventKind::HostStateChanged { key, value }
                            if key == "question" && value["answered_by"] == "user"
                    ))
            );
            assert!(matches!(
                etools
                    .answer_child_as_user(&root, &mchild, id, "Blue with stripes")
                    .await,
                Err(ChildQuestionAnswerError::Conflict)
            ));
            assert!(
                etools
                    .answer(&eharness, &mchild, id, "Blue with stripes")
                    .unwrap_err()
                    .to_string()
                    .contains("already answered by the user")
            );
            store.queue_reminder(
                &root,
                bubblepaw_core::InputKind::Steer,
                notices.into_iter().next().unwrap(),
            )?;
            assert!(
                etools.recover_pending()? == 0
                    && ewake.take_reminders(&root, "question:").is_empty()
            );
        } else {
            ewake.take_reminders(&root, "question:");
        }
    }
    eharness.shutdown(Duration::from_secs(2)).await?;
    Ok(())
}

#[tokio::test]
async fn pending_question_survives_reopen_and_preserves_unconsumed_user_answer() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("questions.db");
    let store = Store::open(&path)?;
    let parent = store.create_session("parent")?.id;
    let session = store.fork(&parent, "child")?.id;
    let tools = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
    let before = store.storage_stats()?;
    let task_tools = tools.clone();
    let call_context = context(&session);
    let task = tokio::spawn(async move {
        task_tools
            .ask(call_context, json!({"text": "Durable?"}))
            .await
    });
    let question = pending(&tools, &session).await?;
    let after = store.storage_stats()?;
    assert_eq!(after.transaction_count - before.transaction_count, 1);
    assert!(after.wal_bytes.saturating_sub(before.wal_bytes) < 128 * 1024);
    task.abort();
    let _ = task.await;
    drop(tools);
    drop(store);

    let store = Store::open(&path)?;
    let wake = Arc::new(WakeCoordinator::default());
    let tools = QuestionTools::new(store.clone(), wake.clone(), true);
    assert_eq!(tools.pending(&session)?, Some(question.clone()));
    assert_eq!(tools.recover_pending()?, 1);
    assert_eq!(wake.take_reminders(&parent, "question:").len(), 1);
    let harness = test_harness(&store);
    let qid = question["id"].as_str().unwrap();
    let answer = tools.answer(&harness, &session, qid, "Yes")?;
    assert!(!answer.live && answer.continuation_text().contains("[question answer:"));
    assert!(
        store.host_state(&session, KEY)?.unwrap()["answer"] == "Yes"
            && store.pending_effects(&session)?.is_empty()
    );
    assert!(!tools.answer(&harness, &session, qid, "Yes")?.live);
    assert!(tools.answer(&harness, &session, qid, "Different").is_err());

    let dir_store = Store::open_data_dir(directory.path().join("dir"))?;
    let dparent = dir_store.create_session("parent")?.id;
    let dtools = Arc::new(QuestionTools::new(dir_store.clone(), Arc::default(), true));
    let dharness = Arc::new(test_harness(&dir_store));
    dtools.set_child_answer_harness(dharness.clone())?;
    for mode in ["parent", "cancelled"] {
        let dchild = dir_store
            .create_session_with_parent(mode, Default::default(), Some(&dparent))?
            .id;
        let cursor = dharness.last_sequence();
        let before_ask = dir_store.storage_stats()?;
        let ttools = dtools.clone();
        let dc = dchild.clone();
        let t =
            tokio::spawn(async move { ttools.ask(context(&dc), json!({"text": "Dir?"})).await });
        let dq = pending(&dtools, &dchild).await?;
        let asked_events = question_events(&dharness, &dparent, cursor)?;
        let after_ask = dir_store.storage_stats()?;
        assert!(
            after_ask.chat_transaction_count - before_ask.chat_transaction_count == 1
                && asked_events.len() == 1
        );
        let before_res = dir_store.storage_stats()?;
        if mode == "parent" {
            assert!(
                dtools
                    .answer(&dharness, &dchild, dq["id"].as_str().unwrap(), "Ok")?
                    .live
            );
        } else {
            assert!(dtools.cancel(&dchild)?);
        }
        let _ = t.await??;
        let after_res = dir_store.storage_stats()?;
        let expected_writes = if mode == "cancelled" { 1 } else { 2 };
        assert_eq!(
            after_res.chat_transaction_count - before_res.chat_transaction_count,
            expected_writes
        );
        assert_eq!(question_events(&dharness, &dparent, cursor)?.len(), 2);
        if mode == "parent" {
            let before_retry = dir_store.storage_stats()?.chat_transaction_count;
            dtools.answer(&dharness, &dchild, dq["id"].as_str().unwrap(), "Ok")?;
            assert_eq!(
                dir_store.storage_stats()?.chat_transaction_count,
                before_retry
            );
        }
    }
    dharness.shutdown(Duration::from_secs(2)).await?;

    let mem = Store::in_memory()?;
    let saved_s = mem.create_session("saved answer")?.id;
    let value = json!({
        "id": "unadmitted",
        "status": "answered",
        "text": "Original?",
        "answer": "Keep this",
        "delivery": "continuation",
        "run_id": "lost-run"
    });
    mem.update_host_state(&saved_s, "lost-run", KEY, |_| Ok(value.clone()))?;
    let mtools = QuestionTools::new(mem.clone(), Arc::default(), true);
    assert!(
        mtools
            .ask(context(&saved_s), json!({"text": "Overwrite?"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("still awaits continuation admission")
    );
    assert_eq!(mem.host_state(&saved_s, KEY)?, Some(value));

    let mparent = mem.create_session("parent")?.id;
    let mchild = mem.fork(&mparent, "child")?.id;
    let saved_user = json!({
        "id": "saved-user-answer",
        "status": "answered",
        "text": "Keep?",
        "answer": "Yes",
        "answered_by": "user",
        "delivery": "continuation",
        "run_id": "lost-run",
        "parent_session_id": mparent
    });
    mem.update_host_state(&mchild, "lost-run", KEY, |_| Ok(saved_user.clone()))?;
    let mharness = Arc::new(test_harness(&mem));
    let uans = mtools
        .unconsumed_answer(&mharness, &mchild)?
        .expect("saved user answer remains recoverable");
    assert!(uans.question["answered_by"] == "user" && !uans.live);
    continue_answer(&mharness, &mem, &mchild, &uans, None)?;
    mharness.wait_for_idle(&mchild).await?;
    assert!(mtools.unconsumed_answer(&mharness, &mchild)?.is_none());
    assert_eq!(
        mem.host_state(&mchild, KEY)?.unwrap()["answered_by"],
        "user"
    );
    mharness.shutdown(Duration::from_secs(2)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_and_parent_answers_share_one_atomic_resolution_and_unicode_preview() -> Result<()> {
    let store = Store::in_memory()?;
    let parent = store.create_session("parent")?.id;
    let harness = Arc::new(test_harness(&store));
    let user_tools = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
    let parent_tools = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
    user_tools.set_child_answer_harness(harness.clone())?;
    for index in 0..8 {
        let child = store.fork(&parent, format!("child {index}"))?.id;
        let pending_q = json!({
            "id": "race-question",
            "status": "pending",
            "text": "Choose?",
            "run_id": "lost-run",
            "parent_session_id": parent
        });
        store.update_host_state(&child, "lost-run", KEY, |_| Ok(pending_q.clone()))?;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let user_task = {
            let (tools, parent, child, barrier) = (
                user_tools.clone(),
                parent.clone(),
                child.clone(),
                barrier.clone(),
            );
            tokio::spawn(async move {
                barrier.wait().await;
                tools
                    .answer_child_as_user(&parent, &child, "race-question", "User answer")
                    .await
            })
        };
        let parent_task = {
            let (tools, harness, child) = (parent_tools.clone(), harness.clone(), child.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                tools.answer(&harness, &child, "race-question", "Parent answer")
            })
        };
        let (user_result, parent_result) = (user_task.await?, parent_task.await?);
        assert_ne!(user_result.is_ok(), parent_result.is_ok());
        let saved = store.host_state(&child, KEY)?.unwrap();
        if user_result.is_ok() {
            assert_eq!(saved["answered_by"], "user");
            assert!(
                parent_result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("answered")
            );
            harness.wait_for_idle(&child).await?;
        } else {
            assert!(matches!(
                user_result,
                Err(ChildQuestionAnswerError::Conflict)
            ));
            assert_eq!(saved["answered_by"], "parent");
        }
        assert_eq!(
            harness
                .events_after(0, Some(&child), 100)?
                .iter()
                .filter(|event| matches!(
                    &event.kind,
                    EventKind::HostStateChanged { key, value }
                        if key == KEY && value["status"] == "answered"
                ))
                .count(),
            1
        );
    }

    let uchild = store.fork(&parent, "unicode-child")?.id;
    let question = json!({
        "id": "saved-user-answer",
        "status": "answered",
        "text": "é".repeat(5000),
        "answer": "猫".repeat(5000),
        "answered_by": "user",
        "delivery": "continuation",
        "run_id": "lost-run",
        "parent_session_id": parent
    });
    store.update_host_state(&uchild, "lost-run", KEY, |_| Ok(question))?;
    let wake = Arc::new(WakeCoordinator::default());
    let utools = QuestionTools::new(store.clone(), wake.clone(), true);
    assert_eq!(utools.recover_pending()?, 0);
    let notices = wake.take_reminders(&parent, "question:");
    assert!(
        notices.len() == 1
            && notices[0].text.matches('猫').count() == 4000
            && notices[0].text.matches('é').count() == 4000
            && notices[0].deliveries[0].kind == "question_answered_by_user"
    );
    assert_eq!(
        store.host_state(&parent, "child_question_answer")?.unwrap()["answered_by"],
        "user"
    );
    store.queue_reminder(
        &parent,
        bubblepaw_core::InputKind::Steer,
        notices.into_iter().next().unwrap(),
    )?;
    utools.recover_pending()?;
    assert!(wake.take_reminders(&parent, "question:").is_empty());
    harness.shutdown(Duration::from_secs(2)).await
}
