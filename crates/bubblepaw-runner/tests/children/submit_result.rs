//! Required results through native dispatch path and delegate consumer.
use bubblepaw_core::{Harness, Role, Store, ToolCall, ToolRegistry};
use bubblepaw_runner::{
    delegate::{self, DelegateRun, assignment::Assignment, ledger::Ledger, routing::RouteChoice},
    provider::{ScriptedProvider, ScriptedStep},
};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn native_delegate_consumes_submitted_report_and_runs_acceptance_check() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::in_memory().unwrap();
    let report =
        json!({"status":"done","summary":"reported","checks_claimed":[],"open_questions":[]});
    let call = ToolCall {
        id: "final-report".into(),
        name: "submit_result".into(),
        arguments: report.clone(),
    };
    let provider = ScriptedProvider::with_steps(
        vec![ScriptedStep::Calls { calls: vec![call] }],
        "unexpected",
    );
    let harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(provider),
        ToolRegistry::new(),
        Default::default(),
    ));
    let mut ledger = Ledger::open(&root.path().join("ledger.db")).unwrap();
    let req = DelegateRun {
        assignment: Assignment::parse("+++\ncategory = \"research\"\nchecks = [\"exit 0\"]\nroute = { class = \"small\" }\n+++\nReport completion.\n").unwrap(),
        route: RouteChoice { model: "scripted".into(), class: Some("small".into()), reason: "test".into() },
        workspace: root.path().to_owned(), title: "native delegate".into(), strategy: Default::default(), events: None, collector: None,
    };
    let result = delegate::run(harness, &store, &mut ledger, req)
        .await
        .unwrap();
    assert!(
        result.status == "accepted" && result.summary == "reported" && result.checks.len() == 1
    );
    let msgs = store.messages(&result.session_id).unwrap();
    assert!(msgs.iter().any(|m| {
        m.tool_calls
            .iter()
            .any(|c| c.name == "submit_result" && c.arguments == report)
    }));
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::User && m.text().contains("call `submit_result`"))
    );
}
