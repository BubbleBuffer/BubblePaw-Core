use crate::basic_context::BasicLcmContext;
use crate::basic_lcm::LcmCompactor;
use crate::config::{EffectiveConfig, LoadOptions, Override};
use crate::episode_models::{EpisodeModelConfig, HttpEpisodeModels};
use crate::episodes::{EpisodeConfig, EpisodeSummaryInput};
use crate::provider::ProviderRegistry;
use crate::summarization::{LcmConfig, SummaryConfig, prepare_main};
use crate::tools::register_history_tools;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Branch, BranchView, CacheMode, CancellationToken, Capabilities, ContextPreparation, Extensions,
    Message, MessageOrigin, ModelInfo, ModelRequest, ModelResponse, Provider, RequestKind, Role,
    Store, StreamCallback, ToolContext, ToolRegistry, ToolSurface, Usage,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

struct BranchMock {
    captured: Arc<Mutex<Vec<ModelRequest>>>,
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
            text: "# Auth Milestone\nStanding facts: JWT secret rotated.\nOpen: none".into(),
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
        _request: ModelRequest,
        _on_text: StreamCallback,
        _cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "ok".into(),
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
fn compactor_config_key_defaults_to_episodes_and_switches_via_set() {
    let dir = tempfile::tempdir().unwrap();
    let default_cfg = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![],
    })
    .unwrap();
    assert_eq!(
        default_cfg.settings().unwrap().lcm.compactor,
        LcmCompactor::Episodes
    );

    let basic_cfg = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![
            Override::set("context.lcm.compactor=basic").unwrap(),
            Override::set("context.lcm.summary_target_tokens=0").unwrap(),
        ],
    })
    .unwrap();
    let settings = basic_cfg.settings().unwrap();
    assert_eq!(settings.lcm.compactor, LcmCompactor::Basic);
    assert_eq!(settings.lcm.episodes.summary_target_tokens, 0);

    // Episodes rejects summary_target_tokens = 0, while Basic allows it for auto-scaling.
    let episodes_zero = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![Override::set("context.lcm.summary_target_tokens=0").unwrap()],
    });
    assert!(episodes_zero.is_err());

    let invalid = EffectiveConfig::load(LoadOptions {
        workspace: dir.path().to_path_buf(),
        home: None,
        custom_file: None,
        env: vec![],
        cli: vec![Override::set("context.lcm.compactor=unknown").unwrap()],
    });
    assert!(invalid.is_err());
}

#[tokio::test]
async fn http_episode_models_basic_fork_uses_compact_control_and_records_summary_fork_usage()
-> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("runner basic fork")?;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(BranchMock {
        captured: captured.clone(),
    });
    let registry = Arc::new(ProviderRegistry::new("mock", provider.clone()));
    let models = Arc::new(HttpEpisodeModels::from_registry(
        EpisodeModelConfig::default(),
        registry,
        None,
    )?);
    let mut lcm = LcmConfig {
        compactor: LcmCompactor::Basic,
        raw_tail_tokens: 120,
        output_reserve_tokens: 1_000,
        ..Default::default()
    };
    lcm.episodes = EpisodeConfig {
        summary_input: EpisodeSummaryInput::Fork,
        summary_target_tokens: 0,
        ..Default::default()
    };
    let config = SummaryConfig {
        lcm,
        context_window: Some(100_000),
        threshold_cap: 1_500,
        ..Default::default()
    };
    let ctx = BasicLcmContext::new(store.clone(), provider.clone(), models, config, None)?;

    let body = "evidence ".repeat(260);
    let history = vec![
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
    store.append_batch(&history)?;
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
    let system_control = sent[0]
        .messages
        .iter()
        .find(|m| m.text().contains("SPAN MEMORY BRANCH"))
        .expect("appended system control")
        .text();
    assert!(system_control.contains("SPAN MEMORY BRANCH"));
    assert!(!system_control.contains("TASK ANCHOR"));
    assert!(!system_control.contains("PREVIOUS EPISODE"));

    // Request-usage rows are written by the provider registry's `auxiliary_usage`
    // wrapper, which this mock bypasses; the episode keeps the response usage.
    let episodes = store.context_episodes(&session.id)?;
    assert_eq!(episodes.len(), 1);
    let usage = episodes[0].usage.as_ref().expect("episode usage");
    assert_eq!(usage.input_tokens, 321);
    assert_eq!(usage.output_tokens, 45);
    Ok(())
}

#[tokio::test]
async fn history_read_reads_original_messages_for_basic_lcm_episode() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("history read basic")?;
    let provider: Arc<dyn Provider> = Arc::new(BranchMock {
        captured: Arc::default(),
    });
    let registry = Arc::new(ProviderRegistry::new("mock", provider.clone()));
    let models = Arc::new(
        HttpEpisodeModels::from_registry(EpisodeModelConfig::default(), registry, None)?
            .with_history_tools(true),
    );
    let mut lcm = LcmConfig {
        compactor: LcmCompactor::Basic,
        raw_tail_tokens: 120,
        output_reserve_tokens: 1_000,
        ..Default::default()
    };
    lcm.episodes = EpisodeConfig {
        summary_input: EpisodeSummaryInput::Fork,
        summary_target_tokens: 0,
        ..Default::default()
    };
    let config = SummaryConfig {
        lcm,
        context_window: Some(100_000),
        threshold_cap: 1_500,
        ..Default::default()
    };
    let ctx = BasicLcmContext::new(store.clone(), provider.clone(), models, config, None)?;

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
