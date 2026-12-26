use super::*;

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

    // Recovery scans every session in the store. The children above that the
    // user answered still have undelivered parent notices, so isolate the
    // preview and single-delivery scenario from them.
    let store = Store::in_memory()?;
    let parent = store.create_session("parent")?.id;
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
