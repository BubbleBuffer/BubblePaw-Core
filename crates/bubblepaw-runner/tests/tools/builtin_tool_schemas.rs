//! Every built-in tool advertises an object input schema.
use bubblepaw_core::{ExecutionMode, Harness, HarnessConfig, Store, ToolRegistry};
use bubblepaw_runner::{
    agent_handles::register_agent_handles,
    agents::AgentTools,
    net::{WebConfig, register_fetch_search_tools, register_research_sources},
    provider::ScriptedProvider,
    question::QuestionTools,
    todo, tools,
    wake::WakeCoordinator,
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

fn assert_object_schemas(label: &str, registry: &ToolRegistry) -> BTreeSet<String> {
    let (native, js) = (
        registry.with_execution_mode(ExecutionMode::Native),
        registry.with_execution_mode(ExecutionMode::Js),
    );
    let mut names = BTreeSet::new();
    for def in native
        .definitions()
        .into_iter()
        .chain(js.definitions())
        .chain(registry.capabilities())
    {
        assert_eq!(
            def.input_schema["type"], "object",
            "{label}: {} schema {}",
            def.name, def.input_schema
        );
        names.insert(def.name);
    }
    names
}

#[tokio::test]
async fn every_builtin_tool_input_schema_is_an_object() {
    let (root, store, mut host) = (
        tempfile::tempdir().unwrap(),
        Store::in_memory().unwrap(),
        ToolRegistry::new(),
    );
    let processes = tools::register_native_tools(&mut host, root.path(), false, &store).unwrap();
    tools::register_history_tools(&mut host, store.clone()).unwrap();
    todo::register(&mut host, store.clone()).unwrap();
    Arc::new(QuestionTools::new(
        store.clone(),
        Arc::new(WakeCoordinator::new(false, Duration::ZERO)),
        true,
    ))
    .register(&mut host)
    .unwrap();
    let mode = crate::test_support::codemode(root.path(), &mut host, &store);
    let child = Harness::new(
        store.clone(),
        Arc::new(ScriptedProvider::new("done")),
        host.read_only(),
        HarnessConfig::default(),
    );
    let agents = Arc::new(
        AgentTools::new(store, child, None)
            .with_repl(mode)
            .with_processes(processes),
    );
    agents.register(&mut host).unwrap();
    register_agent_handles(&mut host, agents).unwrap();
    let names = assert_object_schemas("host", &host);
    for expected in ["todo", "read", "exec", "question", "history_search", "js"] {
        assert!(names.contains(expected), "{expected} missing");
    }

    let (mut fetch, mut research) = (ToolRegistry::new(), ToolRegistry::new());
    register_fetch_search_tools(&mut fetch, &WebConfig::default()).unwrap();
    assert!(!assert_object_schemas("fetch/search", &fetch).is_empty());
    register_research_sources(&mut research, &WebConfig::default()).unwrap();
    assert!(!assert_object_schemas("research sources", &research).is_empty());
}
