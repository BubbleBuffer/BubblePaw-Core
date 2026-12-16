//! Cold notes render after the view, in a fixed order, and change only at a
//! declared change, so the cold tier stays byte-stable between applies.
use crate::support::unstamped_message;
use bubblepaw_core::{
    ContextClassification as Class, ContextState, MessageOrigin, ModelRequest, Role,
};

fn request(contents: &[&str]) -> ModelRequest {
    ModelRequest {
        system_prompt: "system".into(),
        messages: contents
            .iter()
            .map(|s| unstamped_message("s", s, Role::System, s))
            .collect(),
        ..ModelRequest::default()
    }
}

fn build(
    state: &ContextState,
    contents: &[&str],
    cold: &[usize],
) -> (ModelRequest, Class, Vec<usize>) {
    let mut request = request(contents);
    let cold = state.place_cold_notes(&mut request, "s", "root", cold);
    let built = state.build(request, "s", "root", &cold);
    (built.request, built.record.classification, cold)
}

#[test]
fn notes_render_by_kind_and_change_only_at_a_declared_change() {
    let state = ContextState::default();
    state.cold_note("s", "b", "first b");
    state.cold_note("s", "a", "only a");
    state.cold_note("s", "b", "second b");
    state.cold_note("s", "b", "first b");
    let (req, class, cold) = build(&state, &["view 1", "raw"], &[0]);
    assert_eq!(class, Class::First);
    assert_eq!(cold, vec![0, 1]);
    assert_eq!(
        req.messages[1].text(),
        "<harness kind=\"a\">only a</harness>\n<harness kind=\"b\">first b</harness>\n<harness kind=\"b\">second b</harness>"
    );
    assert_eq!(req.messages[1].origin, Some(MessageOrigin::Generated));

    // Undeclared note change is held back until `declare(..., "lcm_apply")`.
    let state = ContextState::default();
    state.cold_note("s", "history_lookup", "lookup v1");
    let (first, _, _) = build(&state, &["view", "a"], &[0]);
    state.clear_cold_notes("s");
    state.cold_note("s", "history_lookup", "lookup v2");
    let (held, class, _) = build(&state, &["view", "a", "b"], &[0]);
    assert_eq!(class, Class::Append);
    assert_eq!(held.messages[..3], first.messages[..3]);
    assert!(held.messages[1].text().contains("lookup v1"));

    state.declare(Some("s"), "lcm_apply");
    let (applied, class, _) = build(&state, &["new view", "b"], &[0]);
    assert_eq!(class, Class::ColdChange);
    assert!(applied.messages[1].text().contains("lookup v2"));
    let (stable, class, _) = build(&state, &["new view", "b", "c"], &[0]);
    assert_eq!(class, Class::Append);
    assert_eq!(stable.messages[1], applied.messages[1]);
}

#[test]
fn request_carries_no_system_message_after_the_prompt() {
    let store = bubblepaw_core::Store::in_memory().unwrap();
    let session = store.create_session("harness view").unwrap().id;
    let state = ContextState::default();
    state.cold_note(&session, "lookup", "cold text");
    state.remind(&session, "root", "inventory", "reminder text");
    let mut request = request(&["view"]);
    request.messages[0].session_id = session.clone();
    let built = state
        .build_persisted(request, &session, "root", &[0], &store, |_| Ok(()))
        .unwrap();
    assert_eq!(built.request.system_prompt, "system");
    assert_eq!(built.request.messages.len(), 3);
    assert!(
        built
            .request
            .messages
            .iter()
            .all(|m| m.role == Role::User && m.origin == Some(MessageOrigin::Generated))
    );
    assert_eq!(
        built.request.messages[0].text(),
        "<harness>\nview\n</harness>"
    );
    assert_eq!(
        built.request.messages[1].text(),
        "<harness kind=\"lookup\">cold text</harness>"
    );
    assert_eq!(
        built.request.messages[2].text(),
        "<harness kind=\"inventory\">reminder text</harness>"
    );
}
