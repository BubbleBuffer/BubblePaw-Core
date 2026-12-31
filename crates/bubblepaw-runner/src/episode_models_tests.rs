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
fn summary_prompt_substitutes_episode_values_and_optional_blocks() {
    let input = SummaryInput {
        focus: Some("preserve auth details".into()),
        session_id: "s".into(),
        span_text: "span work".into(),
        first: 10,
        last: 20,
        users: "- (message 10) Fix auth".into(),
        episode: 3,
        episode_tokens: 1500,
        list_tokens: 300,
        list: "- never push".into(),
        running: true,
        leaving: "1-2".into(),
        leaving_text: "## Episode 1 (messages 0-9): Auth".into(),
        archive_tokens: 750,
        archive: "### Auth\n- old rule [E1, messages 2-3]".into(),
    };
    let rendered = crate::lcm::render_summary_prompt(&input);
    for expected in [
        "Messages 10-20 are leaving the live context",
        "- (message 10) Fix auth",
        "Progress report 3, at most about 1500 tokens",
        "The request at message 20 is still being worked on",
        "at most about 300 tokens",
        "List so far:\n- never push",
        "3. Episodes 1-2 leave the context now",
        "at most about 750 tokens",
        "The index so far:\n### Auth\n- old rule [E1, messages 2-3]",
        "not in the memory above:\n## Episode 1 (messages 0-9): Auth",
        "=== ARCHIVE ===\n<the whole index>",
        "=== STILL APPLIES ===\n<the whole list, or unchanged>",
        "preserve auth details",
    ] {
        assert!(rendered.contains(expected), "missing {expected}");
    }
    for placeholder in [
        "{opening}",
        "{first}",
        "{last}",
        "{users}",
        "{episode}",
        "{episode_tokens}",
        "{list_tokens}",
        "{list}",
        "{running}",
        "{leaving}",
        "{leaving_text}",
        "{archive_tokens}",
        "{archive}",
    ] {
        assert!(!rendered.contains(placeholder), "left {placeholder}");
    }
}

#[test]
fn summary_prompt_omits_archive_and_running_blocks_when_not_needed() {
    let input = SummaryInput {
        focus: None,
        session_id: "s".into(),
        span_text: String::new(),
        first: 0,
        last: 1,
        users: String::new(),
        episode: 1,
        episode_tokens: 3000,
        list_tokens: 450,
        list: String::new(),
        running: false,
        leaving: String::new(),
        leaving_text: String::new(),
        archive_tokens: 1050,
        archive: String::new(),
    };
    let rendered = crate::lcm::render_summary_prompt(&input);
    assert!(rendered.contains("What the user typed in this part"));
    assert!(rendered.contains("\n(none)\n"));
    assert!(rendered.contains("List so far:\n(empty)\n"));
    assert!(!rendered.contains("still being worked on"));
    assert!(!rendered.contains("leave the context now"));
    assert!(!rendered.contains("=== ARCHIVE ==="));
    assert!(!rendered.contains("For this manual compaction"));
    assert!(rendered.ends_with("=== STILL APPLIES ===\n<the whole list, or unchanged>\n"));
}
