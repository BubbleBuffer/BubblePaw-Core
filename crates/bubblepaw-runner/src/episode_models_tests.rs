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
    let rendered = fork_requests::summary_instructions(&input);
    let head = crate::episodes::SUMMARY_PROMPT
        .replace("\r\n", "\n")
        .split("{target}")
        .next()
        .unwrap()
        .to_owned();
    assert!(rendered.replace("\r\n", "\n").starts_with(&head));
    assert!(rendered.contains("Standing facts:"));
    assert!(rendered.contains("about 1234 tokens") && !rendered.contains("{limit}"));
}
