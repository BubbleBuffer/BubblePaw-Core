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
        span_text: String::new(),
        target_tokens: 1500,
        has_prior_summaries: false,
        turns: String::new(),
        rules: String::new(),
    };
    let rendered = fork_requests::summary_instructions(&input, false);
    let head = crate::lcm::SUMMARY_PROMPT
        .replace("\r\n", "\n")
        .split("{turns}")
        .next()
        .unwrap()
        .to_owned();
    assert!(rendered.replace("\r\n", "\n").starts_with(&head));
    assert!(
        rendered.contains("about 1500 tokens")
            && rendered.contains("at most 2000 tokens")
            && !rendered.contains("{limit}")
            && !rendered.contains("{retrieval}")
            && !rendered.contains("{prior_note}")
            && !rendered.contains("{turns}")
            && !rendered.contains("{rules}")
    );
}

#[test]
fn summary_prompt_preserves_prior_summary_boundary_and_focus() {
    let input = SummaryInput {
        focus: Some("preserve auth details".into()),
        session_id: "s".into(),
        span_text: String::new(),
        target_tokens: 3000,
        has_prior_summaries: true,
        turns: "- Turn 3, messages 4-9: \"fix auth\"".into(),
        rules: "- [turn 1] never push".into(),
    };
    let rendered = fork_requests::summary_instructions(&input, false);
    assert!(rendered.contains("notes of earlier summaries of the same running turn stay visible"));
    assert!(rendered.contains("- [turn 1] never push"));
    assert!(rendered.contains("- Turn 3, messages 4-9: \"fix auth\""));
    assert!(rendered.contains("preserve auth details"));
}

#[test]
fn summary_prompt_gates_history_lookup_promise_on_tool_presence() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        span_text: String::new(),
        target_tokens: 3000,
        has_prior_summaries: false,
        turns: String::new(),
        rules: String::new(),
    };
    let with_tools = fork_requests::summary_instructions(&input, true);
    assert!(with_tools.contains(crate::lcm::HISTORY_RETRIEVAL_WITH_TOOLS));
    assert!(with_tools.contains("history_read and history_search are available"));
    assert!(!with_tools.contains(crate::lcm::HISTORY_RETRIEVAL_WITHOUT_TOOLS));

    let without_tools = fork_requests::summary_instructions(&input, false);
    for rendered in [&with_tools, &without_tools] {
        for placeholder in [
            "{retrieval}",
            "{target}",
            "{limit}",
            "{prior_note}",
            "{turns}",
            "{rules}",
        ] {
            assert!(!rendered.contains(placeholder), "left {placeholder}");
        }
    }
    assert!(without_tools.contains(crate::lcm::HISTORY_RETRIEVAL_WITHOUT_TOOLS));
    assert!(without_tools.contains("history retrieval tools are not available"));
    assert!(!without_tools.contains("can retrieve the originals"));
    assert!(!without_tools.contains(crate::lcm::HISTORY_RETRIEVAL_WITH_TOOLS));
}
