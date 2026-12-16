use crate::support::unstamped_message;
use bubblepaw_core::{
    CacheAccounting, ContextClassification as Class, ContextState, ModelRequest, Observation,
    ObservationMode, ObservationRecord, ObservationScope, ObservationSink, RequestKind, Role,
    ToolDefinition, Usage, WireShape,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn request(contents: &[&str]) -> ModelRequest {
    ModelRequest {
        system_prompt: "system".into(),
        messages: contents
            .iter()
            .map(|s| unstamped_message("session", "id", Role::User, s))
            .collect(),
        ..ModelRequest::default()
    }
}
fn tool(schema: Value) -> ToolDefinition {
    ToolDefinition {
        name: "tool".into(),
        description: "description".into(),
        input_schema: schema,
        read_only: false,
        approval: Default::default(),
    }
}

#[test]
fn classifies_tier_changes_disabled_tools_and_explicit_declarations() {
    let state = ContextState::default();
    let build = |r, idx: &[usize]| state.build(r, "s", "root", idx).record;
    assert_eq!(
        build(request(&["cold", "a"]), &[0]).classification,
        Class::First
    );
    assert_eq!(
        build(request(&["cold", "a", "b"]), &[0]).classification,
        Class::Append
    );
    assert_eq!(
        build(request(&["cold", "a", "x"]), &[0]).classification,
        Class::HistoryRewrite {
            first_differing_index: 1
        }
    );
    assert_eq!(
        build(request(&["new cold", "a"]), &[0]).classification,
        Class::ColdChange
    );

    let mut r = request(&["new cold", "a"]);
    r.tools.push(tool(json!({"type":"object"})));
    state.declare(Some("s"), "tools_reloaded");
    let frozen = build(r.clone(), &[0]);
    assert_eq!(frozen.classification, Class::FrozenChange);
    assert!(frozen.declared);

    r.disabled_tools = std::mem::take(&mut r.tools);
    assert_eq!(build(r.clone(), &[0]).classification, Class::FrozenChange);
    assert_eq!(build(r.clone(), &[0]).classification, Class::Append);

    // Non-prefix metadata (model/max_output_tokens) remains an Append.
    r.model = "another route".into();
    r.max_output_tokens = Some(123);
    assert_eq!(build(r, &[0]).classification, Class::Append);

    // Session lineages remain independent across release_session.
    assert_eq!(
        state
            .build(request(&["child"]), "child", "root", &[])
            .record
            .classification,
        Class::First
    );
    state.release_session("s");
    assert_eq!(build(request(&["cold"]), &[]).classification, Class::First);
    assert_eq!(
        state
            .build(request(&["child", "more"]), "child", "root", &[])
            .record
            .classification,
        Class::Append
    );
}

#[test]
fn canonical_content_ignores_metadata_sorts_keys_and_isolates_declarations() {
    let state = ContextState::default();
    let mut a = request(&["a"]);
    a.tools.push(tool(
        serde_json::from_str(r#"{"z":{"b":2,"a":1},"a":0}"#).unwrap(),
    ));
    a.messages[0].provider_state =
        Some(serde_json::from_str(r#"{"z":2,"a":{"b":2,"a":1}}"#).unwrap());
    let first = state.build(a.clone(), "s", "root", &[]).record;
    let mut b = a;
    b.tools[0].input_schema = serde_json::from_str(r#"{"a":0,"z":{"a":1,"b":2}}"#).unwrap();
    b.messages[0].provider_state =
        Some(serde_json::from_str(r#"{"a":{"a":1,"b":2},"z":2}"#).unwrap());
    b.messages[0].id = "new id".into();
    b.messages[0].created_at = "new timestamp".into();
    b.tools[0].read_only = true;
    let second = state.build(b.clone(), "s", "root", &[]).record;
    assert_eq!(first.frozen, second.frozen);
    assert_eq!(first.history, second.history);
    assert_eq!(second.classification, Class::Append);

    // Legacy finish calls cannot consume tier declarations.
    let cache = CacheAccounting::default();
    cache.context.build(request(&["a"]), "s", "root", &[]);
    let shape = WireShape {
        provider: "p".into(),
        model: "m".into(),
        ..WireShape::from_body(&json!({"messages":["a"]}), "messages", 64)
    };
    cache.start("first", "s", RequestKind::Main, shape.clone(), vec![]);
    cache
        .finish("first", Some(&Usage::default()), None, true)
        .unwrap();
    cache.declare(Some("s"), "lcm_apply");
    cache.start("legacy", "s", RequestKind::Main, shape, vec![]);
    cache
        .finish("legacy", Some(&Usage::default()), None, true)
        .unwrap();
    let changed = cache
        .context
        .build(request(&["b"]), "s", "root", &[])
        .record;
    assert!(changed.declared && changed.declaration_reason.as_deref() == Some("lcm_apply"));
}

#[derive(Default)]
struct Sink(Mutex<Vec<ObservationRecord>>);
impl ObservationSink for Sink {
    fn record(&self, record: ObservationRecord) {
        self.0.lock().unwrap().push(record);
    }
}
#[test]
fn context_observation_contains_only_metadata_in_contents_mode() {
    let sink = Arc::new(Sink::default());
    let observer = Observation {
        sink: sink.clone(),
        mode: ObservationMode::Contents,
        max_payload_bytes: 1000,
    };
    let built = ContextState::default().build(request(&["private content"]), "s", "root", &[]);
    observer.context_built(
        ObservationScope {
            session_id: "s".into(),
            ..Default::default()
        },
        &built.record,
    );
    let records = sink.0.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, "context_built");
    assert!(records[0].payload.is_none());
    assert!(!records[0].metrics.to_string().contains("private content"));
    assert_eq!(records[0].metrics["classification"]["kind"], "first");
}
