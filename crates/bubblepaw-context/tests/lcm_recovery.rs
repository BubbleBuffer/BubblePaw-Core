mod common;

use anyhow::Result;
use bubblepaw_ai::ModelResponse;
use bubblepaw_context::lcm::EpisodeSummaryInput;
use bubblepaw_context::lcm_context::{LcmContext, prepare_main};
use bubblepaw_core::{
    ContextEventKind, ContextPreparation, ContextTrigger, Harness, HarnessConfig, Store,
    ToolRegistry,
};
use common::{
    MockProvider, RecordingModels, ScriptOutcome, assistant_msg, config_with, main_request,
    user_msg,
};
use std::sync::Arc;

#[tokio::test]
async fn failed_summary_lets_fitting_turn_continue_and_suppresses_same_turn_retries() -> Result<()>
{
    let store = Store::in_memory()?;
    let session = store.create_session("failure continuation")?;
    let provider = MockProvider::new(Some(20_000), false);
    let models = RecordingModels::with_outcomes([
        ScriptOutcome::FatalError("upstream timeout"),
        ScriptOutcome::FatalError("second timeout on new turn"),
    ]);
    let ctx = LcmContext::new(
        store.clone(),
        provider.clone(),
        models.clone(),
        config_with(300, Some(20_000), EpisodeSummaryInput::Episode),
        None,
    )?;

    let big = "detail ".repeat(220);
    let turn1 = vec![
        user_msg(&session.id, "u1", "first request"),
        assistant_msg(&session.id, "a1", &big),
        assistant_msg(&session.id, "a2", &big),
    ];
    store.append_batch(&turn1)?;

    let first = prepare_main(
        &ctx,
        provider.clone(),
        &session.id,
        main_request(&session.id, turn1.clone()),
    )
    .await?
    .1;
    assert!(
        first
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("upstream timeout"))
    );
    assert_eq!(first.request.messages.len(), 3);
    assert_eq!(models.span_calls(), 1);
    ctx.validate_prepared_request(&session.id, &first.request, provider.clone())?;

    // Same user turn + short growth still fitting window: suppressed without another summary call.
    let a3 = assistant_msg(&session.id, "a3", "short follow-up");
    store.append_batch(std::slice::from_ref(&a3))?;
    let mut turn1_more = turn1;
    turn1_more.push(a3);
    let second = prepare_main(
        &ctx,
        provider.clone(),
        &session.id,
        main_request(&session.id, turn1_more),
    )
    .await?
    .1;
    assert!(second.notice.is_none());
    assert_eq!(models.span_calls(), 1);

    // New typed user turn clears suppression and retries once.
    let u2 = user_msg(&session.id, "u2", "brand new user turn");
    store.append_batch(std::slice::from_ref(&u2))?;
    let third = prepare_main(
        &ctx,
        provider,
        &session.id,
        main_request(&session.id, store.messages(&session.id)?),
    )
    .await?
    .1;
    assert!(third.notice.is_some());
    assert_eq!(models.span_calls(), 2);

    // Exceeding `context_window - output_reserve_tokens` propagates failure.
    let overflow_session = store.create_session("hard overflow")?;
    let small_window_ctx = LcmContext::new(
        store.clone(),
        MockProvider::new(Some(1_300), false),
        RecordingModels::with_outcomes([ScriptOutcome::FatalError("cannot summarize")]),
        config_with(200, Some(1_300), EpisodeSummaryInput::Episode),
        None,
    )?;
    let huge = vec![
        user_msg(&overflow_session.id, "ou1", "over window"),
        assistant_msg(&overflow_session.id, "oa1", &"huge ".repeat(500)),
    ];
    store.append_batch(&huge)?;
    let err = prepare_main(
        &small_window_ctx,
        MockProvider::new(Some(1_300), false),
        &overflow_session.id,
        main_request(&overflow_session.id, huge),
    )
    .await;
    assert!(err.is_err());
    Ok(())
}

#[tokio::test]
async fn fork_overflow_shrinks_once_then_falls_back_under_auto_and_errors_under_fork() -> Result<()>
{
    let store = Store::in_memory()?;
    let provider = MockProvider::new(Some(100_000), true);
    let s1 = store.create_session("shrink succeeds")?;
    // The fork from the end of the chat goes first, then the one at the cut.
    let models1 = RecordingModels::with_outcomes([
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::Ok("Shrunk Fork"),
    ]);
    let ctx1 = LcmContext::new(
        store.clone(),
        provider.clone(),
        models1.clone(),
        config_with(6_500, Some(100_000), EpisodeSummaryInput::Auto),
        None,
    )?;
    let chunk = "word ".repeat(440);
    let msgs1 = vec![
        user_msg(&s1.id, "m0", "task"),
        assistant_msg(&s1.id, "m1", &chunk),
        assistant_msg(&s1.id, "m2", &chunk),
        assistant_msg(&s1.id, "m3", &chunk),
        assistant_msg(&s1.id, "m4", &chunk),
        assistant_msg(&s1.id, "m5", &chunk),
        assistant_msg(&s1.id, "m6", &chunk),
        assistant_msg(&s1.id, "m7", &chunk),
        assistant_msg(&s1.id, "m8", &chunk),
        assistant_msg(&s1.id, "m9", &chunk),
        assistant_msg(&s1.id, "m10", &chunk),
        assistant_msg(&s1.id, "m11", &chunk),
        assistant_msg(&s1.id, "m12", &chunk),
        assistant_msg(&s1.id, "m13", &chunk),
        assistant_msg(&s1.id, "m14", &chunk),
        assistant_msg(&s1.id, "m15", &chunk),
        assistant_msg(&s1.id, "m16", &chunk),
        assistant_msg(&s1.id, "m17", &chunk),
        assistant_msg(&s1.id, "m18", &chunk),
        assistant_msg(&s1.id, "m19", &chunk),
        assistant_msg(&s1.id, "m20", &chunk),
        user_msg(&s1.id, "m21", "recent tail"),
    ];
    store.append_batch(&msgs1)?;
    let captured_req = main_request(&s1.id, msgs1);
    ctx1.observe_request(&s1.id, &captured_req, provider.clone());
    ctx1.observe_response(&s1.id, &ModelResponse::default());
    let prepared1 = prepare_main(&ctx1, provider.clone(), &s1.id, captured_req)
        .await?
        .1;
    assert_eq!(models1.fork_calls(), 3);
    assert_eq!(models1.span_calls(), 0);
    assert!(prepared1.request.messages[0].text().contains("Shrunk Fork"));
    let eps1 = store.context_episodes(&s1.id)?;
    assert_eq!(eps1.len(), 1);
    assert_eq!(eps1[0].last_message_id, "m9");

    // Case B: all fork attempts overflow under Auto -> falls back to span-only summary.
    let s2 = store.create_session("auto fallback")?;
    let models2 = RecordingModels::with_outcomes([
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::Ok("Span Fallback"),
    ]);
    let ctx2 = LcmContext::new(
        store.clone(),
        provider.clone(),
        models2.clone(),
        config_with(6_500, Some(100_000), EpisodeSummaryInput::Auto),
        None,
    )?;
    let msgs2 = vec![
        user_msg(&s2.id, "b0", "task 2"),
        assistant_msg(&s2.id, "b1", &chunk),
        assistant_msg(&s2.id, "b2", &chunk),
        assistant_msg(&s2.id, "b3", &chunk),
        assistant_msg(&s2.id, "b4", &chunk),
        assistant_msg(&s2.id, "b5", &chunk),
        assistant_msg(&s2.id, "b6", &chunk),
        assistant_msg(&s2.id, "b7", &chunk),
        assistant_msg(&s2.id, "b8", &chunk),
        assistant_msg(&s2.id, "b9", &chunk),
        assistant_msg(&s2.id, "b10", &chunk),
        assistant_msg(&s2.id, "b11", &chunk),
        assistant_msg(&s2.id, "b12", &chunk),
        assistant_msg(&s2.id, "b13", &chunk),
        assistant_msg(&s2.id, "b14", &chunk),
        assistant_msg(&s2.id, "b15", &chunk),
        assistant_msg(&s2.id, "b16", &chunk),
        assistant_msg(&s2.id, "b17", &chunk),
        assistant_msg(&s2.id, "b18", &chunk),
        assistant_msg(&s2.id, "b19", &chunk),
        assistant_msg(&s2.id, "b20", &chunk),
        user_msg(&s2.id, "b21", "tail 2"),
    ];
    store.append_batch(&msgs2)?;
    let req2 = main_request(&s2.id, msgs2);
    ctx2.observe_request(&s2.id, &req2, provider.clone());
    ctx2.observe_response(&s2.id, &ModelResponse::default());
    let prepared2 = prepare_main(&ctx2, provider.clone(), &s2.id, req2).await?.1;
    assert_eq!(models2.fork_calls(), 3);
    assert_eq!(models2.span_calls(), 1);
    assert!(
        prepared2.request.messages[0]
            .text()
            .contains("Span Fallback")
    );

    // Case C: explicit Fork does NOT fall back to span-only when all fork attempts overflow.
    let s3 = store.create_session("explicit fork error")?;
    let models3 = RecordingModels::with_outcomes([
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::ForkImpossible,
        ScriptOutcome::Ok("Must Not Run"),
    ]);
    let ctx3 = LcmContext::new(
        store.clone(),
        provider.clone(),
        models3.clone(),
        config_with(6_500, Some(100_000), EpisodeSummaryInput::Fork),
        None,
    )?;
    let msgs3 = vec![
        user_msg(&s3.id, "f0", "task 3"),
        assistant_msg(&s3.id, "f1", &chunk),
        assistant_msg(&s3.id, "f2", &chunk),
        assistant_msg(&s3.id, "f3", &chunk),
        assistant_msg(&s3.id, "f4", &chunk),
        assistant_msg(&s3.id, "f5", &chunk),
        assistant_msg(&s3.id, "f6", &chunk),
        assistant_msg(&s3.id, "f7", &chunk),
        assistant_msg(&s3.id, "f8", &chunk),
        assistant_msg(&s3.id, "f9", &chunk),
        assistant_msg(&s3.id, "f10", &chunk),
        assistant_msg(&s3.id, "f11", &chunk),
        assistant_msg(&s3.id, "f12", &chunk),
        assistant_msg(&s3.id, "f13", &chunk),
        assistant_msg(&s3.id, "f14", &chunk),
        assistant_msg(&s3.id, "f15", &chunk),
        assistant_msg(&s3.id, "f16", &chunk),
        assistant_msg(&s3.id, "f17", &chunk),
        assistant_msg(&s3.id, "f18", &chunk),
        assistant_msg(&s3.id, "f19", &chunk),
        assistant_msg(&s3.id, "f20", &chunk),
        user_msg(&s3.id, "f21", "tail 3"),
    ];
    store.append_batch(&msgs3)?;
    let req3 = main_request(&s3.id, msgs3);
    ctx3.observe_request(&s3.id, &req3, provider.clone());
    ctx3.observe_response(&s3.id, &ModelResponse::default());
    let continued = prepare_main(&ctx3, provider, &s3.id, req3).await?.1;
    assert!(continued.notice.is_some());
    assert!(store.context_episodes(&s3.id)?.is_empty());
    assert_eq!(models3.fork_calls(), 3);
    assert_eq!(models3.span_calls(), 0);
    Ok(())
}

#[tokio::test]
async fn a_failed_fork_falls_back_once_under_auto_and_never_under_fork() -> Result<()> {
    for (input, span_calls) in [
        (EpisodeSummaryInput::Auto, 1),
        (EpisodeSummaryInput::Fork, 0),
    ] {
        let store = Store::in_memory()?;
        let provider = MockProvider::new(Some(100_000), true);
        let session = store.create_session("failed fork")?.id;
        let models = RecordingModels::with_outcomes([
            ScriptOutcome::FatalError("summary_fork: tool_call_returned"),
            ScriptOutcome::Ok("Span Fallback"),
        ]);
        let ctx = LcmContext::new(
            store.clone(),
            provider.clone(),
            models.clone(),
            config_with(6_500, Some(100_000), input),
            None,
        )?;
        let chunk = "word ".repeat(440);
        let mut messages = vec![user_msg(&session, "m0", "task")];
        messages.extend((1..=20).map(|i| assistant_msg(&session, &format!("m{i}"), &chunk)));
        messages.push(user_msg(&session, "m21", "recent tail"));
        store.append_batch(&messages)?;
        let request = main_request(&session, messages);
        ctx.observe_request(&session, &request, provider.clone());
        ctx.observe_response(&session, &ModelResponse::default());
        prepare_main(&ctx, provider, &session, request).await?;
        assert_eq!((models.fork_calls(), models.span_calls()), (1, span_calls));
        assert_eq!(store.context_episodes(&session)?.len(), span_calls);
    }
    Ok(())
}

#[tokio::test]
async fn manual_compact_works_via_harness_compact_session() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("manual compact")?;
    let provider = MockProvider::new(Some(100_000), false);
    let models = RecordingModels::with_outcomes([ScriptOutcome::Ok("Manual Snapshot")]);
    let lcm = LcmContext::new(
        store.clone(),
        provider.clone(),
        models.clone(),
        config_with(50_000, Some(100_000), EpisodeSummaryInput::Episode),
        None,
    )?;
    let harness = Harness::new(
        store.clone(),
        provider,
        ToolRegistry::new(),
        HarnessConfig {
            context: Arc::new(lcm),
            ..Default::default()
        },
    );
    store.append_batch(&[
        user_msg(&session.id, "u1", "first task"),
        assistant_msg(&session.id, "a1", "first result"),
        user_msg(&session.id, "u2", "current request stays raw"),
    ])?;

    let notice = harness
        .compact_session(&session.id, Some("keep API contract"))
        .await?;
    assert!(notice.is_some());
    assert_eq!(models.span_calls(), 1);
    assert_eq!(
        models.span_inputs.lock().unwrap()[0].focus.as_deref(),
        Some("keep API contract")
    );
    assert!(store.context_view(&session.id)?.is_some());
    let events = store.context_events(&session.id)?;
    assert!(
        events
            .iter()
            .any(|e| e.kind == ContextEventKind::EpisodeWritten
                && e.trigger == ContextTrigger::Manual)
    );
    assert!(
        events
            .iter()
            .any(|e| e.kind == ContextEventKind::Applied && e.trigger == ContextTrigger::Manual)
    );
    Ok(())
}

#[tokio::test]
async fn long_user_message_keeps_middle_at_large_window_regardless_of_output_reserve() -> Result<()>
{
    let store = Store::in_memory()?;
    let session = store.create_session("long request")?;
    let provider = MockProvider::new(Some(200_000), false);
    let models = RecordingModels::with_outcomes([ScriptOutcome::Ok("Long Span")]);
    let config = config_with(60_000, Some(200_000), EpisodeSummaryInput::Episode);
    let ctx = LcmContext::new(store.clone(), provider.clone(), models, config, None)?;
    let filler = "alpha ".repeat(1_500);
    let request_text = format!("BEGIN {filler}MIDDLE_MARKER{filler}END");
    let msgs = vec![
        user_msg(&session.id, "u1", &request_text),
        assistant_msg(&session.id, "a1", &"beta ".repeat(62_000)),
        assistant_msg(&session.id, "a2", &"gamma ".repeat(500)),
    ];
    store.append_batch(&msgs)?;
    let request = main_request(&session.id, msgs);
    let first = prepare_main(&ctx, provider.clone(), &session.id, request)
        .await?
        .1;
    let text = first.request.messages[0].text().into_owned();
    assert!(text.contains(&request_text));
    assert!(text.contains("): Long Span"));
    let mut second = main_request(&session.id, store.messages(&session.id)?);
    second.max_output_tokens = Some(1_500);
    let again = prepare_main(&ctx, provider, &session.id, second).await?.1;
    assert_eq!(again.request.messages[0].text().into_owned(), text);
    Ok(())
}
