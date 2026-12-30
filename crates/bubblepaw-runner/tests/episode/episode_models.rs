use anyhow::Result;
use async_trait::async_trait;
use axum::http::StatusCode;
use bubblepaw_core::{
    CancellationToken, ModelRequest, ModelResponse, Provider, ProviderError, ProviderErrorKind,
    ReasoningEffort, StreamCallback, Usage,
};
use bubblepaw_runner::{
    episode_models::*,
    model_roles::ModelRoles,
    provider::ProviderRegistry,
    trace::{JsonlTrace, TraceConfig},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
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
fn serve(replies: Vec<(StatusCode, Value)>) -> Arc<FakeModels> {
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
        let kind = if status == StatusCode::TOO_MANY_REQUESTS {
            ProviderErrorKind::RateLimit { resets_at: None }
        } else if status.is_server_error() {
            ProviderErrorKind::Transient
        } else {
            ProviderErrorKind::Fatal
        };
        let err = anyhow::Error::new(
            ProviderError::new(kind, "fixture failure")
                .with_published(payload["published"].as_bool().unwrap_or(false)),
        );
        Err(if payload["context"].as_bool().unwrap_or(false) {
            err.context("synthetic provider context")
        } else {
            err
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

fn cfg_roles(model: &str) -> EpisodeModelConfig {
    EpisodeModelConfig {
        roles: ModelRoles::for_models(model.into()),
        retry_base_delay: Duration::ZERO,
    }
}
fn models_with(server: &Arc<FakeModels>, trace: Option<JsonlTrace>) -> HttpEpisodeModels {
    let mut reg = ProviderRegistry::new("main", Arc::new(NoProvider));
    reg.insert("opencode", server.clone()).unwrap();
    HttpEpisodeModels::from_registry(
        cfg_roles("opencode/deepseek-v4.1-flash"),
        Arc::new(reg),
        trace,
    )
    .unwrap()
}
fn models(server: &Arc<FakeModels>) -> HttpEpisodeModels {
    models_with(server, None)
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
        span_text: "agent work".into(),
        first: 0,
        last: 3,
        users: "- (message 0) Fix it".into(),
        episode: 1,
        episode_tokens: 2000,
        list_tokens: 300,
        list: String::new(),
        running: false,
        leaving: String::new(),
        leaving_text: String::new(),
        archive_tokens: 700,
        archive: String::new(),
        fork_end: 3,
        notes: false,
    }
}
fn open_trace(dir: &Path) -> (std::path::PathBuf, JsonlTrace) {
    let path = dir.join("trace.jsonl");
    let trace = JsonlTrace::open(TraceConfig {
        path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    (path, trace)
}

#[tokio::test]
async fn summary_sends_reasoning_context_and_record_trace() {
    let server = serve(vec![chat("# Episode\nFacts\nOpen: follow up")]);
    let s = models(&server).summarize(summary()).await.unwrap();
    assert_eq!(
        (s.reasoning.as_deref(), s.title.as_str()),
        (Some("trace"), "Episode")
    );
    let reqs = server.requests.lock().unwrap();
    assert!(reqs.iter().all(|r| r.tools.is_empty()));
    let user = reqs[0].messages[0].text();
    assert!(user.contains("SPAN TO SUMMARIZE:\nagent work"));
    assert!(user.ends_with(
        "END OF SPAN. Summarize the span above. Do not continue it and do not call tools."
    ));
    let system = &reqs[0].system_prompt;
    assert!(system.contains("Messages 0-3 are leaving the live context"));
    assert!(system.contains("Progress report 1, at most about 2000 tokens"));
    assert!(system.contains("- (message 0) Fix it"));
    assert!(system.contains("=== STILL APPLIES ==="));
    assert!(!system.contains("3. Episodes"));
    assert!(!system.contains("still being worked on"));
}

#[tokio::test]
async fn transport_retries_remain_bounded_without_cosmetic_summary_retries() {
    let s1 = serve(vec![
        (StatusCode::TOO_MANY_REQUESTS, json!({})),
        (StatusCode::BAD_GATEWAY, json!({})),
        chat("not titled"),
    ]);
    let res = models(&s1).summarize(summary()).await.unwrap();
    assert_eq!(
        (
            res.title.as_str(),
            res.summary.as_str(),
            res.usage.input_tokens
        ),
        ("not titled", "not titled", 17)
    );
    assert_eq!(s1.requests.lock().unwrap().len(), 3);
    for (replies, calls) in [
        (vec![(StatusCode::SERVICE_UNAVAILABLE, json!({})); 4], 4),
        (vec![chat(" \n\t "); 2], 2),
        (vec![(StatusCode::BAD_REQUEST, json!({}))], 1),
    ] {
        let s = serve(replies);
        assert!(models(&s).summarize(summary()).await.is_err());
        assert_eq!(s.requests.lock().unwrap().len(), calls);
    }
}

#[tokio::test]
async fn invalid_memory_uses_role_retry_and_fallback_and_keeps_every_attempt_usage() {
    let bad = serve(vec![chat("<｜DSML｜ calls>invalid</｜DSML｜ calls>")]);
    let good = serve(vec![chat("Done. Open: none")]);
    let mut reg = ProviderRegistry::new("first", bad.clone());
    reg.insert("second", good.clone()).unwrap();
    let mut roles = ModelRoles::default();
    roles.summary.models = vec!["first/flash".into(), "second/flash".into()];
    let adapter = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(reg),
        None,
    )
    .unwrap();
    let res = adapter.summarize(summary()).await.unwrap();
    assert_eq!(
        (
            res.summary.as_str(),
            res.usage.input_tokens,
            res.usage.output_tokens
        ),
        ("Done. Open: none", 34, 8)
    );
    assert_eq!(
        (
            bad.requests.lock().unwrap().len(),
            good.requests.lock().unwrap().len()
        ),
        (1, 1)
    );

    let prov = serve(vec![
        chat("<tool_call>read</tool_call>"),
        chat("Evidence retained."),
    ]);
    let mut roles = ModelRoles::for_models("single/flash".into());
    roles.summary.repeats = Some(2);
    let adapter = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            retry_base_delay: Duration::ZERO,
        },
        Arc::new(ProviderRegistry::new("single", prov.clone())),
        None,
    )
    .unwrap();
    let res = adapter.summarize(summary()).await.unwrap();
    assert_eq!(
        (
            res.summary.as_str(),
            res.usage.input_tokens,
            prov.requests.lock().unwrap().len()
        ),
        ("Evidence retained.", 34, 2)
    );
}

#[tokio::test]
async fn role_retries_only_unpublished_provider_errors() {
    for (status, published, kind) in [
        (StatusCode::BAD_GATEWAY, false, ProviderErrorKind::Transient),
        (StatusCode::BAD_GATEWAY, true, ProviderErrorKind::Transient),
        (
            StatusCode::TOO_MANY_REQUESTS,
            false,
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            true,
            ProviderErrorKind::RateLimit { resets_at: None },
        ),
    ] {
        let s = serve(vec![
            (status, json!({"published":published,"context":true})),
            chat("# Recovered\nBody"),
        ]);
        let res = models(&s).summarize(summary()).await.map(|r| r.title);
        let (calls, left) = (
            s.requests.lock().unwrap().len(),
            s.replies.lock().unwrap().len(),
        );
        if published {
            let typed = ProviderError::of(&res.unwrap_err()).unwrap().clone();
            assert!(typed.published && typed.kind == kind && calls == 1 && left == 1);
        } else {
            assert!(res.unwrap() == "Recovered" && calls == 2 && left == 0);
        }
    }
}

#[tokio::test]
async fn length_is_guidance_without_a_size_backstop() {
    let mut input = summary();
    input.episode_tokens = 1;
    let s1 = serve(vec![chat(&format!("# Long\n{}", "a".repeat(20000)))]);
    assert!(models(&s1).summarize(input).await.is_ok());
    let s2 = serve(vec![chat(&format!("# Too long\n{}", "a".repeat(65536)))]);
    assert!(models(&s2).summarize(summary()).await.is_ok());
    assert_eq!(s2.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn summary_role_resolves_and_skips_unavailable_keys() {
    let prov = serve(vec![chat("# Main\nMain provider facts")]);
    let mut reg = ProviderRegistry::new("main", Arc::new(NoProvider));
    reg.insert("summary", prov.clone()).unwrap();
    let mut roles = ModelRoles::for_models("summary/summary-model".into());
    roles.summary.models.insert(0, "missing/no-key".into());
    roles.summary.reasoning_effort = ReasoningEffort::High;
    let m = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles,
            ..Default::default()
        },
        Arc::new(reg),
        None,
    )
    .unwrap();
    assert_eq!(m.summarize(summary()).await.unwrap().model, "summary-model");
    let reqs = prov.requests.lock().unwrap();
    assert_eq!(
        (reqs.len(), reqs[0].reasoning_effort),
        (1, Some(ReasoningEffort::High))
    );
}

#[tokio::test]
async fn summary_request_uses_episode_archive_prompt_regardless_of_history_tools() -> Result<()> {
    let mut input = summary();
    input.leaving = "1-2".into();
    input.archive = "### Earlier\n- old fact [E1, messages 2-3]".into();
    let default_server = serve(vec![chat("# Episode\nStanding facts kept.\nOpen: none")]);
    models(&default_server).summarize(input.clone()).await?;
    let default_system = default_server.requests.lock().unwrap()[0]
        .system_prompt
        .clone();
    assert!(default_system.contains("3. Episodes 1-2 leave the context now"));
    assert!(default_system.contains("=== ARCHIVE ===\n<the whole index>"));
    assert!(!default_system.contains("history retrieval tools"));
    assert!(!default_system.contains("history_read and history_search are available"));

    let with_tools_server = serve(vec![chat("# Episode\nStanding facts kept.\nOpen: none")]);
    let mut reg = ProviderRegistry::new("main", Arc::new(NoProvider));
    reg.insert("summary", with_tools_server.clone())?;
    let with_tools = HttpEpisodeModels::from_registry(
        EpisodeModelConfig {
            roles: ModelRoles::for_models("summary/summary-model".into()),
            ..Default::default()
        },
        Arc::new(reg),
        None,
    )?
    .with_history_tools(true);
    with_tools.summarize(input).await?;
    let tools_system = with_tools_server.requests.lock().unwrap()[0]
        .system_prompt
        .clone();
    assert_eq!(tools_system, default_system);
    Ok(())
}

#[path = "episode_models/manual_focus.rs"]
mod manual_focus;
#[path = "episode_models/validation.rs"]
mod validation;
