//! Summary forks on a provider extension: only an extension that declares
//! `summary_fork` is forked, as a `summary_fork` request holding the main
//! conversation up to the cut plus one user message carrying both controls.
use anyhow::Result;
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, Provider, Role, Store, ToolCall, ToolDefinition,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::{ExtensionConfig, ExtensionProvider, ProviderRegistry, extension_provider},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const SUMMARY: &str = "# Recorded fix\nFailure remains [source-t2] [call-2].\nOpen: repair";

fn msg(session: &str, id: &str, role: Role, content: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        content: bubblepaw_core::text_blocks(content),
        ..Default::default()
    }
}

fn request(session: &str) -> ModelRequest {
    let mut messages = vec![msg(session, "source-u", Role::User, "Fix the failure")];
    for index in 1..=2 {
        let mut assistant = msg(session, &format!("source-a{index}"), Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: format!("call-{index}"),
            name: "js".into(),
            arguments: json!({}),
        });
        let mut tool = msg(session, &format!("source-t{index}"), Role::Tool, "result");
        tool.tool_call_id = Some(format!("call-{index}"));
        messages.extend([assistant, tool]);
    }
    messages.push(msg(session, "source-later", Role::User, "FUTURE"));
    let js = ToolDefinition {
        name: "js".into(),
        description: "Frozen js declaration".into(),
        input_schema: json!({"type":"object"}),
        read_only: false,
        approval: Default::default(),
    };
    ModelRequest {
        model: "p/code-model".into(),
        system_prompt: "Frozen original opening instructions".into(),
        messages,
        tools: vec![js],
        max_output_tokens: Some(8000),
        session_id: session.into(),
        ..Default::default()
    }
}

fn extension(capabilities: Option<Value>, log: &std::path::Path) -> ExtensionProvider {
    extension_provider(ExtensionConfig {
        id: "fake".into(),
        command: env!("CARGO_BIN_EXE_bubblepaw-fake-extension").into(),
        args: capabilities
            .map(|v| vec![format!("--capabilities={v}")])
            .unwrap_or_default(),
        env: [
            ("BP_FAKE_REPLY".into(), SUMMARY.into()),
            ("BP_FAKE_STEP_LOG".into(), log.display().to_string()),
        ]
        .into(),
        ..Default::default()
    })
}

async fn fork(capabilities: Option<Value>) -> Result<(Result<()>, Vec<Value>)> {
    let directory = tempfile::tempdir()?;
    let log = directory.path().join("steps.jsonl");
    let store = Store::in_memory()?;
    let session = store.create_session("Fork extension")?.id;
    let request = request(&session);
    let registry = Arc::new(ProviderRegistry::new(
        "p",
        Arc::new(extension(capabilities, &log)),
    ));
    registry.set_usage_store(store.clone());
    store
        .cache_accounting()
        .context
        .build(request.clone(), &session, "root", &[]);
    registry
        .generate(request.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models(request.model.clone()),
        retry_base_delay: Duration::ZERO,
    };
    let models = HttpEpisodeModels::from_registry(cfg, registry.clone(), None)?;
    models.record_fork_context(&session, &request, &[]);
    let outcome = models
        .summarize_fork(
            SummaryInput {
                focus: None,
                session_id: session,
                span_text: "unused".into(),
                first: 0,
                last: 4,
                users: "(none)".into(),
                episode: 1,
                episode_tokens: 2000,
                list_tokens: 300,
                list: String::new(),
                running: false,
                leaving: String::new(),
                leaving_text: String::new(),
                archive_tokens: 700,
                archive: String::new(),
            },
            EpisodeFork {
                request,
                first_message_id: "source-u".into(),
                last_message_id: "source-t2".into(),
                provider: registry,
                max_request_bytes: 2 * 1024 * 1024,
                context_window: Some(200_000),
                output_reserve_tokens: 4000,
                dispatched: true,
            },
        )
        .await
        .map(|_| ());
    let logged = std::fs::read_to_string(log)?
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    Ok((outcome, logged))
}

#[tokio::test]
async fn an_extension_declaring_summary_fork_is_forked_and_without_it_never_forked() -> Result<()> {
    let (outcome, logged) = fork(Some(
        json!({"summary_fork":true,"input_overhead_tokens":4000}),
    ))
    .await?;
    outcome?;
    assert!(logged[0]["method"] == "step" && logged[1]["method"] == "summary_fork");
    let (main, branch) = (&logged[0]["params"], &logged[1]["params"]);
    let ids = |params: &Value| -> Vec<String> {
        params["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap_or("").to_owned())
            .collect()
    };
    let mut expected = ids(main);
    expected.truncate(5);
    expected.push(String::new());
    assert!(ids(branch) == expected && branch["session_id"] == main["session_id"]);
    let last = branch["messages"].as_array().unwrap().last().unwrap();
    let control = last["content"].as_str().unwrap();
    let (first, second) = (
        control.find("SPAN MEMORY BRANCH").unwrap(),
        control.find("HOST SUMMARY RETURN CONTROL").unwrap(),
    );
    assert!(
        last["role"] == "user"
            && first < second
            && control.contains("Cite messages by number, never by a position or an id.")
            && control.contains(
                "Numbers of these messages:\n0 user\n1 assistant: js\n2 result\n3 assistant: js\n4 result"
            )
            && !control.contains("FUTURE")
    );

    let (_outcome, logged_no_fork) = fork(None).await?;
    assert!(logged_no_fork.iter().all(|line| line["method"] == "step"));
    Ok(())
}
