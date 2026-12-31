use crate::config::{EffectiveConfig, LoadOptions, Override};
use crate::episode_models::{EpisodeModelConfig, HttpEpisodeModels};
use crate::lcm::{
    EpisodeSummaryInput, HISTORY_RETRIEVAL_INSTRUCTION, LcmConfig, SummaryConfig, id, now,
};
use crate::lcm_context::{LcmContext, built_after_prepare, has_inventory, prepare_main};
use crate::model_roles::ModelRoles;
use crate::provider::ProviderRegistry;
use crate::runtime_note::RuntimeNotes;
use crate::tools::register_history_tools;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Branch, BranchView, CacheMode, CancellationToken, Capabilities, ContextPreparation,
    ContextView, Extensions, Message, MessageOrigin, ModelInfo, ModelRequest, ModelResponse,
    Provider, Role, Store, StreamCallback, ToolContext, ToolRegistry, ToolSurface, Usage,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[path = "summarization/bound_provider_tests.rs"]
mod bound_provider_tests;
#[path = "summarization_legacy_tests.rs"]
mod legacy_tests;
#[path = "summarization_live_tests.rs"]
mod live_tests;
#[path = "summarization/three_requests_tests.rs"]
mod three_requests_tests;

struct BranchMock {
    captured: Arc<Mutex<Vec<ModelRequest>>>,
    /// The fork's reply; the fresh conversation then answers with a report.
    fork: Option<&'static str>,
}

#[async_trait]
impl Branch for BranchMock {
    fn routes(&self, model: &str) -> Vec<String> {
        vec![model.to_owned()]
    }

    fn view(&self, request: &ModelRequest, count: &dyn Fn(&Value) -> usize) -> BranchView {
        let sources: Vec<_> = request
            .messages
            .iter()
            .enumerate()
            .map(|(position, m)| {
                json!({
                    "source_id": m.id,
                    "position": position,
                    "role": m.role,
                    "origin": m.origin,
                })
            })
            .collect();
        BranchView {
            mapping: Ok(Some(json!({ "sources": sources }))),
            estimate: Ok(Some(count(&json!(request.messages)))),
        }
    }

    async fn generate_branch(
        &self,
        request: ModelRequest,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.captured.lock().unwrap().push(request);
        Ok(ModelResponse {
            text: self
                .fork
                .unwrap_or("# Auth Milestone\nStanding facts: JWT secret rotated.\nOpen: none")
                .into(),
            model: Some("test-model".into()),
            usage: Some(Usage {
                input_tokens: 321,
                output_tokens: 45,
                cache_read_tokens: 100,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Provider for BranchMock {
    fn branch(&self, _model: &str) -> Option<&dyn Branch> {
        Some(self as &dyn Branch)
    }

    fn models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }

    fn capabilities(&self, _model: &str) -> Capabilities {
        Capabilities {
            context_window: Some(100_000),
            cache: CacheMode::Prefix,
            tool_surface: ToolSurface::Direct,
            stateful: false,
            image_input: false,
        }
    }

    async fn generate(
        &self,
        request: ModelRequest,
        _on_text: StreamCallback,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        // The list request follows a report; anything else is a fresh summary.
        let text = if request.system_prompt.starts_with("You keep the list") {
            "=== STILL APPLIES ===\nunchanged"
        } else {
            self.fork.map_or("ok", |_| "# Fresh\nSpan only.")
        };
        Ok(ModelResponse {
            text: text.into(),
            ..Default::default()
        })
    }
}

fn msg(session: &str, id: &str, role: Role, origin: Option<MessageOrigin>, text: &str) -> Message {
    Message {
        id: id.into(),
        session_id: session.into(),
        role,
        origin,
        content: bubblepaw_core::text_blocks(text.to_owned()),
        created_at: "2026-12-15T00:00:00Z".into(),
        ..Default::default()
    }
}

#[test]
fn lcm_config_defaults_to_auto_scaling_and_validates_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let default_cfg = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![],
    })
    .unwrap();
    let settings = default_cfg.settings().unwrap();
    assert_eq!(settings.lcm, LcmConfig::default());
    assert_eq!(settings.lcm.summary_target_tokens, 0);
    assert_eq!(settings.lcm.summary_input, EpisodeSummaryInput::Auto);

    let zero_tail = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![Override::set("context.lcm.raw_tail_tokens=0").unwrap()],
    })
    .and_then(|config| config.settings());
    assert!(zero_tail.is_err());

    let invalid = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![Override::set("context.lcm.summary_input=unknown").unwrap()],
    })
    .and_then(|config| config.settings());
    assert!(invalid.is_err());
}

#[tokio::test]
async fn http_episode_models_fork_uses_compact_control_and_records_summary_fork_usage() -> Result<()>
{
    let store = Store::in_memory()?;
    let session = store.create_session("runner lcm fork")?;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(BranchMock {
        captured: captured.clone(),
        fork: None,
    });
    let registry = Arc::new(ProviderRegistry::new("mock", provider.clone()));
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models("mock/test-model".into()),
        ..Default::default()
    };
    let models = Arc::new(HttpEpisodeModels::from_registry(cfg, registry, None)?);
    let lcm = LcmConfig {
        summary_input: EpisodeSummaryInput::Fork,
        summary_target_tokens: 0,
        raw_tail_tokens: 120,
        output_reserve_tokens: 1_000,
        ..Default::default()
    };
    let config = SummaryConfig {
        lcm,
        context_window: Some(100_000),
        threshold_cap: 1_500,
        ..Default::default()
    };
    let ctx = LcmContext::new(store.clone(), provider.clone(), models, config, None)?;

    let body = "evidence ".repeat(260);
    let mut history = vec![
        msg(
            &session.id,
            "m0",
            Role::User,
            Some(MessageOrigin::Typed),
            "rotate secret",
        ),
        msg(&session.id, "m1", Role::Assistant, None, &body),
        msg(&session.id, "m2", Role::Assistant, None, &body),
        msg(
            &session.id,
            "m3",
            Role::User,
            Some(MessageOrigin::Typed),
            "tail request",
        ),
    ];
    // The store keeps interface-only `details`; requests never carry them.
    history[1].details = Some(json!({"exitCode": 0}));
    store.append_batch(&history)?;
    history[1].details = None;
    let req = ModelRequest {
        model: "mock/test-model".into(),
        session_id: session.id.clone(),
        messages: history,
        ..Default::default()
    };
    ctx.observe_request(&session.id, &req, provider.clone());
    ctx.observe_response(&session.id, &ModelResponse::default());

    let prepared = prepare_main(&ctx, provider, &session.id, req).await?.1;
    assert!(
        prepared.request.messages[0]
            .text()
            .contains("JWT secret rotated.")
    );

    let sent = captured.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let request = sent[0].messages.last().expect("appended summary request");
    assert!(request.role == Role::User && request.origin == Some(MessageOrigin::Generated));
    let control = request.text();
    assert!(control.contains("write a short plain-text report"));
    assert!(!control.contains("TASK ANCHOR"));
    assert!(!control.contains("PREVIOUS EPISODE"));

    let episodes = store.context_episodes(&session.id)?;
    assert_eq!(episodes.len(), 1);
    let usage = episodes[0].usage.as_ref().expect("episode usage");
    assert_eq!(usage.input_tokens, 321);
    assert_eq!(usage.output_tokens, 45);
    Ok(())
}

#[tokio::test]
async fn a_fork_reply_without_a_report_falls_back_to_the_fresh_conversation() -> Result<()> {
    for (reply, title) in [
        ("My notes stay with me.", "Fresh"),
        (
            "My notes stay with me.\n# Report\nSecret rotated.",
            "Report",
        ),
        (
            "My notes stay with me.\n```markdown\n# Report\nSecret rotated.\n```",
            "Report",
        ),
        ("# Report\nSecret rotated.", "Report"),
        ("```markdown\n# Report\nSecret rotated.\n```", "Report"),
    ] {
        let store = Store::in_memory()?;
        let session = store.create_session("fork report")?.id;
        let provider: Arc<dyn Provider> = Arc::new(BranchMock {
            captured: Arc::default(),
            fork: Some(reply),
        });
        let registry = Arc::new(ProviderRegistry::new("mock", provider.clone()));
        let cfg = EpisodeModelConfig {
            roles: ModelRoles::for_models("mock/test-model".into()),
            ..Default::default()
        };
        let models = Arc::new(HttpEpisodeModels::from_registry(cfg, registry, None)?);
        let config = SummaryConfig {
            lcm: LcmConfig {
                raw_tail_tokens: 120,
                output_reserve_tokens: 1_000,
                ..Default::default()
            },
            context_window: Some(100_000),
            threshold_cap: 1_500,
            ..Default::default()
        };
        let ctx = LcmContext::new(store.clone(), provider.clone(), models, config, None)?;
        let body = "evidence ".repeat(260);
        let typed = Some(MessageOrigin::Typed);
        let history = vec![
            msg(&session, "m0", Role::User, typed, "rotate secret"),
            msg(&session, "m1", Role::Assistant, None, &body),
            msg(&session, "m2", Role::Assistant, None, &body),
            msg(&session, "m3", Role::User, typed, "tail request"),
        ];
        store.append_batch(&history)?;
        let req = ModelRequest {
            model: "mock/test-model".into(),
            session_id: session.clone(),
            messages: history,
            ..Default::default()
        };
        ctx.observe_request(&session, &req, provider.clone());
        ctx.observe_response(&session, &ModelResponse::default());
        prepare_main(&ctx, provider, &session, req).await?;

        let episodes = store.context_episodes(&session)?;
        assert_eq!(episodes.len(), 1, "{reply}");
        assert_eq!(episodes[0].title, title, "{reply}");
        assert!(!episodes[0].summary.contains("notes stay"), "{reply}");
        assert!(!episodes[0].summary.contains("```"), "{reply}");
    }
    Ok(())
}

#[tokio::test]
async fn history_read_reads_original_messages_for_lcm_episode() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("history read lcm")?;
    let provider: Arc<dyn Provider> = Arc::new(BranchMock {
        captured: Arc::default(),
        fork: None,
    });
    let registry = Arc::new(ProviderRegistry::new("mock", provider.clone()));
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models("mock/test-model".into()),
        ..Default::default()
    };
    let models =
        Arc::new(HttpEpisodeModels::from_registry(cfg, registry, None)?.with_history_tools(true));
    let lcm = LcmConfig {
        summary_input: EpisodeSummaryInput::Fork,
        summary_target_tokens: 0,
        raw_tail_tokens: 120,
        output_reserve_tokens: 1_000,
        ..Default::default()
    };
    let config = SummaryConfig {
        lcm,
        context_window: Some(100_000),
        threshold_cap: 1_500,
        ..Default::default()
    };
    let ctx = LcmContext::new(store.clone(), provider.clone(), models, config, None)?;

    let body = "verbatim raw tool artifact ".repeat(120);
    let history = vec![
        msg(
            &session.id,
            "m0",
            Role::User,
            Some(MessageOrigin::Typed),
            "inspect artifact",
        ),
        msg(&session.id, "m1", Role::Assistant, None, &body),
        msg(&session.id, "m2", Role::Assistant, None, &body),
        msg(
            &session.id,
            "m3",
            Role::User,
            Some(MessageOrigin::Typed),
            "latest turn",
        ),
    ];
    store.append_batch(&history)?;
    let req = ModelRequest {
        model: "mock/test-model".into(),
        session_id: session.id.clone(),
        messages: history,
        ..Default::default()
    };
    ctx.observe_request(&session.id, &req, provider.clone());
    ctx.observe_response(&session.id, &ModelResponse::default());
    prepare_main(&ctx, provider, &session.id, req).await?;

    let episodes = store.context_episodes(&session.id)?;
    assert_eq!(episodes.len(), 1);
    let mut tools = ToolRegistry::new();
    register_history_tools(&mut tools, store.clone())?;
    let tool = tools.get("history_read").expect("history_read registered");
    let result = tool
        .invoke(
            ToolContext {
                session_id: session.id,
                run_id: "r1".into(),
                invocation_id: "i1".into(),
                cancellation: CancellationToken::new(),
                extensions: Extensions::default(),
            },
            json!({"episode": episodes[0].id}),
        )
        .await?;
    assert!(!result.is_error);
    let parsed: Value = serde_json::from_str(&result.body())?;
    let rows = parsed["messages"].as_array().unwrap();
    assert!(rows.len() >= 2);
    assert_eq!(rows[0]["message_id"], "m0");
    assert_eq!(rows[1]["message_id"], "m1");
    assert!(
        rows[1]["text"]
            .as_str()
            .unwrap()
            .contains("verbatim raw tool artifact")
    );
    Ok(())
}
