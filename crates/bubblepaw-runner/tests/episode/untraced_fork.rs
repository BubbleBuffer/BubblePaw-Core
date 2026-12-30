//! Without a trace, a summary fork of the root chat still shares the host's prompt-cache ledger.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, RunOptions,
    Store, StreamCallback, ToolRegistry, Usage,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::ProviderRegistry,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Script(Mutex<Vec<ModelRequest>>);
fn reply(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.into(),
        usage: Some(Usage {
            input_tokens: 12,
            output_tokens: 4,
            ..Default::default()
        }),
        ..Default::default()
    }
}
#[async_trait]
impl bubblepaw_core::Branch for Script {
    fn view(
        &self,
        request: &ModelRequest,
        _: &dyn Fn(&Value) -> usize,
    ) -> bubblepaw_core::BranchView {
        let srcs: Vec<_> = request
            .messages
            .iter()
            .map(|m| json!({"source_id":m.id}))
            .collect();
        bubblepaw_core::BranchView {
            mapping: Ok(Some(json!({"sources":srcs}))),
            estimate: Ok(Some(10)),
        }
    }
    async fn generate_branch(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.0.lock().unwrap().push(request);
        Ok(reply(
            "# Recorded memory\nThe source evidence remains unchanged.\nRelated: none",
        ))
    }
}
#[async_trait]
impl Provider for Script {
    fn branch(&self, _: &str) -> Option<&dyn bubblepaw_core::Branch> {
        Some(self)
    }
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        self.0.lock().unwrap().push(request);
        Ok(reply("# Acknowledged\nRecorded."))
    }
}

#[tokio::test]
async fn untraced_summary_fork_appends_to_the_root_turn_in_the_serving_log() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("Untraced fork")?.id;
    let provider = Arc::new(Script::default());
    let registry = Arc::new(ProviderRegistry::new("script", provider.clone()));
    registry.set_usage_store(store.clone());
    let cfg = HarnessConfig {
        model: "script/model".into(),
        system_prompt: "Keep original instructions".into(),
        ..Default::default()
    };
    let run = Harness::new(store.clone(), provider.clone(), ToolRegistry::new(), cfg)
        .prompt(&session, "Remember the fixture", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed", "{:?}", run.error);

    let root = provider.0.lock().unwrap()[0].clone();
    assert!(!root.messages.is_empty());
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models("script/model".into()),
        retry_base_delay: Duration::ZERO,
    };
    let models = HttpEpisodeModels::from_registry(cfg, registry, None)?;
    let fork = EpisodeFork {
        first_message_id: root.messages[0].id.clone(),
        last_message_id: root.messages.last().unwrap().id.clone(),
        end_message_id: root.messages.last().unwrap().id.clone(),
        request: root,
        provider: provider.clone(),
        max_request_bytes: 1_000_000,
        context_window: Some(1_000_000),
        output_reserve_tokens: 100,
        dispatched: true,
    };
    models
        .summarize_fork(
            SummaryInput {
                session_id: session.clone(),
                focus: None,
                span_text: "Canonical evidence".into(),
                first: 0,
                last: 1,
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
                fork_end: 1,
                notes: false,
            },
            fork,
        )
        .await?;

    let rows = store.model_requests(&session)?;
    assert_eq!(
        rows.iter()
            .find(|r| r.lineage == "root")
            .unwrap()
            .classification,
        "first"
    );
    assert_eq!(
        rows.iter()
            .find(|r| r.lineage == "summary_fork")
            .unwrap()
            .classification,
        "append"
    );
    Ok(())
}
