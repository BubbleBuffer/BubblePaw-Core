mod common;

use anyhow::Result;
use bubblepaw_ai::{MessageOrigin, Role};
use bubblepaw_context::context_reads::{structure, view};
use bubblepaw_context::lcm::{
    EpisodeSummaryInput, LcmSpan, complete_prefix_end, extract_verbatim_users, plan_cut,
    plan_cut_squeezed, render_lcm_message, render_span_body, summary_target_tokens,
};
use bubblepaw_context::lcm_context::{LcmContext, prepare_main};
use bubblepaw_context::lcm_tokens::text_tokens;
use bubblepaw_core::{ContextEventKind, ContextView, Store};
use common::{
    MockProvider, RecordingModels, ScriptOutcome, assistant_msg, child_task_msg, config_with,
    generated_user_msg, main_request, tool_call_msg, tool_result_msg, user_msg,
};

#[test]
fn cut_lands_at_complete_tool_boundary_keeps_tail_and_scales_target() {
    let s = "s-cut";
    let history = vec![
        user_msg(s, "m0", "start"),
        tool_call_msg(s, "m1", &[("c1", "read"), ("c2", "search")]),
        tool_result_msg(s, "m2", "c1", "first"),
        tool_result_msg(s, "m3", "c2", "second"),
        assistant_msg(s, "m4", "finished batch"),
        user_msg(s, "m5", "next turn"),
    ];
    let boundary_cases = [(0, 0), (1, 1), (2, 1), (3, 1), (4, 4), (6, 6)];
    for (limit, expected) in boundary_cases {
        assert_eq!(
            complete_prefix_end(&history, limit),
            expected,
            "limit={limit}"
        );
    }

    let counts = [400, 400, 100, 100, 150, 100];
    let cut_cases = [
        (0, 200, 1_000, false, Some(4)),
        (0, 200, 240, false, Some(5)),
        (4, 200, 1_000, false, Some(6)),
        (6, 200, 1_000, false, None),
    ];
    for (prev_end, raw_tail, threshold, manual, expected) in cut_cases {
        assert_eq!(
            plan_cut(&history, &counts, prev_end, raw_tail, threshold, manual),
            expected,
            "prev_end={prev_end}, threshold={threshold}, manual={manual}"
        );
    }

    // Pressure moves the cut past whatever straddles the tail budget, whole tool
    // groups included, so the raw tail fits; a tail within budget is kept.
    let squeezed_cases = [
        ([400, 400, 100, 100, 150, 100], Some(4)),
        ([400, 400, 100, 100, 2_000, 100], Some(5)),
        ([50, 50, 3_000, 3_000, 10, 10], Some(4)),
    ];
    for (counts, expected) in squeezed_cases {
        assert_eq!(
            plan_cut_squeezed(&history, &counts, 0, 200, 1_000),
            expected,
            "{counts:?}"
        );
    }

    let scale_cases = [
        (20_000, 0, 1_500),
        (100_000, 0, 2_500),
        (320_000, 0, 5_000),
        (100_000, 777, 777),
    ];
    for (span_tokens, configured, expected) in scale_cases {
        assert_eq!(summary_target_tokens(span_tokens, configured), expected);
    }
}

#[tokio::test]
async fn second_compaction_keeps_earlier_span_byte_identical_and_emits_one_lcm_user_message()
-> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("two compactions")?;
    let provider = MockProvider::new(Some(100_000), false);
    let models = RecordingModels::with_outcomes([
        ScriptOutcome::Ok("First Span"),
        ScriptOutcome::Ok("Second Span"),
    ]);
    let config = config_with(600, Some(100_000), EpisodeSummaryInput::Episode);
    let ctx = LcmContext::new(store.clone(), provider.clone(), models, config, None)?;

    let big = "alpha ".repeat(220);
    let m0 = user_msg(&session.id, "u1", "build phase one");
    let m1 = assistant_msg(&session.id, "a1", &big);
    let m2 = assistant_msg(&session.id, "a2", &big);
    let m3 = assistant_msg(&session.id, "a3", &big);
    let m4 = user_msg(&session.id, "u2", "keep this in tail 1");
    store.append_batch(&[m0.clone(), m1.clone(), m2.clone(), m3.clone(), m4.clone()])?;

    let p1 = prepare_main(
        &ctx,
        provider.clone(),
        &session.id,
        main_request(&session.id, vec![m0, m1, m2, m3, m4]),
    )
    .await?
    .1;
    assert_eq!(p1.request.messages[0].role, Role::User);
    assert_eq!(
        p1.request.messages[0].origin,
        Some(MessageOrigin::Generated)
    );
    let text1 = p1.request.messages[0].text().into_owned();
    assert!(text1.starts_with("<harness kind=\"lcm_memory\">\n## Summary 1 ("));
    let span1_slice = text1
        .split("\n\nContinue from this memory.")
        .next()
        .expect("span 1 block before instruction");

    let m5 = assistant_msg(&session.id, "a4", &big);
    let m6 = assistant_msg(&session.id, "a5", &big);
    let m7 = user_msg(&session.id, "u3", "tail turn 2");
    store.append_batch(&[m5, m6, m7])?;
    let full = store.messages(&session.id)?;

    let p2 = prepare_main(&ctx, provider, &session.id, main_request(&session.id, full))
        .await?
        .1;
    let lcm_messages: Vec<_> = p2
        .request
        .messages
        .iter()
        .filter(|m| m.text().contains("<harness kind=\"lcm_memory\">"))
        .collect();
    assert_eq!(lcm_messages.len(), 1);
    assert_eq!(lcm_messages[0].role, Role::User);
    assert_eq!(lcm_messages[0].origin, Some(MessageOrigin::Generated));

    let text2 = lcm_messages[0].text().into_owned();
    assert!(text2.contains("## Summary 1 ("));
    assert!(text2.contains("## Summary 2 ("));
    let second_start = text2.find("\n\n## Summary 2 (").unwrap();
    assert_eq!(
        &text2["<harness kind=\"lcm_memory\">\n".len()..second_start],
        span1_slice
            .strip_prefix("<harness kind=\"lcm_memory\">\n")
            .unwrap(),
        "earlier span must stay byte-identical across subsequent compactions"
    );

    let events = store.context_events(&session.id)?;
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == ContextEventKind::EpisodeWritten)
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == ContextEventKind::Applied)
            .count(),
        2
    );
    Ok(())
}

#[test]
fn verbatim_user_and_child_task_messages_are_preserved_with_caps() {
    let s = "s-verb";
    let huge_user = "word ".repeat(3_200);
    let msgs = vec![
        user_msg(s, "u-small", "exact user instruction"),
        child_task_msg(s, "c-task", "delegated child instruction"),
        generated_user_msg(s, "g-ignore", "harness scaffolding should stay out"),
        assistant_msg(s, "a-ignore", "assistant prose should stay out"),
        user_msg(s, "u-huge", &huge_user),
        user_msg(s, "u-huge2", &huge_user),
        user_msg(
            s,
            "u-over-span-cap",
            "the newest instruction always survives",
        ),
    ];
    let (per_message, per_span) =
        config_with(31_000, Some(32_000), EpisodeSummaryInput::Episode).user_message_limits();
    let extracted = extract_verbatim_users(&msgs, per_message, per_span);
    // The span cap is spent newest-first; kept entries stay chronological.
    let ids: Vec<_> = extracted.entries.iter().map(|e| e.0.as_str()).collect();
    assert!(
        ids.ends_with(&["u-huge", "u-huge2", "u-over-span-cap"]),
        "{ids:?}"
    );
    assert!(
        !ids.contains(&"u-small") && extracted.omitted >= 1,
        "{ids:?}"
    );
    assert_eq!(ids.len() + extracted.omitted, 5);
    assert_eq!(
        extracted.entries.last().unwrap().1,
        "the newest instruction always survives"
    );
    let huge2 = &extracted.entries[extracted.entries.len() - 2].1;
    assert!(text_tokens(huge2) <= per_message + 32);
    assert!(huge2.contains("clipped"));
    assert!(
        extracted
            .entries
            .iter()
            .map(|e| text_tokens(&e.1))
            .sum::<usize>()
            <= per_span + 64
    );

    let tight = extract_verbatim_users(&msgs, 20, 30);
    assert!(tight.omitted >= 1);
    let body = render_span_body(&tight, "# Title\nState.\nOpen: none");
    assert!(body.contains("### User messages (verbatim)"));
    assert!(body.contains("more user message(s) omitted at span cap; retrieve via history_read"));
    let (rendered, ends) = render_lcm_message(
        &[LcmSpan {
            ordinal: 1,
            first_message_id: "u-small".into(),
            last_message_id: "u-over-span-cap".into(),
            body,
        }],
        true,
    );
    assert_eq!(ends.len(), 1);
    assert!(rendered.contains("history_read"));
}

#[tokio::test]
async fn raw_history_remains_readable_for_covered_range() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("raw readable")?;
    let provider = MockProvider::new(Some(100_000), false);
    let models = RecordingModels::with_outcomes([ScriptOutcome::Ok("Covered")]);
    let ctx = LcmContext::new(
        store.clone(),
        provider.clone(),
        models,
        config_with(500, Some(100_000), EpisodeSummaryInput::Episode),
        None,
    )?;

    let body = "evidence ".repeat(280);
    let msgs = vec![
        user_msg(&session.id, "m0", "investigate auth"),
        assistant_msg(&session.id, "m1", &body),
        assistant_msg(&session.id, "m2", &body),
        user_msg(&session.id, "m3", "follow-up tail"),
    ];
    store.append_batch(&msgs)?;
    prepare_main(
        &ctx,
        provider,
        &session.id,
        main_request(&session.id, msgs.clone()),
    )
    .await?;

    let stored = store.messages(&session.id)?;
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[1].text(), msgs[1].text());
    let range_rows = store.messages_range(&session.id, 1, 2, 10)?;
    assert_eq!(range_rows.len(), 2);
    assert_eq!(range_rows[1].1.id, "m1");
    assert_eq!(range_rows[1].1.text(), msgs[1].text());
    assert!(view(&store, &session.id)?.is_some());
    assert_eq!(structure(&store, &session.id)?.episodes.len(), 1);
    Ok(())
}

#[tokio::test]
async fn old_chat_with_episodes_and_chapters_opens_continues_and_compacts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-two-level.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("legacy two-level chat")?;
    let big = "alpha ".repeat(220);
    let initial = vec![
        user_msg(&session.id, "u1", "phase one"),
        assistant_msg(&session.id, "a1", &big),
        user_msg(&session.id, "u2", "phase two"),
        assistant_msg(&session.id, "a2", &big),
        user_msg(&session.id, "u3", "recent tail before reopen"),
    ];
    store.append_batch(&initial)?;

    // Seed schema-17 legacy two-level rows directly in SQLite: one closed subject
    // chapter, one open chapter, two episodes, and an old view stopping at ep1.
    let chat_db = store.chat_path(&session.id)?.unwrap();
    let seq = |id: &str| store.message_seq(&session.id, id);
    let (u1_seq, a1_seq, u2_seq, a2_seq) = (seq("u1")?, seq("a1")?, seq("u2")?, seq("a2")?);
    let conn = rusqlite::Connection::open(&chat_db)?;
    let ch1 = serde_json::json!({
        "id": "old-ch-1",
        "session_id": session.id,
        "ordinal": 1,
        "first_episode_ordinal": 1,
        "last_episode_ordinal": 1,
        "status": "closed",
        "description": "Closed legacy chapter",
        "summary": "CLOSED_CHAPTER_SECRET_DO_NOT_USE",
        "related_ids": [],
        "related_evidence": [],
        "model": "legacy-model"
    });
    let ch2 = serde_json::json!({
        "id": "old-ch-2",
        "session_id": session.id,
        "ordinal": 2,
        "first_episode_ordinal": 2,
        "last_episode_ordinal": 2,
        "status": "open",
        "related_ids": [],
        "related_evidence": []
    });
    let ep1 = serde_json::json!({
        "id": "old-ep-1",
        "session_id": session.id,
        "ordinal": 1,
        "first_message_id": "u1",
        "last_message_id": "a1",
        "source_tokens": 300,
        "cap": 1500,
        "origin_request_id": null,
        "title": "Legacy Episode 1",
        "summary": "LEGACY_EPISODE_1_FACT",
        "model": "legacy-model",
        "usage": null,
        "created_at": "2026-12-01T00:00:00Z",
        "chapter_id": "old-ch-1"
    });
    let ep2 = serde_json::json!({
        "id": "old-ep-2",
        "session_id": session.id,
        "ordinal": 2,
        "first_message_id": "u2",
        "last_message_id": "a2",
        "source_tokens": 300,
        "cap": 1500,
        "origin_request_id": null,
        "title": "Legacy Episode 2",
        "summary": "LEGACY_EPISODE_2_FACT",
        "model": "legacy-model",
        "usage": null,
        "created_at": "2026-12-01T00:01:00Z",
        "chapter_id": "old-ch-2"
    });
    conn.execute(
        "INSERT INTO context_subject_chapters(id,session_id,ordinal,first_episode_ordinal,last_episode_ordinal,status,data) VALUES('old-ch-1',?1,1,1,1,'closed',?2)",
        rusqlite::params![session.id, ch1.to_string()],
    )?;
    conn.execute(
        "INSERT INTO context_subject_chapters(id,session_id,ordinal,first_episode_ordinal,last_episode_ordinal,status,data) VALUES('old-ch-2',?1,2,2,2,'open',?2)",
        rusqlite::params![session.id, ch2.to_string()],
    )?;
    conn.execute(
        "INSERT INTO context_episodes(id,session_id,ordinal,first_message_seq,last_message_seq,chapter_id,data) VALUES('old-ep-1',?1,1,?2,?3,'old-ch-1',?4)",
        rusqlite::params![session.id, u1_seq, a1_seq, ep1.to_string()],
    )?;
    conn.execute(
        "INSERT INTO context_episodes(id,session_id,ordinal,first_message_seq,last_message_seq,chapter_id,data) VALUES('old-ep-2',?1,2,?2,?3,'old-ch-2',?4)",
        rusqlite::params![session.id, u2_seq, a2_seq, ep2.to_string()],
    )?;
    drop(conn);

    store.save_context_view(&ContextView {
        session_id: session.id.clone(),
        frontier: Some(a1_seq),
        system_prompt: String::new(),
        prefix: vec![user_msg(&session.id, "old-prefix", "Old rendered chapter")],
        masked_tool_output_ids: Vec::new(),
        clipped_tool_call_ids: Vec::new(),
        created_at: "2026-12-01T00:00:00Z".into(),
        threshold: 600,
        budget: 1500,
        tokens: 200,
        blocks: Vec::new(),
        blocks_estimated: true,
    })?;
    drop(store);

    // Reopen store with single-stage LcmContext; raw history stays intact.
    let reopened = Store::open(&path)?;
    assert_eq!(reopened.messages(&session.id)?.len(), 5);
    let provider = MockProvider::new(Some(100_000), false);
    let models = RecordingModels::with_outcomes([ScriptOutcome::Ok("Continued Span")]);
    let config = config_with(800, Some(100_000), EpisodeSummaryInput::Episode);
    let ctx = LcmContext::new(
        reopened.clone(),
        provider.clone(),
        models.clone(),
        config.clone(),
        None,
    )?;

    // First prepare after reopen rebuilds from the two stored episodes in order,
    // ignoring chapters and making zero summary calls because it fits the budget.
    let p1 = prepare_main(
        &ctx,
        provider.clone(),
        &session.id,
        main_request(&session.id, reopened.messages(&session.id)?),
    )
    .await?
    .1;
    assert_eq!(models.span_calls(), 0);
    let wire1 = p1.request.messages[0].text().into_owned();
    let pos1 = wire1.find("LEGACY_EPISODE_1_FACT").expect("ep 1 present");
    let pos2 = wire1.find("LEGACY_EPISODE_2_FACT").expect("ep 2 present");
    assert!(pos1 < pos2);
    assert!(!wire1.contains("CLOSED_CHAPTER_SECRET_DO_NOT_USE"));
    assert!(ctx.estimated_tokens(&p1.request) <= config.threshold());

    // Add more turns that cross threshold -> compacts new uncovered span and appends Summary 3.
    reopened.append_batch(&[
        assistant_msg(&session.id, "a3", &big.repeat(3)),
        assistant_msg(&session.id, "a4", &big),
        user_msg(&session.id, "u4", "latest raw turn"),
    ])?;
    let p2 = prepare_main(
        &ctx,
        provider,
        &session.id,
        main_request(&session.id, reopened.messages(&session.id)?),
    )
    .await?
    .1;
    assert_eq!(models.span_calls(), 1);
    assert_eq!(reopened.messages(&session.id)?.len(), 8);
    assert_eq!(reopened.context_episodes(&session.id)?.len(), 3);
    assert!(ctx.estimated_tokens(&p2.request) <= config.threshold());
    let wire2 = p2.request.messages[0].text().into_owned();
    assert!(wire2.contains("LEGACY_EPISODE_1_FACT"));
    assert!(wire2.contains("LEGACY_EPISODE_2_FACT"));
    assert!(wire2.contains("## Summary 3 ("));
    assert!(!wire2.contains("CLOSED_CHAPTER_SECRET_DO_NOT_USE"));
    Ok(())
}

#[tokio::test]
async fn single_oversized_first_message_ends_in_a_working_request_or_the_budget_error() -> Result<()>
{
    // One huge typed task: it is summarized with its text clipped to the
    // per-message cap, and if even that cannot fit the budget the run gets the
    // clear budget error instead of a retry loop.
    for (threshold, fits) in [(4_000, true), (800, false)] {
        let store = Store::in_memory()?;
        let session = store.create_session("oversized task")?;
        let provider = MockProvider::new(Some(100_000), false);
        let models = RecordingModels::with_outcomes([ScriptOutcome::Ok("Task Span")]);
        let config = config_with(threshold, Some(100_000), EpisodeSummaryInput::Episode);
        let ctx = LcmContext::new(
            store.clone(),
            provider.clone(),
            models.clone(),
            config.clone(),
            None,
        )?;
        let task = user_msg(&session.id, "u1", &"word ".repeat(9_000));
        store.append_batch(std::slice::from_ref(&task))?;
        let prepared = prepare_main(
            &ctx,
            provider,
            &session.id,
            main_request(&session.id, vec![task]),
        )
        .await;
        if fits {
            let request = prepared?.1.request;
            assert!(request.messages[0].text().contains("lcm_memory"));
            assert!(ctx.estimated_tokens(&request) <= config.threshold());
        } else {
            let error = format!("{:#}", prepared.err().expect("budget error"));
            assert!(error.contains("context budget"), "{error}");
        }
        assert_eq!(models.span_calls(), 1);
    }
    Ok(())
}
