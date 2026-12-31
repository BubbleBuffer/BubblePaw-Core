use anyhow::Result;
use async_trait::async_trait;
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use bubblepaw_core::{
    CancellationToken, Message, MessageOrigin, ModelRequest, ModelResponse, Provider,
    ProviderError, ProviderErrorKind, ReasoningEffort, ReasoningReplay, Role, StreamCallback,
    ToolCall, ToolDefinition,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::{ChatCompletionsProvider, ProviderRegistry, decision_error_usage},
    trace::{JsonlTrace, TraceConfig},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

#[path = "episode_forks_http/fixture.rs"]
mod fixture;
use fixture::*;

#[path = "episode_forks_http/native.rs"]
mod native;
#[path = "episode_forks_http/pressure.rs"]
mod pressure;
#[path = "episode_forks_http/routes.rs"]
mod routes;

#[tokio::test]
async fn serialized_fork_preserves_native_prefix_tools_route_and_main_continuation() -> Result<()> {
    let f = fixture(vec![
        reply("main warm"),
        reply("# Recorded fix\nFailure remains [source-t] [call-exact].\nOpen: repair"),
        reply("main continues"),
    ])
    .await?;
    let original = request();
    let saved = serde_json::to_value(&original)?;
    f.registry
        .generate(original.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let summary = models(f.registry.clone(), None)?
        .summarize_fork(input(), fork(f.registry.clone(), original.clone()))
        .await?;
    assert_eq!(
        (summary.title.as_str(), summary.usage.cache_read_tokens),
        ("Recorded fix", 400)
    );
    assert_eq!(serde_json::to_value(&original)?, saved);
    f.registry
        .generate(original.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let rows = f.wire.requests.lock().unwrap();
    let ((main_h, main), (branch_h, branch)) = (&rows[0], &rows[1]);
    for k in ["model", "tools", "reasoning_effort", "max_tokens"] {
        assert_eq!(branch[k], main[k]);
    }
    assert_eq!(branch.get("tool_choice"), main.get("tool_choice"));
    assert_eq!(
        (
            branch["reasoning_effort"].as_str(),
            branch["max_tokens"].as_i64()
        ),
        (Some("high"), Some(8000))
    );
    assert_eq!(
        main_h.get("x-opencode-session"),
        branch_h.get("x-opencode-session")
    );
    assert_eq!(branch_h["x-opencode-session"], "source-session");
    let prefix = main["messages"].as_array().unwrap();
    let messages = branch["messages"].as_array().unwrap();
    assert_eq!(
        (&messages[..prefix.len()], messages.len()),
        (prefix.as_slice(), prefix.len() + 1)
    );
    assert_eq!(messages[prefix.len()]["role"], "user");
    let control = messages[prefix.len()]["content"].as_str().unwrap();
    assert!(control.starts_with(
        "Before the older part of this chat is folded out of context, write a short plain-text report (at most about 2000 tokens)"
    ));
    // The list and the index are not the fork's business.
    assert!(!control.contains("STILL APPLIES") && !control.contains("typed"));
    assert!(!control.contains("Source mapping:"));
    assert!(messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("MIDDLE_EXACT_FAILURE exit=7"))
    }));
    assert!(!branch.to_string().contains("BOUNDED_INPUT_SENTINEL"));
    assert_eq!(
        rows[2].1, *main,
        "branch controls never mutate the main continuation"
    );
    Ok(())
}

#[tokio::test]
async fn fork_output_allowance_preserves_main_default_unless_summary_role_overrides() -> Result<()>
{
    for (main_limit, role_limit, expected) in [
        (None, None, None::<u32>),
        (Some(8000), None, Some(8000)),
        (None, Some(6000), Some(6000)),
        (Some(8000), Some(6000), Some(6000)),
    ] {
        let f = fixture(vec![reply(
            "# Source facts\nOnly selected work.\nOpen: none",
        )])
        .await?;
        let mut original = request();
        original.max_output_tokens = main_limit;
        let mut roles = ModelRoles::for_models("opencode/flash".into());
        roles.summary.max_output_tokens = role_limit;
        let m = HttpEpisodeModels::from_registry(
            EpisodeModelConfig {
                roles,
                retry_base_delay: Duration::ZERO,
            },
            f.registry.clone(),
            None,
        )?;
        let mut si = input();
        si.episode_tokens = 400;
        m.summarize_fork(si, fork(f.registry.clone(), original))
            .await?;
        let rows = f.wire.requests.lock().unwrap();
        assert_eq!(rows.len(), 1);
        let body = &rows[0].1;
        assert_eq!(
            body.get("max_tokens").and_then(Value::as_u64),
            expected.map(u64::from)
        );
        let msgs = body["messages"].as_array().unwrap();
        let control = msgs.last().unwrap()["content"].as_str().unwrap();
        assert!(control.contains("at most about 400 tokens"));
    }
    Ok(())
}

#[tokio::test]
async fn fork_mapping_preserves_typed_generated_and_child_task_provenance() -> Result<()> {
    let f = fixture(vec![reply("# Source provenance\nRecorded.\nOpen: none")]).await?;
    let mut original = request();
    original.messages[0].origin = Some(MessageOrigin::Typed);
    let mut generated = message(
        "source-generated",
        Role::User,
        "[host notice] canonical inventory unchanged",
    );
    generated.origin = Some(MessageOrigin::Generated);
    let mut child = message(
        "source-child-task",
        Role::User,
        "Continue the assigned delegated work",
    );
    child.origin = Some(MessageOrigin::ChildTask);
    original.messages.insert(1, generated);
    original.messages.insert(2, child);
    let mut si = input();
    si.last = 4;
    models(f.registry.clone(), None)?
        .summarize_fork(si, fork(f.registry.clone(), original))
        .await?;
    let rows = f.wire.requests.lock().unwrap();
    let msgs = rows[0].1["messages"].as_array().unwrap();
    let control = msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(control.contains("write a short plain-text report"));
    assert_eq!(
        msgs[2]["content"],
        "[host notice] canonical inventory unchanged"
    );
    assert_eq!(msgs[3]["content"], "Continue the assigned delegated work");
    assert!(
        msgs[..msgs.len() - 1]
            .iter()
            .all(|m| m.get("origin").is_none() && m.get("is_typed_user").is_none())
    );
    Ok(())
}

#[tokio::test]
async fn a_tool_call_in_the_report_fork_is_refused_and_asked_once_more() -> Result<()> {
    let returned = json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[{"id":"new-call","type":"function","function":{"name":"js","arguments":"{\"code\":\"throw 1\"}"}}]}}],"usage":{"prompt_tokens":111,"completion_tokens":17,"prompt_tokens_details":{"cached_tokens":100,"cache_creation_tokens":7},"completion_tokens_details":{"reasoning_tokens":12}}});
    let f = fixture(vec![returned, reply("# Memory\nRecorded.")]).await?;
    let result = models(f.registry.clone(), None)?
        .summarize_fork(input(), fork(f.registry.clone(), request()))
        .await?;
    assert_eq!(result.summary, "# Memory\nRecorded.");
    let u = result.usage;
    assert_eq!((u.input_tokens, u.output_tokens), (111 + 501, 17 + 23));
    assert_eq!(
        (u.cache_read_tokens, u.cache_creation_tokens),
        (100 + 400, 7)
    );
    let rows = f.wire.requests.lock().unwrap();
    assert_eq!(rows.len(), 2);
    let first = rows[0].1["messages"].as_array().unwrap();
    let second = rows[1].1["messages"].as_array().unwrap();
    // The first request, the model's call and the refusal of it.
    assert_eq!(second[..first.len()], first[..]);
    assert_eq!(second.len(), first.len() + 2);
    assert_eq!(second[first.len()]["tool_calls"][0]["id"], "new-call");
    assert_eq!(second[first.len() + 1]["tool_call_id"], "new-call");
    assert!(
        second[first.len() + 1]["content"]
            .as_str()
            .is_some_and(|text| text.contains("No tools in this task"))
    );
    Ok(())
}

#[tokio::test]
async fn unknown_window_still_forks_and_future_source_is_excluded() -> Result<()> {
    let f = fixture(vec![reply("# Range\nRecorded.\nOpen: none")]).await?;
    let mut source = request();
    source.messages.insert(
        0,
        message("source-old", Role::User, "OLDER_CONTEXT_SENTINEL"),
    );
    source
        .messages
        .push(message("future", Role::User, "FUTURE_EVENT_MUST_NOT_LEAK"));
    let mut captured = fork(f.registry.clone(), source);
    captured.context_window = None;
    models(f.registry.clone(), None)?
        .summarize_fork(input(), captured)
        .await?;
    let rows = f.wire.requests.lock().unwrap();
    let s = rows[0].1.to_string();
    assert!(!s.contains("FUTURE_EVENT_MUST_NOT_LEAK") && s.contains("OLDER_CONTEXT_SENTINEL"));
    let msgs = rows[0].1["messages"].as_array().unwrap();
    let sel = msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(sel.contains("write a short plain-text report") && !sel.contains("source-old"));
    assert_eq!(msgs[0]["content"], "Frozen original opening instructions");
    Ok(())
}

struct UnavailableFree(Mutex<usize>);
#[async_trait]
impl Provider for UnavailableFree {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        *self.0.lock().unwrap() += 1;
        Err(ProviderError::new(ProviderErrorKind::Auth, "free route unavailable").into())
    }
}

#[tokio::test]
async fn unsupported_fork_requires_explicit_episode_policy() -> Result<()> {
    let f = fixture(vec![reply("Explicit episode facts. Open: none.")]).await?;
    let mut captured = fork(f.registry.clone(), request());
    captured.provider = Arc::new(UnavailableFree(Mutex::new(0)));
    let adapter = models(f.registry.clone(), None)?;
    assert!(
        adapter
            .summarize_fork(input(), captured)
            .await
            .unwrap_err()
            .to_string()
            .contains("unsupported_protocol")
    );
    assert!(f.wire.requests.lock().unwrap().is_empty());
    assert_eq!(
        adapter.summarize(input()).await?.summary,
        "Explicit episode facts. Open: none."
    );
    let rows = f.wire.requests.lock().unwrap();
    assert!(
        rows.len() == 1
            && rows[0].1.get("tools").is_none()
            && rows[0].1.to_string().contains("BOUNDED_INPUT_SENTINEL")
    );
    Ok(())
}

#[tokio::test]
async fn fork_control_prompt_does_not_depend_on_session_history_tools() -> Result<()> {
    let mut prompts = Vec::new();
    for enabled in [false, true] {
        let f = fixture(vec![reply("# Fork\nStanding facts kept.\nOpen: none")]).await?;
        let mut original = request();
        let mut roles = ModelRoles::for_models("opencode/flash".into());
        roles.summary.max_output_tokens = Some(1000);
        let adapter = HttpEpisodeModels::from_registry(
            EpisodeModelConfig {
                roles,
                retry_base_delay: Duration::ZERO,
            },
            f.registry.clone(),
            None,
        )?
        .with_history_tools(enabled);
        original.max_output_tokens = Some(1000);
        adapter
            .summarize_fork(input(), fork(f.registry.clone(), original))
            .await?;
        let rows = f.wire.requests.lock().unwrap();
        let msgs = rows[0].1["messages"].as_array().unwrap();
        let control = msgs.last().unwrap()["content"].as_str().unwrap();
        assert!(control.contains("write a short plain-text report"));
        assert!(control.contains("at most about 2000 tokens"));
        assert!(!control.contains("history retrieval tools"));
        prompts.push(control.to_owned());
    }
    assert_eq!(prompts[0], prompts[1]);
    Ok(())
}
