use super::*;
use crate::{
    artifacts::ArtifactStore,
    provider::ChatCompletionsProvider,
    summarization::{SummarizingContext, SummaryConfig},
};
use bubblepaw_core::{
    Harness, HarnessConfig, MessageOrigin, Provider, Role, RunOptions, Store, ToolRegistry,
};
use serde_json::json;
use std::sync::Mutex;

#[tokio::test]
async fn real_chat_wire_keeps_inventory_notices_in_position_and_unchanged_inventory_is_quiet()
-> anyhow::Result<()> {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = seen.clone();
    let app = axum::Router::new().route("/chat/completions", axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
        let seen = captured.clone();
        async move {
            let mut seen = seen.lock().unwrap();
            let index = seen.len();
            seen.push(request);
            let message = if index < 2 {
                json!({"content":null,"reasoning_content":"native thought", "tool_calls":[{"id":format!("call-{index}"),"type":"function","function":{"name":"js","arguments":json!({"environment":"main","code":if index == 0 {"state.saved = 1; text('first');"} else {"text('second');"}}).to_string()}}]})
            } else {
                json!({"content":"done","reasoning_content":"final thought"})
            };
            axum::Json(json!({"choices":[{"message":message,"finish_reason":if index < 2 {"tool_calls"} else {"stop"}}],"usage":{"prompt_tokens":100,"completion_tokens":10}}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let directory = tempfile::tempdir()?;
    let artifacts = Arc::new(ArtifactStore::new(
        directory.path(),
        directory.path().join("artifacts"),
    )?);
    let repl = Arc::new(CodeMode::new(directory.path().to_owned(), artifacts)?);
    let notes = Arc::new(RuntimeNotes::without_processes(repl.clone()));
    let provider: Arc<dyn Provider> = Arc::new(ChatCompletionsProvider::without_key(base)?);
    let store = Store::in_memory()?;
    let session = store.create_session("inventory wire")?.id;
    let context = Arc::new(SummarizingContext::new(
        store.clone(),
        provider.clone(),
        SummaryConfig::default(),
        Some(notes.clone() as _),
    )?);
    let context = Arc::new(crate::usage::UsageContext::new(store.clone(), context));
    let mut tools = ToolRegistry::new();
    repl.register(&mut tools, &store)?;
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        tools,
        HarnessConfig {
            execution_mode: bubblepaw_core::ExecutionMode::Js,
            model: "test".into(),
            context,
            ..Default::default()
        },
    );
    let result = harness
        .prompt(&session, "Run two cells", RunOptions::default())
        .await?;
    assert_eq!(result.status, "completed", "{:?}", result.error);
    let before = store.messages(&session)?;
    let inventories = |messages: &[bubblepaw_core::Message]| {
        messages
            .iter()
            .filter(|message| {
                message
                    .text()
                    .contains("<harness kind=\"runtime_inventory\">Current volatile runtime facts")
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let notices = inventories(&before);
    // Per-step notices carry live facts only. Two synchronous cells leave
    // nothing live, so one fixed notice is published and nothing repeats.
    assert_eq!(
        notices.len(),
        1,
        "one fixed nothing-live notice, no unchanged duplicate"
    );
    assert!(
        notices.iter().all(|message| message.role == Role::User
            && message.origin == Some(MessageOrigin::Generated))
    );
    assert!(
        notices[0]
            .text()
            .contains("Runtime: no running commands, cells or agents.")
    );
    assert!(!notices[0].text().contains("\"saved\""));
    harness.release_idle_resources(&session).await?;
    assert_eq!(
        harness
            .prompt(&session, "Continue", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    assert_eq!(
        inventories(&store.messages(&session)?).len(),
        1,
        "idle cache release must not republish unchanged inventory"
    );
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let previous = requests[1]["messages"].as_array().unwrap();
        let next = requests[2]["messages"].as_array().unwrap();
        assert_eq!(&next[..previous.len()], previous.as_slice());
        assert_eq!(
            next.iter()
                .filter(|message| message["role"] == "system")
                .count(),
            1
        );
        assert_eq!(
            next.iter()
                .filter(|message| message["role"] == "tool")
                .count(),
            2
        );
        assert_eq!(
            next.iter()
                .filter_map(|message| message["tool_calls"].as_array())
                .flatten()
                .count(),
            2
        );
    }
    let child = store
        .create_session_with_parent("child inventory", Default::default(), Some(&session))?
        .id;
    assert_eq!(
        harness
            .prompt(&child, "Child task", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    let child_notices = inventories(&store.messages(&child)?);
    assert_eq!(child_notices.len(), 1);
    assert!(
        child_notices[0]
            .text()
            .contains("Runtime: no running commands, cells or agents.")
    );
    assert!(!child_notices[0].text().contains("\"saved\""));
    repl.shutdown().await;
    let fresh_repl = Arc::new(CodeMode::new(
        directory.path().to_owned(),
        Arc::new(ArtifactStore::new(
            directory.path(),
            directory.path().join("fresh"),
        )?),
    )?);
    let fresh_context = Arc::new(SummarizingContext::new(
        store.clone(),
        provider.clone(),
        SummaryConfig::default(),
        Some(Arc::new(RuntimeNotes::without_processes(fresh_repl.clone())) as _),
    )?);
    let fresh_context = Arc::new(crate::usage::UsageContext::new(
        store.clone(),
        fresh_context,
    ));
    let restarted = Harness::new(
        store.clone(),
        provider,
        ToolRegistry::new(),
        HarnessConfig {
            execution_mode: bubblepaw_core::ExecutionMode::Js,
            model: "test".into(),
            context: fresh_context,
            ..Default::default()
        },
    );
    assert_eq!(
        restarted
            .prompt(&session, "Resume", RunOptions::default())
            .await?
            .status,
        "completed"
    );
    let notices = inventories(&store.messages(&session)?);
    // The restart seeds from the stored notice, so unchanged live facts stay quiet.
    assert_eq!(
        notices.len(),
        1,
        "restart must not republish the fixed notice"
    );
    assert!(
        notices
            .last()
            .unwrap()
            .text()
            .contains("Runtime: no running commands, cells or agents.")
    );
    assert!(!notices.last().unwrap().text().contains("\"saved\""));
    fresh_repl.shutdown().await;
    server.abort();
    Ok(())
}
