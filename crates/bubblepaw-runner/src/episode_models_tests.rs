use super::*;

#[test]
fn episode_error_usage_preserves_classification_publication_and_all_billing_fields() {
    let usage = Usage {
        input_tokens: 111,
        output_tokens: 17,
        cache_read_tokens: 100,
        cache_creation_tokens: 7,
        reasoning_tokens: Some(12),
    };
    let original = bubblepaw_core::ProviderError::new(
        bubblepaw_core::ProviderErrorKind::Transient,
        "classified transport failure",
    )
    .with_published(true);
    let error = with_episode_usage(
        anyhow::Error::new(original).context("outer diagnostic"),
        usage.clone(),
    );
    let classified = bubblepaw_core::ProviderError::of(&error).unwrap();
    assert_eq!(
        classified.kind,
        bubblepaw_core::ProviderErrorKind::Transient
    );
    assert!(classified.published);
    assert_eq!(classified.usage, Some(usage));
    let decision = decision_error_usage(&error).unwrap();
    assert_eq!((decision.input_tokens, decision.output_tokens), (111, 17));
}

#[test]
fn summary_prompt_substitutes_targets_and_includes_standing_facts() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        previous_summary: None,
        turn_request: None,
        episode_text: String::new(),
        cap: 1234,
    };
    let rendered = fork_requests::summary_instructions(&input, false);
    let head = crate::episodes::SUMMARY_PROMPT
        .replace("\r\n", "\n")
        .split("{target}")
        .next()
        .unwrap()
        .to_owned();
    assert!(rendered.replace("\r\n", "\n").starts_with(&head));
    assert!(rendered.contains("Standing facts:"));
    assert!(
        rendered.contains("about 1234 tokens")
            && rendered.contains("at most 1645 tokens")
            && !rendered.contains("{limit}")
            && !rendered.contains("{retrieval}")
    );
}

#[test]
fn summary_prompt_preserves_standing_facts_without_contradicting_omit_rule() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        previous_summary: None,
        turn_request: None,
        episode_text: String::new(),
        cap: 3000,
    };
    let rendered = fork_requests::summary_instructions(&input, false);
    assert!(rendered.contains("definitions, glossaries and alias or abbreviation tables"));
    assert!(rendered.contains("Keep every standing fact until later evidence replaces"));
    assert!(rendered.contains("exempt from the rule to omit unchanged items"));
    assert!(
        rendered.contains("Remove resolved work items and obsolete tasks (not standing facts).")
    );
    assert!(rendered.contains("standing facts remain an explicit exception"));
    assert!(!rendered.contains("unchanged facts already covered"));
}

#[test]
fn summary_prompt_preserves_mid_unit_unwritten_work() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        previous_summary: None,
        turn_request: None,
        episode_text: String::new(),
        cap: 3000,
    };
    let rendered = fork_requests::summary_instructions(&input, false);
    assert!(rendered.contains("If the episode ends mid-unit"));
    assert!(rendered.contains("extracted-but-unwritten values or tallies"));
    assert!(rendered.contains("exact position reached"));
    assert!(rendered.contains("what is already saved on disk"));
}

#[test]
fn summary_prompt_gates_history_lookup_promise_on_tool_presence() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        previous_summary: None,
        turn_request: None,
        episode_text: String::new(),
        cap: 3000,
    };
    let with_tools = fork_requests::summary_instructions(&input, true);
    assert!(with_tools.contains(crate::episodes::HISTORY_RETRIEVAL_WITH_TOOLS));
    assert!(with_tools.contains("history_read and history_search are available"));
    assert!(!with_tools.contains(crate::episodes::HISTORY_RETRIEVAL_WITHOUT_TOOLS));

    let without_tools = fork_requests::summary_instructions(&input, false);
    for rendered in [&with_tools, &without_tools] {
        for placeholder in ["{retrieval}", "{target}", "{limit}"] {
            assert!(!rendered.contains(placeholder), "left {placeholder}");
        }
    }
    assert!(without_tools.contains(crate::episodes::HISTORY_RETRIEVAL_WITHOUT_TOOLS));
    assert!(without_tools.contains("history retrieval tools are not available"));
    assert!(!without_tools.contains("can retrieve the originals"));
    assert!(!without_tools.contains(crate::episodes::HISTORY_RETRIEVAL_WITH_TOOLS));
}
