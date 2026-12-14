//! Scripted CodeMode and child-question delivery, without live providers.
use crate::common::{
    SyncProvider, append_tool_calls, eventually, insert_interrupted_effect, js_call, js_config,
    make_repl, owner_ctx, ro_profile, sid, text_resp,
};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, MessageOrigin, ModelRequest, ModelResponse,
    Provider, Role, RunOptions, Store, StreamCallback, ToolRegistry,
};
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

#[tokio::test]
async fn recovered_answer_is_accepted_once_without_replaying_unknown_effect() -> Result<()> {
    let dir = tempfile::tempdir()?;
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
        let state = json!({"id":"saved-q","status":"pending","text":"Keep which?","options":null,"run_id":"interrupted-run","parent_session_id":null});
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

    let store = Store::open_data_dir(&data)?;
    assert_eq!(store.pending_effects(&session)?[0]["state"], "unknown");
    let questions = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let seen = reqs.clone();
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
        seen.lock().unwrap().push(req);
        Ok(text_resp("continued"))
    }));
    let root = Arc::new(Harness::new(
        store.clone(),
        provider,
        ToolRegistry::new(),
        js_config(),
    ));
    let ans = questions.answer(&root, &session, "saved-q", "Keep")?;
    assert!(!ans.live);
    bubblepaw_runner::question::continue_answer(&root, &store, &session, &ans, None)?;
    root.wait_for_idle(&session).await?;
    let retry = questions.answer(&root, &session, "saved-q", "Keep")?;
    bubblepaw_runner::question::continue_answer(&root, &store, &session, &retry, None)?;
    assert!(reqs.lock().unwrap().len() == 1 && store.runs(&session)?.len() == 2);
    assert_eq!(store.pending_effects(&session)?[0]["state"], "unknown");
    root.shutdown(Duration::from_secs(2)).await
}

struct LiveAnswerProbe(tokio::sync::Notify, tokio::sync::Notify);
#[async_trait]
impl Provider for LiveAnswerProbe {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        if !req.messages.iter().any(|m| m.tool_call_id.is_some()) {
            return Ok(js_call("return await tools.question({text:'Keep which?'})"));
        }
        self.0.notify_one();
        self.1.notified().await;
        Ok(text_resp("answer consumed"))
    }
}

#[tokio::test]
async fn live_answer_notice_survives_pruned_run_metadata_without_reinjection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("live-answer");
    let (session, chat, run_id, marker) = {
        let store = Store::open_data_dir(&data)?;
        let session = store.create_session("live answer")?.id;
        let questions = Arc::new(QuestionTools::new(store.clone(), Arc::default(), true));
        let repl = make_repl(dir.path())?;
        let provider = Arc::new(LiveAnswerProbe(Default::default(), Default::default()));
        let mut tools = ToolRegistry::new();
        questions.register(&mut tools)?;
        repl.register(&mut tools, &store)?;
        let root = Arc::new(Harness::new(
            store.clone(),
            provider.clone(),
            tools,
            js_config(),
        ));
        let run = root.start(&session, "Ask", RunOptions::default())?;
        eventually(Duration::from_secs(3), || {
            questions.pending(&session).unwrap().is_some()
        })
        .await;
        let qid = questions.pending(&session)?.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(questions.answer(&root, &session, &qid, "Keep")?.live);
        assert_eq!(
            store.host_state(&session, "question")?.unwrap()["status"],
            "answered"
        );
        tokio::time::timeout(Duration::from_secs(3), provider.0.notified()).await?;
        let marker = format!("<harness kind=\"question_answer:{qid}\">");
        provider.1.notify_one();
        root.wait_for_idle(&session).await?;
        assert_eq!(
            store
                .messages(&session)?
                .iter()
                .filter(|m| m.text().contains(&marker))
                .count(),
            1
        );
        root.shutdown(Duration::from_secs(2)).await?;
        repl.shutdown().await;
        (
            session.clone(),
            store.chat_path(&session)?.unwrap(),
            run.id,
            marker,
        )
    };
    rusqlite::Connection::open(&chat)?.execute("DELETE FROM runs WHERE id=?1", [&run_id])?;
    let store = Store::open_data_dir(&data)?;
    let mut tools = ToolRegistry::new();
    Arc::new(QuestionTools::new(store.clone(), Arc::default(), true)).register(&mut tools)?;
    let before = store.storage_stats()?.transaction_count;
    assert!(
        tools
            .get_host("question")
            .unwrap()
            .take_reminders(&session)
            .is_empty()
    );
    assert_eq!(store.storage_stats()?.transaction_count, before);
    let root = Arc::new(Harness::new(
        store.clone(),
        Arc::new(SyncProvider(|_| Ok(text_resp("continued")))),
        tools,
        HarnessConfig::default(),
    ));
    root.start(&session, "Next turn", RunOptions::default())?;
    root.wait_for_idle(&session).await?;
    assert_eq!(
        store
            .messages(&session)?
            .iter()
            .filter(|m| m.text().contains(&marker))
            .count(),
        1
    );
    root.shutdown(Duration::from_secs(2)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_answer_resumes_child_neutrally_and_rejects_late_parent_answer() -> Result<()> {
    let (dir, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let script = Arc::new(SyncProvider(|req: ModelRequest| {
        if req.messages.iter().any(|m| m.tool_call_id.is_some()) {
            return Ok(text_resp("child continued"));
        }
        Ok(js_call(
            "state.kept='same'; const a=await tools.question({text:'Colour?',options:['Red','Blue']}); if(state.kept!=='same') throw Error('lost'); return a;",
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
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), agents.wait(&parent, handle, None)).await??["status"],
        "completed"
    );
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
    pharness.shutdown(Duration::from_secs(2)).await
}
