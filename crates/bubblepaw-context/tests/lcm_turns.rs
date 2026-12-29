mod common;

use anyhow::Result;
use bubblepaw_ai::Message;
use bubblepaw_context::lcm_memory::{MemoryEpisode, render_memory};
use bubblepaw_context::lcm_tokens::text_tokens;
use bubblepaw_context::lcm_turns::{parse_summary, standing_rules, turns};
use bubblepaw_core::ContextEpisode;
use common::{
    assistant_msg, child_task_msg, generated_user_msg, tool_call_msg, tool_result_msg, user_msg,
};

fn turn_table(messages: &[Message]) -> Vec<(usize, usize, usize)> {
    turns(messages)
        .into_iter()
        .map(|turn| (turn.number, turn.first, turn.end))
        .collect()
}

#[test]
fn turns_start_after_assistant_follow_steers_and_keep_consecutive_users_together() {
    let s = "s-turns";
    let cases = [
        (vec![user_msg(s, "u0", "first")], vec![(1, 0, 1)]),
        (
            vec![
                user_msg(s, "u0", "one"),
                assistant_msg(s, "a0", "done"),
                user_msg(s, "u1", "two"),
                assistant_msg(s, "a1", "done"),
            ],
            vec![(1, 0, 2), (2, 2, 4)],
        ),
        (
            vec![
                user_msg(s, "u0", "task"),
                tool_call_msg(s, "a0", &[("c1", "read")]),
                tool_result_msg(s, "t0", "c1", "body"),
                user_msg(s, "u1", "steer while running"),
                assistant_msg(s, "a1", "continued"),
            ],
            vec![(1, 0, 5)],
        ),
        (
            vec![
                user_msg(s, "u0", "one"),
                user_msg(s, "u1", "two in a row"),
                assistant_msg(s, "a0", "done"),
            ],
            vec![(1, 0, 3)],
        ),
        (
            vec![
                user_msg(s, "u0", "parent"),
                assistant_msg(s, "a0", "delegating"),
                child_task_msg(s, "c0", "delegated child task"),
            ],
            vec![(1, 0, 2), (2, 2, 3)],
        ),
        (
            vec![
                assistant_msg(s, "a0", "prefix"),
                user_msg(s, "u0", "first turn"),
            ],
            vec![(1, 0, 2)],
        ),
        (
            vec![
                user_msg(s, "u0", "one"),
                assistant_msg(s, "a0", "done"),
                generated_user_msg(s, "g0", "a reminder"),
                user_msg(s, "u1", "two"),
            ],
            vec![(1, 0, 3), (2, 3, 4)],
        ),
    ];
    for (messages, expected) in cases {
        assert_eq!(turn_table(&messages), expected);
    }
}

fn episode(
    ordinal: usize,
    first: &Message,
    last: &Message,
    title: &str,
    summary: &str,
) -> ContextEpisode {
    ContextEpisode {
        id: format!("ep-{ordinal}"),
        session_id: "s-render".into(),
        ordinal,
        first_message_id: first.id.clone(),
        last_message_id: last.id.clone(),
        source_tokens: 100,
        cap: 100,
        origin_request_id: None,
        title: title.into(),
        summary: summary.into(),
        model: "mock".into(),
        usage: None,
        reasoning: None,
        created_at: "2026-12-15T00:00:00Z".into(),
        chapter_id: String::new(),
    }
}

fn render(
    messages: &[Message],
    episodes: &[MemoryEpisode<'_>],
    user_budget: usize,
    notes_budget: usize,
    turn_list_budget: usize,
) -> Result<String> {
    let mut load = |index: usize| Ok(messages[index].clone());
    let (text, ends) = render_memory(
        messages,
        episodes,
        &mut load,
        user_budget,
        notes_budget,
        turn_list_budget,
        true,
    )?;
    assert_eq!(ends.len(), episodes.len());
    assert!(ends.iter().all(|end| *end <= text.len()));
    Ok(text)
}

#[test]
fn renders_rules_earlier_results_and_latest_notes() -> Result<()> {
    let s = "s-eight";
    let mut messages = Vec::new();
    for index in 1..=8 {
        messages.push(user_msg(
            s,
            &format!("u{index}"),
            &format!("request {index}"),
        ));
        messages.push(assistant_msg(s, &format!("a{index}"), "done"));
    }
    let summary = r#"# Eight turns
Rules:
- [turn 2] Don't touch the database

## Turn 1: Fix login
Result:
login fixed
Notes:
old login notes

## Turn 2: Add logout
Result:
logout added
Notes:
old logout notes

## Turn 3: Build cache
Result:
cache result 3
Notes:
notes 3

## Turn 4: Update docs
Result:
result 4
Notes:
notes 4

## Turn 5: Refactor
Result:
result 5
Notes:
notes 5

## Turn 6: Test
Result:
result 6
Notes:
notes 6

## Turn 7: Ship
Result:
result 7
Notes:
notes 7

## Turn 8: Finish
Result:
result 8
Notes:
### State
notes 8
Open: none
"#;
    let episodes = [episode(
        1,
        &messages[0],
        &messages[15],
        "Eight turns",
        summary,
    )];
    let memory = vec![MemoryEpisode {
        episode: &episodes[0],
        start: 0,
        end: messages.len(),
    }];
    let text = render(&messages, &memory, 100_000, 0, 100_000)?;
    assert!(
        text.contains(
            "## What the user said that still applies\n- [turn 2] Don't touch the database"
        )
    );
    assert!(!text.contains("## Earlier turns"));
    assert!(text.contains("## Turn 1 (messages 0-1): Fix login\nlogin fixed"));
    assert!(text.contains("## Turn 2 (messages 2-3): Add logout\nlogout added"));
    assert!(!text.contains("old login notes") && !text.contains("old logout notes"));
    assert!(text.contains("## Turn 3 (messages 4-5): Build cache\ncache result 3"));
    assert!(!text.contains("notes 3"));
    assert!(text.contains("## Turn 7 (messages 12-13): Ship\nresult 7"));
    assert!(text.contains(
        "## Turn 8 (messages 14-15): Finish\nresult 8\n\n### State\nnotes 8\nOpen: none"
    ));
    assert!(!text.contains("The running request"), "turn 8 is finished");
    Ok(())
}

#[test]
fn one_turn_summarized_three_times_keeps_all_notes() -> Result<()> {
    let s = "s-repeat";
    let messages = vec![
        user_msg(s, "u0", "single long turn"),
        assistant_msg(s, "a0", "step one"),
        assistant_msg(s, "a1", "step two"),
    ];
    let mut episodes = Vec::new();
    for (index, note) in ["first note", "second note", "third note"]
        .into_iter()
        .enumerate()
    {
        let summary = format!(
            "# Repeated\nRules: none\n\n## Turn 1: Part {}\nResult:\nresult {}\nNotes:\n{}\nOpen: none",
            index + 1,
            index + 1,
            note
        );
        episodes.push(episode(
            index + 1,
            &messages[index],
            &messages[index],
            "Repeated",
            &summary,
        ));
    }
    let memory: Vec<_> = episodes
        .iter()
        .enumerate()
        .map(|(index, episode)| MemoryEpisode {
            episode,
            start: index,
            end: index + 1,
        })
        .collect();
    let text = render(&messages, &memory, 100_000, 100_000, 100_000)?;
    for (index, note) in ["first note", "second note", "third note"]
        .into_iter()
        .enumerate()
    {
        assert!(text.contains(&format!(
            "## Turn 1 (messages {index}-{index}): Part {}",
            index + 1
        )));
        assert!(text.contains(&format!("result {}", index + 1)));
        assert!(text.contains(note));
    }
    assert!(!text.contains("## What the user said that still applies"));
    Ok(())
}

#[test]
fn old_format_episode_renders_in_full_when_latest_and_as_a_result_when_old() -> Result<()> {
    let s = "s-old";
    let messages = vec![
        user_msg(s, "u1", "one"),
        assistant_msg(s, "a1", "one done"),
        user_msg(s, "u2", "two"),
        assistant_msg(s, "a2", "two done"),
        user_msg(s, "u3", "three"),
        assistant_msg(s, "a3", "three done"),
    ];
    let old = episode(
        1,
        &messages[0],
        &messages[3],
        "Old Title",
        "# Old Title\nlegacy facts\nOpen: none",
    );
    let latest_only = [MemoryEpisode {
        episode: &old,
        start: 0,
        end: 4,
    }];
    let full = render(&messages, &latest_only, 100_000, 100_000, 100_000)?;
    assert!(full.contains("legacy facts") && full.contains("Old Title"));
    let new = episode(
        2,
        &messages[4],
        &messages[5],
        "New Title",
        "# New Title\nRules: none\n\n## Turn 3: Finish\nResult:\nnew result\nNotes:\nnew notes\nOpen: none",
    );
    let both = [
        MemoryEpisode {
            episode: &old,
            start: 0,
            end: 4,
        },
        MemoryEpisode {
            episode: &new,
            start: 4,
            end: 6,
        },
    ];
    let old_is_result = render(&messages, &both, 100_000, 0, 100_000)?;
    let old_heading = "## Turns 1-2 (messages 0-3): Old Title\nlegacy facts\nOpen: none";
    assert!(old_is_result.contains(old_heading) && old_is_result.contains("new notes"));
    Ok(())
}

#[test]
fn sections_fade_from_notes_to_results_to_dropped_under_their_limits() -> Result<()> {
    let s = "s-fade";
    let mut messages = Vec::new();
    for index in 1..=6 {
        messages.push(user_msg(s, &format!("u{index}"), "request"));
        messages.push(assistant_msg(s, &format!("a{index}"), "done"));
    }
    messages.push(user_msg(s, "u7", "running request marker"));
    messages.push(tool_call_msg(s, "a7", &[("c7", "read")]));
    let sections = (1..=7)
        .map(|i| format!("\n## Turn {i}: Task {i}\nResult:\nresult {i}\nNotes:\nnotes {i}\n"));
    let summary = format!(
        "# Fading\nRules:\n- [turn 2] keep the rule marker\n{}Open: none\n",
        sections.collect::<String>()
    );
    let ep = episode(1, &messages[0], &messages[13], "Fading", &summary);
    let memory = [MemoryEpisode {
        episode: &ep,
        start: 0,
        end: messages.len(),
    }];
    let heading = |i: usize| {
        format!(
            "## Turn {i} (messages {}-{}): Task {i}",
            (i - 1) * 2,
            (i - 1) * 2 + 1
        )
    };
    let notes = |i: usize| format!("{}\nresult {i}\n\nnotes {i}", heading(i));
    let result = |i: usize| format!("{}\nresult {i}", heading(i));
    let notes_budget = text_tokens(&notes(7)) + text_tokens(&notes(6));
    let list_budget: usize = [3, 4, 5].iter().map(|i| text_tokens(&result(*i))).sum();
    let render_once = || render(&messages, &memory, 100_000, notes_budget, list_budget);
    let text = render_once()?;
    assert_eq!(text, render_once()?);
    for i in 6..=7 {
        assert!(text.contains(&notes(i)));
    }
    for i in 3..=5 {
        assert!(text.contains(&result(i)) && !text.contains(&format!("notes {i}")));
    }
    assert!(!text.contains("Task 2") && !text.contains("Task 1"));
    assert!(text.contains(
        "## Earlier turns\nTurns 1-2 are not shown here. history_search finds their summaries and messages."
    ));
    let rules = "## What the user said that still applies\n- [turn 2] keep the rule marker";
    let running = "- [u7] running request marker";
    assert!(text.contains(rules) && text.contains(running));
    let none = render(&messages, &memory, 100_000, 0, 0)?;
    assert!(none.contains(&notes(7)), "newest keeps its notes");
    assert!(!none.contains("Task 6") && !none.contains("Task 1"));
    assert!(none.contains("Turns 1-6 are not shown here."));
    assert!(none.contains(rules) && none.contains(running));
    Ok(())
}

#[test]
fn a_summary_with_wrong_turn_numbers_is_placed_by_its_messages() -> Result<()> {
    let s = "s-numbers";
    let mut messages = Vec::new();
    for index in 1..=8 {
        messages.push(user_msg(s, &format!("u{index}"), "request"));
        messages.push(assistant_msg(s, &format!("a{index}"), "done"));
    }
    let text = |a: usize, b: usize| {
        format!(
            "# Part\nRules: none\n\n## Turn {a}: Alpha\nResult:\nalpha result\nNotes:\nalpha notes\n\n## Turn {b}: Beta\nResult:\nbeta result\nNotes:\nbeta notes"
        )
    };
    for (first, second, alpha, beta) in [(1, 2, 7, 8), (99, 8, 7, 8)] {
        let ep = episode(
            1,
            &messages[12],
            &messages[15],
            "Part",
            &text(first, second),
        );
        let memory = [MemoryEpisode {
            episode: &ep,
            start: 12,
            end: 16,
        }];
        let shown = render(&messages, &memory, 1_000, 0, 100_000)?;
        assert!(shown.contains(&format!("## Turn {alpha} (")) && shown.contains("alpha result"));
        assert!(shown.contains(&format!(
            "## Turn {beta} (messages 14-15): Beta\nbeta result\n\nbeta notes"
        )));
    }
    Ok(())
}

#[test]
fn a_summary_is_read_even_when_the_model_varies_its_form() {
    let parsed = parse_summary(
        "# Title\n**Rules:**\n- [turn 1] never push\n\n## **Turn 2: Fix it**\n**Result:** fixed\n### Notes\nran the tests\nResult: 14 of 18 passed\nOpen: none",
        "Stored",
    );
    assert_eq!(parsed.rules.as_deref(), Some("- [turn 1] never push"));
    let section = &parsed.sections[0];
    assert_eq!((section.turn, section.title.as_str()), (2, "Fix it"));
    assert_eq!(section.result, "fixed");
    assert_eq!(
        section.notes,
        "ran the tests\nResult: 14 of 18 passed\nOpen: none"
    );
}

#[test]
fn rules_come_from_the_newest_summary_that_lists_them() {
    let with = "# A\nRules:\n- [turn 1] never push\n\n## Turn 1: A\nNotes:\nx";
    let without = "# B\n\n## Turn 2: B\nNotes:\ny";
    let withdrawn = "# C\nRules: none\n\n## Turn 3: C\nNotes:\nz";
    assert_eq!(
        standing_rules([with, without].into_iter()),
        "- [turn 1] never push"
    );
    assert_eq!(standing_rules([with, without, withdrawn].into_iter()), "");
}
