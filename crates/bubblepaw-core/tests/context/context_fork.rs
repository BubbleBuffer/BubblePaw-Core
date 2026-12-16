use crate::support::unstamped_message;
use bubblepaw_core::{
    ContextClassification as Class, ContextState, MessageOrigin, ModelRequest, ReasoningEffort,
    Reminder, Role, ToolDefinition,
};
use serde_json::json;

fn parent(contents: &[&str]) -> ModelRequest {
    ModelRequest {
        model: "route/main".into(),
        system_prompt: "system".into(),
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "read".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }],
        messages: contents
            .iter()
            .map(|s| unstamped_message("s", "id", Role::User, s))
            .collect(),
        ..ModelRequest::default()
    }
}

#[test]
fn fork_sends_parent_prefix_then_task_reminder_and_keeps_cold_split() {
    let state = ContextState::default();
    state.build(parent(&["cold", "notes", "a"]), "s", "root", &[0, 1]);
    let last = parent(&["cold", "notes", "a", "b", "c"]);
    let built = state.build(last.clone(), "s", "root", &[0, 1]);
    assert_eq!(built.tiers.previous_len, Some(3));

    // Even if caller passes fewer cold indexes, fork preserves parent's cold split.
    let forked = state.fork(
        last.clone(),
        "s",
        "root",
        last.messages.len(),
        "chapter",
        &[0],
        Some(Reminder::new("chapter_task", "Close the chapter in text.")),
    );
    assert_eq!(forked.record.classification, Class::Append);
    assert!(!forked.record.declared);
    assert_eq!(forked.tiers.previous_len, Some(5));
    assert_eq!(forked.tiers.cold_end, Some(2));
    let tail = forked.request.messages.last().unwrap();
    assert_eq!(tail.role, Role::User);
    assert_eq!(tail.origin, Some(MessageOrigin::Generated));
    assert_eq!(
        tail.text(),
        "<harness kind=\"chapter_task\">Close the chapter in text.</harness>"
    );
}

#[test]
fn fork_prefix_mismatch_and_fresh_side_calls_declare_reasons() {
    let state = ContextState::default();
    let reason = |request: ModelRequest, kind: &str| {
        let built = state.build_side(request, "s", kind, &[], "root", None);
        assert!(built.record.declared);
        built.record.declaration_reason.unwrap()
    };
    assert_eq!(
        reason(parent(&["task"]), "decider"),
        ContextState::SIDE_CALL_NO_CAPTURE
    );
    state.build(parent(&["a", "b"]), "s", "root", &[]);
    let rewritten = state.fork(parent(&["a", "x"]), "s", "root", 2, "chapter", &[], None);
    assert_eq!(
        rewritten.record.classification,
        Class::HistoryRewrite {
            first_differing_index: 1
        }
    );
    assert_eq!(rewritten.tiers.previous_len, None);

    let mut other_model = parent(&["task"]);
    other_model.model = "route/luna".into();
    assert_eq!(
        reason(other_model, "decider"),
        ContextState::SIDE_CALL_OTHER_MODEL
    );
    let mut low = parent(&["task"]);
    low.reasoning_effort = Some(ReasoningEffort::Low);
    assert_eq!(reason(low, "decider"), ContextState::SIDE_CALL_SETTINGS);
    assert_eq!(
        reason(parent(&["task"]), "summary"),
        ContextState::SIDE_CALL_UNFORKED
    );
}
