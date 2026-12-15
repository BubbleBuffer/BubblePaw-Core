mod common;

use anyhow::Result;
use bubblepaw_ai::{MessageOrigin, Role};
use bubblepaw_context::basic_context::BasicLcmContext;
use bubblepaw_context::basic_lcm::{
    LcmSpan, MAX_SPAN_USER_TOKENS, MAX_USER_MESSAGE_TOKENS, complete_prefix_end,
    extract_verbatim_users, plan_cut, render_lcm_message, render_span_body, summary_target_tokens,
};
use bubblepaw_context::context_reads::{structure, view};
use bubblepaw_context::episodes::{EpisodeSummaryInput, text_tokens};
use bubblepaw_context::summarization::prepare_main;
use bubblepaw_core::{ContextEventKind, Store};
use common::{
    MockProvider, RecordingModels, ScriptOutcome, assistant_msg, child_task_msg, config_with,
    generated_user_msg, main_request, tool_call_msg, tool_result_msg, user_msg,
};

#[test]
fn cut_lands_at_complete_tool_boundary_keeps_tail_and_scales_target() {
    let s = "s-cut";
    // Indices: 0=user, 1=call(c1,c2), 2=res(c1), 3=res(c2), 4=assistant, 5=user_tail
    let history = vec![
        user_msg(s, "m0", "start"),
        tool_call_msg(s, "m1", &[("c1", "read"), ("c2", "search")]),
        tool_result_msg(s, "m2", "c1", "first"),
        tool_result_msg(s, "m3", "c2", "second"),
        assistant_msg(s, "m4", "finished batch"),
        user_msg(s, "m5", "next turn"),
    ];
    let boundary_cases = [
        (0, 0),
        (1, 1),
        (2, 1), // mid tool group -> backs up before call at 1
        (3, 1), // still waiting on c2 -> stays at 1
        (4, 4), // c1 and c2 both satisfied -> complete at 4
        (6, 6),
    ];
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
        (4, 200, 1_000, false, Some(6)), // tail fits no older boundary -> compact whole history under pressure
        (6, 200, 1_000, false, None),
    ];
    for (prev_end, raw_tail, threshold, manual, expected) in cut_cases {
        assert_eq!(
            plan_cut(&history, &counts, prev_end, raw_tail, threshold, manual),
            expected,
            "prev_end={prev_end}, threshold={threshold}, manual={manual}"
        );
    }

    // Target scaling: 1/40th clamped to [1_500, 5_000] when configured target == 0.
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
    let ctx = BasicLcmContext::new(store.clone(), provider.clone(), models, config, None)?;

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
    assert_eq!(
        lcm_messages.len(),
        1,
        "expected exactly one LCM user message"
    );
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
        user_msg(s, "u-over-span-cap", "dropped when span cap reached"),
    ];
    let extracted = extract_verbatim_users(&msgs, MAX_USER_MESSAGE_TOKENS, MAX_SPAN_USER_TOKENS);
    assert_eq!(extracted.entries.len(), 4);
    assert_eq!(extracted.omitted, 1);
    assert_eq!(extracted.entries[0].0, "u-small");
    assert_eq!(extracted.entries[0].1, "exact user instruction");
    assert_eq!(extracted.entries[1].0, "c-task");
    assert_eq!(extracted.entries[1].1, "delegated child instruction");
    assert_eq!(extracted.entries[2].0, "u-huge");
    assert!(text_tokens(&extracted.entries[2].1) <= MAX_USER_MESSAGE_TOKENS + 32);
    assert!(extracted.entries[2].1.contains("clipped"));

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
    let ctx = BasicLcmContext::new(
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
