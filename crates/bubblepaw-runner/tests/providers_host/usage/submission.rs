use super::*;

#[tokio::test]
async fn two_requests_in_one_run_keep_only_the_last_request_for_context_fill() -> Result<()> {
    let store = Store::in_memory()?;
    let sid = store.create_session("submission after reminder")?.id;
    let provider = Arc::new(Outcomes(Mutex::new(VecDeque::from([
        Ok(ModelResponse {
            text: "invalid JSON".into(),
            usage: Some(tokens(100)),
            ..Default::default()
        }),
        Ok(ModelResponse {
            tool_calls: vec![bubblepaw_core::ToolCall {
                id: "answer-submitted".into(),
                name: "submit_result".into(),
                arguments: serde_json::json!({"answer":"yes"}),
            }],
            usage: Some(tokens(200)),
            ..Default::default()
        }),
    ]))));
    let run = ctx_harness(&store, "local/model", provider, true)
        .prompt(&sid, "answer", schema_options()?)
        .await?;
    assert_eq!(run.status, "completed");
    let report = session_usage(&store, &sid, &UsageSettings::default())?;
    assert!(
        report.context.last_request_input_tokens == Some(200)
            && report.own.tokens.input_tokens == 300
            && report.own.recorded_entries == 1
    );
    Ok(())
}

#[tokio::test]
async fn cached_window_summary_archive_and_observation_overhead() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = dir.path().join("models_cache.json");
    std::fs::write(
        &cache,
        r#"{"models":[{"slug":"model","context_window":120000}]}"#,
    )?;
    let store = Store::open_data_dir(dir.path().join("data"))?;
    let sid = store.create_session("cached")?.id;
    metered(&store, 100, "codex/model", true)
        .prompt(&sid, "hi", RunOptions::default())
        .await?;
    let set = UsageSettings {
        codex_models_cache: Some(cache),
        ..Default::default()
    };
    let rep = session_usage(&store, &sid, &set)?;
    assert!(
        rep.context.window_tokens == Some(120_000)
            && rep.context.compaction_trigger_tokens == 104_000
            && rep.own.estimated_cost_usd.is_none()
    );

    let sum = store.create_session("summary")?.id;
    metered(&store, 100, "main/model", true)
        .prompt(&sum, "orig", RunOptions::default())
        .await?;
    let orig = store.messages(&sum)?;
    store.save_context_checkpoint(&bubblepaw_core::ContextCheckpoint {
        id: "fixture-summary".into(),
        session_id: sum.clone(),
        through_message_id: orig.last().unwrap().id.clone(),
        model: "helper/model".into(),
        summary: "retained".into(),
        files_touched: Vec::new(),
        created_at: chrono::Utc::now().to_rfc3339(),
        usage: Some(tokens(60)),
    })?;
    let sr = session_usage(&store, &sum, &UsageSettings::default())?;
    assert!(
        sr.own.tokens.input_tokens == 160
            && sr.own.recorded_entries == 2
            && sr.total.tokens.output_tokens == 20
    );
    assert!(
        store.archive_chat(&sum)?
            && session_usage(&store, &sum, &UsageSettings::default()).is_err()
    );
    assert!(store.active_session_metadata(&sum)?.is_none());

    async fn measure(observe: bool) -> Result<u64> {
        let d = tempfile::tempdir()?;
        let st = Store::open_data_dir(d.path())?;
        let s = st.create_session("m")?.id;
        let h = metered(&st, 100, "local/model", observe);
        let b = st.storage_stats()?.transaction_count;
        for _ in 0..2 {
            h.prompt(&s, "x", RunOptions::default()).await?;
        }
        let state = st.host_state(&s, "usage.last_request")?;
        assert!(if observe {
            serde_json::to_vec(&state)?.len() < 256
        } else {
            state.is_none()
        });
        Ok(st.storage_stats()?.transaction_count - b)
    }
    assert_eq!(measure(true).await? - measure(false).await?, 2);
    Ok(())
}
