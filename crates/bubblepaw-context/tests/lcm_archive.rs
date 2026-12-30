mod common;

use anyhow::Result;
use bubblepaw_ai::Message;
use bubblepaw_context::{
    lcm::{EpisodeSummaryInput, HISTORY_RETRIEVAL_INSTRUCTION, plan_cut, shrink_cut_for_fork},
    lcm_archive::{EpisodeSummary, MemorySizes, current_list, leaving, parse, stored_summary},
    lcm_context::{LcmContext, prepare_main},
    lcm_memory::{MemoryEpisode, render_memory},
    lcm_tokens::text_tokens,
};
use bubblepaw_core::{ContextEpisode, Store};
use common::{
    MockProvider, RecordingModels, ScriptOutcome, assistant_msg, config_with, main_request,
    user_msg,
};
use std::ops::RangeInclusive;

#[test]
fn parse_reads_new_old_and_forgiving_forms() {
    let trial =
        "# Trial\nRules:\n- [turn 1] never push\n\n## Turn 1: Start\nResult:\ndone\nNotes:\nkept";
    let released = "# Released\nlegacy fact\nOpen: none";
    type Case<'a> = (
        &'a str,
        &'a str,
        Option<(usize, &'a str)>,
        Option<&'a str>,
        &'a str,
    );
    let cases: [Case; 4] = [
        (
            "# Title\nbody\n\n=== ARCHIVE ===\n### Topic\n- fact\n\n=== STILL APPLIES ===\n- rule",
            "Title",
            Some((0, "### Topic\n- fact")),
            Some("- rule"),
            "body",
        ),
        (
            "```markdown\n# Fenced\nfenced body\n\n**ARCHIVE of episodes 1-7:**\nold archive\n\n## STILL APPLIES\nunchanged\n```",
            "Fenced",
            Some((7, "old archive")),
            None,
            "fenced body",
        ),
        (trial, "Stored", None, Some("- [turn 1] never push"), trial),
        (released, "Stored", None, None, released),
    ];
    for (text, title, archive, list, episode) in cases {
        let parsed = parse(text, "Stored");
        assert_eq!(parsed.title, title, "{text}");
        assert_eq!(parsed.episode, episode, "{text}");
        let archive = archive.map(|(through, text)| (through, text.to_owned()));
        assert_eq!(parsed.archive, archive, "{text}");
        assert_eq!(parsed.list.as_deref(), list, "{text}");
    }
    let parsed = parse(
        "# Title\nbody\n\n=== ARCHIVE ===\n### Topic\n- fact\n\n=== STILL APPLIES ===\n- rule",
        "Stored",
    );
    assert_eq!(
        stored_summary(&parsed, Some(7)),
        "# Title\nbody\n\n=== ARCHIVE of episodes 1-7 ===\n### Topic\n- fact\n\n=== STILL APPLIES ===\n- rule"
    );
    assert_eq!(
        stored_summary(&parsed, None),
        "# Title\nbody\n\n=== STILL APPLIES ===\n- rule"
    );
    let noted = parse(
        "# Title\nbody\n\n## Open work\n- the parser\n\n=== STILL APPLIES ===\nunchanged\n\n=== OPEN WORK ===\nWrite the parser next.",
        "Stored",
    );
    assert_eq!(noted.episode, "body\n\n## Open work\n- the parser");
    assert_eq!(
        noted.working_notes.as_deref(),
        Some("Write the parser next.")
    );
    let missing_list = parse("# Title\nbody\n\n=== STILL APPLIES ===\n", "Stored");
    assert_eq!(missing_list.list, None);
    assert_eq!(
        stored_summary(&missing_list, None),
        "# Title\nbody\n\n=== STILL APPLIES ===\nunchanged"
    );
    let old = parse("# Same\nbody", "Same");
    assert_eq!(
        stored_summary(&old, None),
        "# Same\nbody\n\n=== STILL APPLIES ===\nunchanged"
    );
}

fn located_episode(
    ordinal: usize,
    first: &str,
    last: &str,
    title: &str,
    summary: &str,
) -> ContextEpisode {
    ContextEpisode {
        id: format!("ep-{ordinal}"),
        session_id: "s".into(),
        ordinal,
        first_message_id: first.into(),
        last_message_id: last.into(),
        source_tokens: 100,
        cap: 100,
        origin_request_id: None,
        title: title.into(),
        summary: summary.into(),
        model: "mock".into(),
        usage: None,
        reasoning: None,
        created_at: "2026-12-29T00:00:00Z".into(),
        chapter_id: String::new(),
    }
}

fn episode(ordinal: usize, title: &str, summary: &str) -> ContextEpisode {
    located_episode(
        ordinal,
        &format!("u{ordinal}"),
        &format!("a{ordinal}"),
        title,
        summary,
    )
}

fn sizes(episode: usize, recent: usize, keep: usize) -> MemorySizes {
    MemorySizes {
        total: 1_000,
        recent,
        keep,
        episode,
        archive: 0,
        list: 0,
    }
}

#[test]
fn leaving_uses_recent_and_keep_and_always_keeps_the_newest() {
    let mut episodes: Vec<_> = (1..=4)
        .map(|n| episode(n, &format!("E{n}"), &format!("# E{n}\nbody {n}")))
        .collect();
    let tokens: Vec<_> = episodes
        .iter()
        .map(|ep| text_tokens(&ep.rendered()))
        .collect();
    let all = tokens.iter().sum::<usize>();
    let empty = RangeInclusive::new(1, 0);
    assert_eq!(leaving(&episodes, &sizes(7, 7 + all, 0)), empty);
    assert_eq!(
        leaving(&episodes, &sizes(7, 0, 7 + tokens[2] + tokens[3])),
        1..=2
    );
    assert_eq!(leaving(&episodes, &sizes(0, 0, 0)), 1..=3);
    let small = MemorySizes {
        total: 0,
        ..sizes(0, 0, 0)
    };
    assert_eq!(leaving(&episodes, &small), 1..=1);
    episodes[3]
        .summary
        .push_str("\n\n=== ARCHIVE of episodes 1-2 ===\nold");
    let archived = leaving(&episodes, &sizes(7, 0, 7 + tokens[3]));
    assert_eq!(archived, 3..=3);
    assert_eq!(
        MemorySizes::for_window(160_000),
        MemorySizes {
            total: 10_000,
            recent: 5_000,
            keep: 2_400,
            episode: 1_000,
            archive: 3_500,
            list: 1_500,
        }
    );
    assert_eq!(MemorySizes::for_window(1_000_000).total, 24_000);
}

fn render(
    episodes: &[ContextEpisode],
    messages: &[Message],
    sizes: MemorySizes,
    tools: bool,
) -> Result<(String, Vec<usize>)> {
    let memory: Vec<_> = episodes
        .iter()
        .enumerate()
        .map(|(index, episode)| MemoryEpisode {
            episode,
            start: index,
            end: index + 1,
        })
        .collect();
    let mut load = |index: usize| Ok(messages[index].clone());
    render_memory(messages, &memory, &mut load, &sizes, 10_000, tools)
}

#[test]
fn memory_orders_archive_visible_episodes_list_and_closing_sentence() -> Result<()> {
    let messages = vec![
        user_msg("s", "u1", "one"),
        assistant_msg("s", "a1", "done"),
        user_msg("s", "u2", "two"),
        assistant_msg("s", "a2", "done"),
    ];
    let episodes = vec![
        episode(1, "One", "# One\nfirst body"),
        episode(
            2,
            "Two",
            "# Two\nsecond body\n\n=== ARCHIVE of episodes 1-2 ===\n### Topic\n- archived facts [E1, messages 1-2]\n\n=== STILL APPLIES ===\n- old rule",
        ),
        episode(3, "Three", "# Three\nthird body"),
        episode(
            4,
            "Four",
            "# Four\nfourth body\n\n=== STILL APPLIES ===\nunchanged",
        ),
    ];
    let big = sizes(10_000, 50_000, 50_000);
    let (text, ends) = render(&episodes, &messages, big, true)?;
    let ordered = [
        "## Index of earlier episodes (abridged; open an episode or its messages for exact details)",
        "archived facts [E1, messages 1-2]",
        "## Episode 3 (messages 2-2): Three\n# Three\nthird body",
        "## Episode 4 (messages 3-3): Four\nfourth body",
        "## What the user said that still applies\n- old rule",
        HISTORY_RETRIEVAL_INSTRUCTION,
        "</harness>",
    ];
    let mut at = 0;
    for needle in ordered {
        let position = text.find(needle).expect(needle);
        assert!(position >= at);
        at = position;
    }
    assert!(!text.contains("## Episode 1 ") && !text.contains("## Episode 2 "));
    assert_eq!(ends.len(), 4);
    assert_eq!(ends[0], ends[1]);
    assert!(ends[2] < ends[3] && text.ends_with("\n</harness>"));
    assert!(text[..ends[0]].ends_with("archived facts [E1, messages 1-2]"));
    Ok(())
}

#[test]
fn text_above_newest_episode_stays_byte_identical_when_none_leaves() -> Result<()> {
    let messages = vec![
        user_msg("s", "u1", "one"),
        assistant_msg("s", "a1", "done"),
        user_msg("s", "u2", "two"),
        assistant_msg("s", "a2", "done"),
        user_msg("s", "u3", "three"),
        assistant_msg("s", "a3", "done"),
    ];
    let previous = vec![
        episode(1, "One", "# One\nfirst body"),
        episode(
            2,
            "Two",
            "# Two\nsecond body\n\n=== STILL APPLIES ===\n- keep",
        ),
    ];
    let mut next = previous.clone();
    next.push(episode(
        3,
        "Three",
        "# Three\nthird body\n\n=== STILL APPLIES ===\nunchanged",
    ));
    let big = sizes(25_000, 50_000, 50_000);
    let (a, ends_a) = render(&previous, &messages[..4], big, true)?;
    let (b, _) = render(&next, &messages, big, true)?;
    let prefix_a = &a[..ends_a[1]];
    let before_three = b.find("## Episode 3").unwrap();
    assert_eq!(
        b[..before_three]
            .strip_suffix("\n\n")
            .unwrap_or(&b[..before_three]),
        prefix_a
    );
    assert!(prefix_a.contains("second body") && b[before_three..].contains("third body"));
    Ok(())
}

#[test]
fn unchanged_none_and_empty_lists_fall_back_to_the_newest_explicit_list() {
    let list = |text: &str| format!("# T\nb\n=== STILL APPLIES ===\n{text}");
    let ep1 = episode(1, "One", &list("- keep me"));
    let ep2 = episode(2, "Two", &list("unchanged"));
    let ep3 = episode(3, "Three", "# Three\nbody");
    assert_eq!(current_list(&[ep1.clone(), ep2, ep3]), "- keep me");
    let cleared = episode(4, "Four", &list("none"));
    assert_eq!(current_list(&[ep1, cleared]), "");
    let empty = episode(5, "Five", &list("(empty)"));
    assert_eq!(current_list(&[empty]), "");
}

#[test]
fn cuts_back_off_in_front_of_a_fresh_request() {
    let s = "s";
    let fresh = vec![
        user_msg(s, "u0", "start"),
        assistant_msg(s, "a0", "done"),
        user_msg(s, "u1", "fresh"),
        assistant_msg(s, "a1", "answer"),
        assistant_msg(s, "a2", "more"),
    ];
    let counts = [100, 100, 100, 50, 50];
    assert_eq!(plan_cut(&fresh, &counts, 0, 100, 1_000, false), Some(2));
    assert_eq!(plan_cut(&fresh, &counts, 0, 100, 1_000, true), Some(2));
    let not_user = vec![
        user_msg(s, "u0", "start"),
        assistant_msg(s, "a0", "done"),
        user_msg(s, "u1", "next"),
        assistant_msg(s, "a1", "answer"),
        assistant_msg(s, "a2", "more"),
    ];
    assert_eq!(plan_cut(&not_user, &counts, 0, 150, 1_000, false), Some(2));
    let no_room = vec![
        user_msg(s, "u0", "fresh"),
        assistant_msg(s, "a0", "done"),
        assistant_msg(s, "a1", "more"),
    ];
    assert_eq!(
        plan_cut(&no_room, &[100, 100, 100], 0, 200, 1_000, false),
        Some(1)
    );
    assert_eq!(
        shrink_cut_for_fork(&fresh, &[100, 100, 100, 100], 0, 4, 300),
        Some(2)
    );
    assert_eq!(
        shrink_cut_for_fork(&no_room, &[100, 100, 100], 0, 3, 100),
        Some(1)
    );
}

#[tokio::test]
async fn missing_archive_keeps_episodes_visible_and_asks_again() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("missing archive")?;
    let provider = MockProvider::new(Some(100_000), false);
    let body = "finding ".repeat(900);
    let first = format!("# First\n{body}\n\n=== STILL APPLIES ===\n- keep rule");
    let second = format!("# Second\n{body}\n\n=== STILL APPLIES ===\nunchanged");
    let third = format!("# Third\n{body}\n\n=== STILL APPLIES ===\nunchanged");
    let fourth = "# Fourth\nsmall body\n\n=== ARCHIVE ===\n### Earlier\n- folded [E1]\n\n=== STILL APPLIES ===\nunchanged".to_string();
    let models = RecordingModels::with_outcomes([
        ScriptOutcome::Full(first),
        ScriptOutcome::Full(second),
        ScriptOutcome::Full(third),
        ScriptOutcome::Full(fourth),
    ]);
    let config = config_with(8_000, Some(100_000), EpisodeSummaryInput::Episode);
    let ctx = LcmContext::new(
        store.clone(),
        provider.clone(),
        models.clone(),
        config,
        None,
    )?;
    let chunk = "word ".repeat(3_000);
    let mut messages = vec![
        user_msg(&session.id, "m0", "start"),
        assistant_msg(&session.id, "m1", &chunk),
        assistant_msg(&session.id, "m2", &chunk),
        assistant_msg(&session.id, "m3", &chunk),
        user_msg(&session.id, "m4", "tail 0"),
    ];
    store.append_batch(&messages)?;
    for round in 0..4 {
        let prepared = if round == 0 {
            prepare_main(
                &ctx,
                provider.clone(),
                &session.id,
                main_request(&session.id, messages.clone()),
            )
            .await?
            .1
        } else {
            let next_user = format!("tail {round}");
            let base = round * 3 + 2;
            messages.push(assistant_msg(&session.id, &format!("m{base}"), &chunk));
            messages.push(assistant_msg(
                &session.id,
                &format!("m{}", base + 1),
                &chunk,
            ));
            messages.push(user_msg(&session.id, &format!("m{}", base + 2), &next_user));
            store.append_batch(&messages[messages.len() - 3..])?;
            prepare_main(
                &ctx,
                provider.clone(),
                &session.id,
                main_request(&session.id, messages.clone()),
            )
            .await?
            .1
        };
        assert_eq!(models.span_calls(), round + 1);
        if round == 2 {
            let inputs = models.span_inputs.lock().unwrap();
            let input = &inputs[2];
            assert_eq!(input.leaving, "1");
            assert!(input.archive.is_empty());
            drop(inputs);
            let episodes = store.context_episodes(&session.id)?;
            assert!(!episodes[2].summary.contains("=== ARCHIVE"));
            let memory = prepared.request.messages[0].text().into_owned();
            assert!(
                memory.contains("Episode 1 is not shown here; history_read opens it."),
                "{memory}"
            );
        }
        if round == 3 {
            let inputs = models.span_inputs.lock().unwrap();
            let input = &inputs[3];
            assert!(input.leaving_text.contains("## Episode 1 (messages 0-"));
            assert_eq!(input.leaving, "1-2");
            assert_eq!(store.context_episodes(&session.id)?.len(), 4);
        }
    }
    Ok(())
}

#[tokio::test]
async fn old_chat_trial_and_released_forms_open_and_continue() -> Result<()> {
    for (label, summaries, expected_list) in [
        (
            "trial",
            [
                "# Trial One\nRules:\n- [turn 1] keep old rule\n\n## Turn 1: Started\nResult:\nTRIAL_FACT_1\nNotes:\nkept",
                "# Trial Two\nRules:\n- [turn 2] keep old rule\n\n## Turn 2: More\nResult:\nTRIAL_FACT_2\nNotes:\nkept",
            ],
            Some("- [turn 2] keep old rule"),
        ),
        ("released", ["RELEASED_FACT_1", "RELEASED_FACT_2"], None),
    ] {
        let store = Store::in_memory()?;
        let session = store.create_session(label)?;
        let big = "alpha ".repeat(220);
        store.append_batch(&[
            user_msg(&session.id, "u1", "phase one"),
            assistant_msg(&session.id, "a1", &big),
            user_msg(&session.id, "u2", "phase two"),
            assistant_msg(&session.id, "a2", &big),
            user_msg(&session.id, "u3", "recent tail before reopen"),
        ])?;
        let mut ep1 = located_episode(1, "u1", "a1", "Old Title 1", summaries[0]);
        ep1.session_id = session.id.clone();
        store.save_episode_with_events(&ep1, None, &[])?;
        let token = store.episode_coverage_token(&session.id)?;
        let mut ep2 = located_episode(2, "u2", "a2", "Old Title 2", summaries[1]);
        ep2.session_id = session.id.clone();
        store.save_episode_with_events(&ep2, token.as_deref(), &[])?;
        let provider = MockProvider::new(Some(100_000), false);
        let models = RecordingModels::with_outcomes([ScriptOutcome::Full(
            "# Continued Span\ncontinued body\n\n=== STILL APPLIES ===\nunchanged".into(),
        )]);
        let config = config_with(800, Some(100_000), EpisodeSummaryInput::Episode);
        let ctx = LcmContext::new(
            store.clone(),
            provider.clone(),
            models.clone(),
            config,
            None,
        )?;
        let p1 = prepare_main(
            &ctx,
            provider.clone(),
            &session.id,
            main_request(&session.id, store.messages(&session.id)?),
        )
        .await?
        .1;
        assert_eq!(models.span_calls(), 0, "{label}");
        let wire1 = p1.request.messages[0].text().into_owned();
        let expected_fact = if label == "trial" {
            "TRIAL_FACT_1"
        } else {
            "RELEASED_FACT_1"
        };
        assert!(wire1.contains(expected_fact), "{label}: {wire1}");
        assert!(wire1.contains("Old Title 1") && wire1.contains("Old Title 2"));
        if let Some(list) = expected_list {
            assert!(wire1.contains(list), "{label}: {wire1}");
        }
        store.append_batch(&[
            assistant_msg(&session.id, "a3", &big.repeat(3)),
            assistant_msg(&session.id, "a4", &big),
            user_msg(&session.id, "u4", "latest raw turn"),
        ])?;
        let p2 = prepare_main(
            &ctx,
            provider,
            &session.id,
            main_request(&session.id, store.messages(&session.id)?),
        )
        .await?
        .1;
        assert_eq!(models.span_calls(), 1, "{label}");
        assert_eq!(store.context_episodes(&session.id)?.len(), 3);
        let wire2 = p2.request.messages[0].text().into_owned();
        assert!(wire2.contains("Old Title 1") && wire2.contains("Old Title 2"));
        assert!(wire2.contains("Continued Span"));
    }
    Ok(())
}
