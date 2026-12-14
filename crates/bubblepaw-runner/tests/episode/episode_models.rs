use anyhow::Result;
use async_trait::async_trait;
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use bubblepaw_core::{
    CancellationToken, ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind,
    ReasoningEffort, StreamCallback, Usage,
};
use bubblepaw_core::{Harness, HarnessConfig, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::episode_models::*;
use bubblepaw_runner::trace::{JsonlTrace, TraceConfig};
use bubblepaw_runner::{
    episode_worker::EpisodeWorker,
    summarization::{SummarizingContext, SummaryConfig},
};
use bubblepaw_runner::{
    model_roles::ModelRoles,
    provider::{ProviderEndpoints, ProviderKeys, ProviderRegistry},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct NoProvider;
#[async_trait]
impl Provider for NoProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        panic!("Unexpected main provider call")
    }
}
type Replies = Arc<Mutex<VecDeque<(StatusCode, Value)>>>;
struct FakeModels {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    replies: Replies,
}
async fn serve(replies: Vec<(StatusCode, Value)>) -> Arc<FakeModels> {
    Arc::new(FakeModels {
        requests: Arc::default(),
        replies: Arc::new(Mutex::new(replies.into())),
    })
}
impl FakeModels {
    fn reply(&self) -> Result<Value> {
        let (status, payload) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("Unplanned model call");
        if status.is_success() {
            return Ok(payload);
        }
        let error = anyhow::Error::new(
            ProviderError::new(
                if status == StatusCode::TOO_MANY_REQUESTS {
                    ProviderErrorKind::RateLimit { resets_at: None }
                } else if status.is_server_error() {
                    ProviderErrorKind::Transient
                } else {
                    ProviderErrorKind::Fatal
                },
                "fixture failure",
            )
            .with_published(payload["published"].as_bool().unwrap_or(false)),
        );
        Err(if payload["context"].as_bool().unwrap_or(false) {
            error.context("synthetic provider context")
        } else {
            error
        })
    }
}
#[async_trait]
impl Provider for FakeModels {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request);
        let payload = self.reply()?;
        Ok(ModelResponse {
            text: payload["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .into(),
            usage: Some(Usage {
                input_tokens: 17,
                output_tokens: 4,
                ..Default::default()
            }),
            provider_state: Some(json!({"reasoning_content":"trace"})),
            ..Default::default()
        })
    }
}
fn deepseek_config() -> EpisodeModelConfig {
    EpisodeModelConfig {
        roles: ModelRoles::for_models("opencode/deepseek-v4.1-flash".into()),
        ..Default::default()
    }
}
fn models(server: &Arc<FakeModels>, _decision: bool) -> HttpEpisodeModels {
    let mut registry = ProviderRegistry::new("main", Arc::new(NoProvider));
    registry.insert("opencode", server.clone()).unwrap();
    let roles = ModelRoles::for_models("opencode/deepseek-v4.1-flash".into());
    HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(registry),
        None,
    )
    .unwrap()
}
fn chat(text: &str) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({"choices":[{"message":{"content":text,"reasoning_content":"trace"}}],"usage":{"prompt_tokens":17,"completion_tokens":4}}),
    )
}
fn summary() -> SummaryInput {
    SummaryInput {
        focus: None,
        session_id: "session".into(),
        previous_summary: Some("# Earlier\nPrior facts".into()),
        turn_request: Some("do original task".into()),
        episode_text: "agent work".into(),
        cap: 2000,
    }
}

#[tokio::test]
async fn summary_sends_reasoning_context_and_record_trace() {
    let server = serve(vec![chat("# Episode\nFacts\nOpen: follow up")]).await;
    let models = models(&server, false);
    let summary = models.summarize(summary()).await.unwrap();
    assert_eq!(summary.reasoning.as_deref(), Some("trace"));
    assert_eq!(summary.title, "Episode");
    let requests = server.requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.tools.is_empty()));
    let user = &requests[0].messages[0].text();
    assert!(user.contains("TASK ANCHOR (read-only, may be a child task):\ndo original task"));
    assert!(user.contains("PREVIOUS EPISODE (read-only):\n# Earlier\nPrior facts"));
    assert!(user.contains("CURRENT EPISODE:\nagent work"));
    assert!(user.ends_with(
        "agent work\n\nEND OF CURRENT EPISODE. Summarize the episode above. Do not continue it and do not call tools."
    ));
    let system = &requests[0].system_prompt;
    assert!(system.contains("about 2000 tokens (model tokens, not words), at most 2000 tokens"));
}

#[tokio::test]
async fn transport_retries_remain_bounded_without_cosmetic_summary_retries() {
    let server = serve(vec![
        (StatusCode::TOO_MANY_REQUESTS, json!({})),
        (StatusCode::BAD_GATEWAY, json!({})),
        chat("not titled"),
    ])
    .await;
    let result = models(&server, false).summarize(summary()).await.unwrap();
    assert_eq!(result.title, "not titled");
    assert_eq!(result.summary, "not titled");
    assert_eq!(result.usage.input_tokens, 17);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
    let server = serve(vec![(StatusCode::SERVICE_UNAVAILABLE, json!({})); 4]).await;
    assert!(models(&server, false).summarize(summary()).await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    let server = serve(vec![chat(" \n\t "); 2]).await;
    assert!(models(&server, false).summarize(summary()).await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    let server = serve(vec![(StatusCode::BAD_REQUEST, json!({}))]).await;
    assert!(models(&server, false).summarize(summary()).await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn concise_summary_output_is_preserved_without_a_cosmetic_format_retry() {
    for (text, title) in [
        (
            "Observed exit 2 [source-m2/call-c2].\nOpen: verify persistence.",
            "Observed exit 2 [source-m2/call-c2].",
        ),
        (
            "One line of useful evidence.",
            "One line of useful evidence.",
        ),
        (
            "  # Valid heading\nBody with exact IDs.\n  ",
            "Valid heading",
        ),
    ] {
        let server = serve(vec![chat(text)]).await;
        let result = models(&server, false).summarize(summary()).await.unwrap();
        assert_eq!(result.title, title);
        assert_eq!(result.summary, text);
        assert_eq!(result.usage.input_tokens, 17);
        assert_eq!(result.reasoning.as_deref(), Some("trace"));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
    let text = "測".repeat(500);
    let server = serve(vec![chat(&text)]).await;
    let result = models(&server, false).summarize(summary()).await.unwrap();
    assert_eq!(result.title.chars().count(), 120);
    assert_eq!(result.summary, text);
}

#[tokio::test]
async fn recorded_protocol_replies_and_attempted_actions_are_not_episode_memory() {
    for text in [
        "\n\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"js\">\n<｜DSML｜ parameter name=\"code\" string=\"true\">const a = await tools.read({path: \"crates/bubblepaw-core/src/provider_ext.rs\", startLine: 1, lineCount: 200});\nreturn a.content;</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>",
        "\n\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"poll\" id=\"call_00_poll1\">\n{\"handle\":\"process:pending\",\"yieldMs\":30000}\n</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>",
        "```javascript\nconst r = await tools.poll({handle:'process:pending'});\nreturn r;\n```",
        "{\"name\":\"read\",\"arguments\":{\"path\":\"source.rs\"}}",
        "# \nThe title is empty.",
        "# Heading only",
    ] {
        let server = serve(vec![chat(text)]).await;
        let error = models(&server, false)
            .summarize(summary())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("invalid episode memory"));
        let usage = ProviderError::of(&error).unwrap().usage.as_ref().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (17, 4));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
    let text =
        "The provider emitted `<｜DSML｜ calls>` as text; no tool ran. Open: inspect the response.";
    let server = serve(vec![chat(text)]).await;
    assert_eq!(
        models(&server, false)
            .summarize(summary())
            .await
            .unwrap()
            .summary,
        text
    );
}

/// Shapes Flash produced in the 8k py-textkit qualification run (2026-10-19),
/// plus the other protocol and renderer forms, each after a prose lead-in.
#[tokio::test]
async fn embedded_markup_after_prose_is_rejected_and_traced_with_its_reason() {
    let lead = "Step 2 verified (11 tests OK). Now step 3.\n\n";
    for (shape, reason) in [
        (
            "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"js\">",
            "tool_protocol_output",
        ),
        (
            "<｜DSML｜ calls>read</｜DSML｜ calls>",
            "tool_protocol_output",
        ),
        ("<||DSML|| invoke name=\"js\">", "tool_protocol_output"),
        ("<dsml:calls>read</dsml:calls>", "tool_protocol_output"),
        ("<invoke name=\"read\">\n</invoke>", "tool_protocol_output"),
        (
            "<tool_call>{\"name\":\"read\"}</tool_call>",
            "tool_protocol_output",
        ),
        (
            "<function_calls>\n<invoke name=\"read\"/>",
            "tool_protocol_output",
        ),
        (
            "*** Begin Patch\n*** Update File: a.py\n*** End Patch",
            "tool_protocol_output",
        ),
        (
            "Tool call call_00_Zq3n (js) arguments:\n{\"code\":\"1\"}",
            "transcript_output",
        ),
        (
            "Tool call call-id (exec) arguments (12 tokens):\n{}",
            "transcript_output",
        ),
        ("Tool call ID: call-id", "transcript_output"),
        (
            "[tool output call-id, 40 chars, ok]\nresult",
            "transcript_output",
        ),
        (
            "[9553d768-b8f4-45cb-998d-d837aeebd392 Assistant]\nNext.",
            "transcript_output",
        ),
        (
            "[source c24c50c0: Typed request]\nImplement it.",
            "transcript_output",
        ),
    ] {
        let text = format!("{lead}{shape}");
        let server = serve(vec![chat(&text)]).await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trace.jsonl");
        let trace = JsonlTrace::open(TraceConfig {
            path: path.clone(),
            ..Default::default()
        })
        .unwrap();
        let mut registry = ProviderRegistry::new("main", Arc::new(NoProvider));
        registry.insert("opencode", server.clone()).unwrap();
        let models = HttpEpisodeModels::from_registry(
            deepseek_config(),
            Arc::new(registry),
            Some(trace.clone()),
        )
        .unwrap();
        let error = models.summarize(summary()).await.unwrap_err();
        assert!(
            error.to_string().contains("invalid episode memory"),
            "{shape}: {error}"
        );
        trace.flush(Duration::from_secs(2)).unwrap();
        let failed: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["record"].clone())
            .filter(|record| record["metrics"]["event"] == "episode_model_output_failed")
            .collect();
        assert_eq!(failed.len(), 1, "{shape}");
        assert_eq!(failed[0]["metrics"]["reason"], reason, "{shape}");
    }
}

#[tokio::test]
async fn markup_quoted_in_a_fence_or_code_span_remains_valid_evidence() {
    for text in [
        "# Provider fault\nThe reply was protocol text, not a call:\n\n```\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"js\">\n```\n\nNo tool ran. Open: retry.",
        "Patched `count.py` with `*** Begin Patch` and saw `Tool call ID: x` echoed.\n\n~~~text\n[tool output call-id, 40 chars, error]\n~~~\nOpen: none.",
    ] {
        let server = serve(vec![chat(text)]).await;
        let result = models(&server, false).summarize(summary()).await.unwrap();
        assert_eq!(result.summary, text);
    }
    // An unclosed fence is not a quote.
    let server = serve(vec![chat("Next:\n```\n<｜｜DSML｜｜ calls>")]).await;
    assert!(models(&server, false).summarize(summary()).await.is_err());
}

#[tokio::test]
async fn invalid_memory_uses_role_retry_and_fallback_and_keeps_every_attempt_usage() {
    let bad = serve(vec![chat("<｜DSML｜ calls>invalid</｜DSML｜ calls>")]).await;
    let good = serve(vec![chat("Done. Open: none")]).await;
    let mut registry = ProviderRegistry::new("first", bad.clone());
    registry.insert("second", good.clone()).unwrap();
    let mut roles = ModelRoles::default();
    roles.summary.models = vec!["first/flash".into(), "second/flash".into()];
    let adapter = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(registry),
        None,
    )
    .unwrap();
    let result = adapter.summarize(summary()).await.unwrap();
    assert_eq!(result.summary, "Done. Open: none");
    assert_eq!(
        (result.usage.input_tokens, result.usage.output_tokens),
        (34, 8)
    );
    assert_eq!(bad.requests.lock().unwrap().len(), 1);
    assert_eq!(good.requests.lock().unwrap().len(), 1);

    let provider = serve(vec![
        chat("<tool_call>read</tool_call>"),
        chat("Evidence retained."),
    ])
    .await;
    let mut roles = ModelRoles::for_models("single/flash".into());
    roles.summary.repeats = Some(2);
    let adapter = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(ProviderRegistry::new("single", provider.clone())),
        None,
    )
    .unwrap();
    let result = adapter.summarize(summary()).await.unwrap();
    assert_eq!(result.summary, "Evidence retained.");
    assert_eq!(result.usage.input_tokens, 34);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn role_retries_only_unpublished_provider_errors() {
    for status in [StatusCode::BAD_GATEWAY, StatusCode::TOO_MANY_REQUESTS] {
        for published in [false, true] {
            let label = format!("chat role, {status}, published={published}");
            let replies = vec![
                (status, json!({"published":published,"context":true})),
                chat("# Recovered\nBody"),
            ];
            let server = serve(replies).await;
            let result = models(&server, false)
                .summarize(summary())
                .await
                .map(|summary| summary.title);
            let calls = server.requests.lock().unwrap().len();
            let replies_left = server.replies.lock().unwrap().len();
            if published {
                let error = result.unwrap_err();
                let typed = ProviderError::of(&error).unwrap();
                assert!(typed.published, "{label}");
                assert_eq!(
                    typed.kind,
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        ProviderErrorKind::RateLimit { resets_at: None }
                    } else {
                        ProviderErrorKind::Transient
                    },
                    "{label}"
                );
                assert_eq!(calls, 1, "{label}");
                assert_eq!(replies_left, 1, "{label}");
            } else {
                assert_eq!(result.unwrap(), "Recovered", "{label}");
                assert_eq!(calls, 2, "{label}");
                assert_eq!(replies_left, 0, "{label}");
            }
        }
    }
}
#[tokio::test]
async fn length_is_guidance_without_a_size_backstop() {
    let server = serve(vec![chat(&format!("# Long\n{}", "a".repeat(20000)))]).await;
    let mut input = summary();
    input.cap = 1;
    assert!(models(&server, false).summarize(input).await.is_ok());
    let server = serve(vec![chat(&format!("# Too long\n{}", "a".repeat(65536)))]).await;
    assert!(models(&server, false).summarize(summary()).await.is_ok());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
struct MainFake {
    requests: Mutex<Vec<ModelRequest>>,
}
#[async_trait]
impl Provider for MainFake {
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let decide = request.system_prompt.contains("Allowed options:");
        self.requests.lock().unwrap().push(request);
        Ok(ModelResponse {
            text: if decide {
                "{\"choice\":\"2\"}"
            } else {
                "# Main\nMain provider facts"
            }
            .into(),
            provider_state: Some(
                json!({"adapter":"responses","items":[{"type":"reasoning","summary":[{"text":"main trace"}]}]}),
            ),
            ..Default::default()
        })
    }
}
struct MainLarge;
#[async_trait]
impl Provider for MainLarge {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: " datum".repeat(17_000),
            ..Default::default()
        })
    }
}
struct FakeHttp {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for FakeHttp {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn serve_http(replies: Vec<(StatusCode, Value)>) -> FakeHttp {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = (
        Arc::new(Mutex::new(VecDeque::from(replies))),
        requests.clone(),
    );
    async fn handler(
        State((replies, requests)): State<(Replies, Arc<Mutex<Vec<Value>>>)>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        requests.lock().unwrap().push(body);
        let (status, payload) = replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("Unplanned HTTP call");
        (status, Json(payload))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/chat/completions", post(handler))
                .with_state(state),
        )
        .await
        .unwrap();
    });
    FakeHttp {
        url,
        requests,
        task,
    }
}
fn http_models(server: &FakeHttp) -> HttpEpisodeModels {
    let mut registry = ProviderRegistry::new("main", Arc::new(NoProvider));
    ProviderEndpoints {
        opencode_base_url: Some(server.url.clone()),
        ..Default::default()
    }
    .register_with_keys(
        &mut registry,
        ProviderKeys {
            opencode: Some("fake-key".into()),
            ..Default::default()
        },
    )
    .unwrap();
    HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles: ModelRoles::for_models("opencode/deepseek-v4.1-flash".into()),
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(registry),
        None,
    )
    .unwrap()
}
#[tokio::test]
async fn actual_http_retry_exhaustion_retains_usage_without_derived_memory_and_main_harness_succeeds()
-> Result<()> {
    let replies = vec![(StatusCode::SERVICE_UNAVAILABLE, json!({})); 4];
    let server = serve_http(replies).await;
    let store = Store::in_memory()?;
    let session = store.create_session("HTTP exhausted retries")?.id;
    let provider = Arc::new(MainLarge);
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    for i in 0..3 {
        harness
            .prompt(&session, format!("request {i}"), RunOptions::default())
            .await?;
    }
    let estimator = Arc::new(SummarizingContext::new(
        store.clone(),
        provider,
        SummaryConfig::default(),
        None,
    )?);
    let worker = EpisodeWorker::new_with_config(
        store.clone(),
        Arc::new(http_models(&server)),
        estimator,
        bubblepaw_runner::episodes::EpisodeConfig {
            summary_input: bubblepaw_runner::episodes::EpisodeSummaryInput::Episode,
            ..Default::default()
        },
    )?;
    let transactions = store.storage_stats()?.transaction_count;
    assert!(worker.trigger(&session, 50, 100));
    tokio::time::timeout(Duration::from_secs(15), worker.wait_idle(&session)).await?;
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    assert!(store.context_episodes(&session)?.is_empty());
    assert!(store.context_subject_chapters(&session)?.is_empty());
    assert!(store.context_decisions(&session)?.is_empty());
    assert_eq!(store.storage_stats()?.transaction_count, transactions + 1);
    let auxiliary: Vec<_> = store
        .request_usage()?
        .into_iter()
        .filter(|row| row.kind == bubblepaw_core::RequestKind::SummaryFork)
        .collect();
    assert_eq!(auxiliary.len(), 4);
    assert!(auxiliary.iter().all(|row| row.failed));
    harness
        .prompt(&session, "main remains usable", RunOptions::default())
        .await?;
    assert_eq!(store.messages(&session)?.len(), 8);
    Ok(())
}
#[tokio::test]
async fn summary_role_resolves_and_skips_unavailable_keys() {
    use bubblepaw_runner::{model_roles::ModelRoles, provider::ProviderRegistry};
    let summary_provider = Arc::new(MainFake {
        requests: Mutex::new(Vec::new()),
    });
    let mut registry = ProviderRegistry::new("main", Arc::new(NoProvider));
    registry
        .insert("summary", summary_provider.clone())
        .unwrap();
    let mut roles = ModelRoles::for_models("summary/summary-model".into());
    roles.summary.models.insert(0, "missing/no-key".into());
    roles.summary.reasoning_effort = ReasoningEffort::High;
    let models = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            ..Default::default()
        },
        Arc::new(registry),
        None,
    )
    .unwrap();
    assert_eq!(
        models.summarize(summary()).await.unwrap().model,
        "summary-model"
    );
    assert_eq!(summary_provider.requests.lock().unwrap().len(), 1);
    assert_eq!(
        summary_provider.requests.lock().unwrap()[0].reasoning_effort,
        Some(ReasoningEffort::High)
    );
}
#[tokio::test]
async fn empty_summary_and_background_drain_failures_are_traced_with_usage() -> Result<()> {
    let server = serve(vec![chat(" \n\t "); 2]).await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("trace.jsonl");
    let trace = JsonlTrace::open(TraceConfig {
        path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let mut registry = ProviderRegistry::new("main", Arc::new(NoProvider));
    registry.insert("opencode", server.clone()).unwrap();
    let models = HttpEpisodeModels::from_registry(
        deepseek_config(),
        Arc::new(registry),
        Some(trace.clone()),
    )
    .unwrap();
    let store = Store::in_memory()?;
    let session = store.create_session("empty summary diagnostics")?.id;
    let provider = Arc::new(MainLarge);
    let harness = Harness::new(
        store.clone(),
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    for i in 0..3 {
        harness
            .prompt(&session, format!("request {i}"), RunOptions::default())
            .await?;
    }
    let estimator = Arc::new(SummarizingContext::new(
        store.clone(),
        provider,
        SummaryConfig::default(),
        None,
    )?);
    let worker = EpisodeWorker::new_with_config(
        store.clone(),
        Arc::new(models),
        estimator,
        bubblepaw_runner::episodes::EpisodeConfig {
            summary_input: bubblepaw_runner::episodes::EpisodeSummaryInput::Episode,
            ..Default::default()
        },
    )?;
    let transactions = store.storage_stats()?.transaction_count;
    assert!(worker.trigger(&session, 50, 100));
    tokio::time::timeout(Duration::from_secs(5), worker.wait_idle(&session)).await?;
    assert!(store.context_episodes(&session)?.is_empty());
    assert_eq!(store.storage_stats()?.transaction_count, transactions + 1);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    trace.flush(Duration::from_secs(2)).unwrap();
    assert_eq!(trace.status().dropped, 0);
    assert_eq!(trace.status().write_errors, 0);
    let records: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let envelope: Value = serde_json::from_str(line).unwrap();
            assert_eq!(envelope["schema_version"], 1);
            envelope["record"].clone()
        })
        .collect();
    let call = records
        .iter()
        .find(|value| value.to_string().contains("episode_model_call"))
        .unwrap()
        .to_string();
    assert!(call.contains("\"input_tokens\":17"));
    assert!(call.contains("\"output_tokens\":4"));
    assert!(call.contains("\"outcome\":\"error\""));
    let failed: Vec<_> = records
        .iter()
        .filter(|record| record["metrics"]["event"] == "episode_model_output_failed")
        .collect();
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0]["metrics"]["reason"], "empty_output");
    assert_eq!(failed[0]["metrics"]["usage"]["input_tokens"], 17);
    assert_eq!(failed[0]["metrics"]["usage"]["output_tokens"], 4);
    let drains: Vec<_> = records
        .iter()
        .filter(|record| record["metrics"]["event"] == "episode_drain_failed")
        .collect();
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0]["metrics"]["session_id"], session);
    assert_eq!(drains[0]["metrics"]["usage"]["input_tokens"], 34);
    assert_eq!(drains[0]["metrics"]["usage"]["output_tokens"], 8);
    assert!(records.iter().all(|record| record["payload"].is_null()));
    Ok(())
}

#[path = "episode_models/manual_focus.rs"]
mod manual_focus;
