//! Scripted CodeMode and child-question delivery, without live providers.
use super::common::{
    SyncProvider, append_tool_calls, eventually, insert_interrupted_effect, js_call, js_config,
    make_repl, owner_ctx, ro_profile, sid, text_resp,
};
use anyhow::Result;
use bubblepaw_core::{Harness, MessageOrigin, ModelRequest, Role, Store, ToolRegistry};
use bubblepaw_runner::{
    agents::{AgentRegistry, AgentTools},
    question::{ChildQuestionAnswerError, QuestionTools},
    wake::WakeCoordinator,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_asked_answered_and_recovered_across_restart_without_replaying_unknown_effect()
-> Result<()> {
    let (dir, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let script = Arc::new(SyncProvider(|req: ModelRequest| {
        if req.messages.iter().any(|m| m.tool_call_id.is_some()) {
            return Ok(text_resp("child continued"));
        }
        Ok(js_call(
            "state.kept='same'; const a=await tools.question({text:'Colour?',options:['Red','Blue']}); \
             if(state.kept!=='same') throw Error('lost'); return a;",
        ))
    }));
    let wake = Arc::new(WakeCoordinator::new(false, Duration::from_millis(20)));
    let questions = Arc::new(QuestionTools::new(store.clone(), wake.clone(), true));
    let repl = make_repl(dir.path())?;
    let mut ctools = ToolRegistry::new();
    questions.register(&mut ctools)?;
    repl.register(&mut ctools, &store)?;
    let child_harness = Arc::new(Harness::new(store.clone(), script, ctools, js_config()));
    let prof = ro_profile("read-only", child_harness.clone(), Some(12), None);
    let reg = Arc::new(AgentRegistry::default().with_wake(wake.clone()));
    let agents = Arc::new(
        AgentTools::from_profiles(store.clone(), vec![prof])?
            .with_registry(reg)
            .with_repl(repl.clone()),
    );
    agents.set_questions(questions.clone())?;

    let (parent, other) = (
        store.create_session("parent")?.id,
        store.create_session("other")?.id,
    );
    let ctx = owner_ctx(&parent);
    let receipt = agents.start(&ctx, json!({"task": "Ask"}))?;
    let child = sid(&receipt);
    eventually(Duration::from_secs(5), || {
        questions.pending(child).unwrap().is_some()
    })
    .await;
    let id = questions.pending(child)?.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(matches!(
        questions
            .answer_child_as_user(&other, child, &id, "Blue")
            .await,
        Err(ChildQuestionAnswerError::NotFound)
    ));
    assert!(matches!(
        questions
            .answer_child_as_user(&parent, child, &id, " ")
            .await,
        Err(ChildQuestionAnswerError::Invalid)
    ));
    assert!(
        agents
            .send(
                &owner_ctx(&other),
                json!({"sessionId": child, "question_id": id, "text": "No"})
            )
            .is_err()
    );

    questions
        .answer_child_as_user(&parent, child, &id, "Blue with stripes")
        .await?;
    let late = agents
        .send(
            &ctx,
            json!({"sessionId": child, "question_id": id, "text": "Red"}),
        )
        .unwrap_err();
    assert!(late.to_string().contains("already answered by the user"));
    assert!(matches!(
        questions
            .answer_child_as_user(&parent, child, &id, "Blue")
            .await,
        Err(ChildQuestionAnswerError::Conflict)
    ));
    child_harness.wait_for_idle(child).await?;
    let handle = receipt["handle"].as_str().unwrap();
    let waited =
        tokio::time::timeout(Duration::from_secs(5), agents.wait(&parent, handle, None)).await??;
    assert_eq!(waited["status"], "completed");
    let msgs = store.messages(child)?;
    let neutral: Vec<_> = msgs
        .iter()
        .filter(|m| {
            m.origin == Some(MessageOrigin::Generated) && m.text().contains("question_answer:")
        })
        .collect();
    assert!(
        store.runs(child)?.len() == 1
            && store.host_state(child, "question")?.unwrap()["answered_by"] == "user"
    );
    assert!(
        neutral.len() == 1
            && neutral[0].text().contains("Answer: Blue with stripes")
            && !neutral[0].text().contains("by the user")
    );
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::Tool && m.text().contains("\"answered_by\":\"user\""))
    );

    let preqs = Arc::new(Mutex::new(Vec::new()));
    let seen = preqs.clone();
    let pscript = Arc::new(SyncProvider(move |req| {
        seen.lock().unwrap().push(req);
        Ok(text_resp("continued"))
    }));
    let mut ptools = ToolRegistry::new();
    questions.register(&mut ptools)?;
    let pharness = Arc::new(Harness::new(
        store.clone(),
        pscript,
        ptools,
        Default::default(),
    ));
    let (_reg, _drv) = (wake.register_harness(pharness.clone()), wake.start_driver());
    eventually(Duration::from_secs(5), || {
        store
            .runs(&parent)
            .unwrap()
            .last()
            .is_some_and(|r| r.status == "completed")
    })
    .await;
    {
        let reqs = preqs.lock().unwrap();
        assert!(
            reqs.len() == 1
                && reqs[0].messages.iter().any(|m| {
                    let t = m.text();
                    m.origin == Some(MessageOrigin::Generated)
                        && t.contains("question_answered_by_user:")
                        && t.contains("Answer: Blue with stripes")
                })
        );
    }
    agents.shutdown().await?;
    repl.shutdown().await;
    child_harness.shutdown(Duration::from_secs(2)).await?;
    pharness.shutdown(Duration::from_secs(2)).await?;

    let data = dir.path().join("recovery");
    let (session, chat) = {
        let store = Store::open_data_dir(&data)?;
        let session = store.create_session("interrupted")?.id;
        let calls = vec![
            ("unknown-call", "external_effect", json!({})),
            (
                "old-js",
                "js",
                json!({"code": "return await tools.question({text:'Keep which?'})"}),
            ),
        ];
        append_tool_calls(&store, &[(&session, calls)])?;
        let state = json!({
            "id": "saved-q",
            "status": "pending",
            "text": "Keep which?",
            "options": null,
            "run_id": "interrupted-run",
            "parent_session_id": null
        });
        store.update_host_state(&session, "interrupted-run", "question", |_| Ok(state))?;
        (session.clone(), store.chat_path(&session)?.unwrap())
    };
    insert_interrupted_effect(
        &chat,
        &session,
        "interrupted-run",
        "unknown-call",
        "external_effect",
    )?;

    let rstore = Store::open_data_dir(&data)?;
    assert_eq!(rstore.pending_effects(&session)?[0]["state"], "unknown");
    let rquestions = Arc::new(QuestionTools::new(rstore.clone(), Arc::default(), true));
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let rseen = reqs.clone();
    let provider = Arc::new(SyncProvider(move |req: ModelRequest| {
        assert!(
            req.messages
                .iter()
                .any(|m| m.text().contains("Answer: Keep"))
        );
        assert!(
            req.messages
                .iter()
                .any(|m| m.is_error && m.text().contains("outcome unknown"))
        );
        rseen.lock().unwrap().push(req);
        Ok(text_resp("continued"))
    }));
    let root = Arc::new(Harness::new(
        rstore.clone(),
        provider,
        ToolRegistry::new(),
        js_config(),
    ));
    let ans = rquestions.answer(&root, &session, "saved-q", "Keep")?;
    assert!(!ans.live);
    bubblepaw_runner::question::continue_answer(&root, &rstore, &session, &ans, None)?;
    root.wait_for_idle(&session).await?;
    let retry = rquestions.answer(&root, &session, "saved-q", "Keep")?;
    bubblepaw_runner::question::continue_answer(&root, &rstore, &session, &retry, None)?;
    assert!(reqs.lock().unwrap().len() == 1 && rstore.runs(&session)?.len() == 2);
    assert_eq!(rstore.pending_effects(&session)?[0]["state"], "unknown");
    root.shutdown(Duration::from_secs(2)).await
}
