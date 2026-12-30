//! Same-model side calls fork the chat's context: their request starts with the
//! parent's last request, and fresh side calls declare why they are not forks.
#[allow(unused_imports)]
use crate::chat_messages;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CacheTiers, CancellationToken, ModelRequest, ModelResponse, Provider, ReasoningEffort, Role,
    Store, StreamCallback, ToolCall, ToolDefinition, Usage,
};
use bubblepaw_runner::{
    episode_models::{
        EpisodeFork, EpisodeModelConfig, EpisodeModels, HttpEpisodeModels, SummaryInput,
    },
    model_roles::ModelRoles,
    provider::ProviderRegistry,
    trace::{JsonlTrace, TraceConfig},
};
use chat_messages::root_message;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Capture {
    requests: Mutex<Vec<ModelRequest>>,
    tool_calls: Mutex<usize>,
}
#[async_trait]
impl bubblepaw_core::Branch for Capture {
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
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.generate(request, Arc::new(|_| {}), cancellation).await
    }
}
#[async_trait]
impl Provider for Capture {
    fn branch(&self, _: &str) -> Option<&dyn bubblepaw_core::Branch> {
        Some(self)
    }
    async fn generate(
        &self,
        request: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let decision = request.system_prompt.contains("Allowed options:");
        self.requests.lock().unwrap().push(request);
        let usage = Some(Usage {
            input_tokens: 12,
            output_tokens: 4,
            ..Default::default()
        });
        let mut left = self.tool_calls.lock().unwrap();
        if *left > 0 {
            *left -= 1;
            let tc = ToolCall {
                id: format!("call-{left}"),
                name: "read".into(),
                arguments: json!({"path":"x"}),
            };
            return Ok(ModelResponse {
                tool_calls: vec![tc],
                usage,
                ..Default::default()
            });
        }
        let text = if decision {
            r#"{"choice":"none"}"#
        } else {
            "# Recorded memory\nThe source evidence remains unchanged.\nRelated: none"
        };
        Ok(ModelResponse {
            text: text.into(),
            usage,
            ..Default::default()
        })
    }
}

struct Fixture {
    provider: Arc<Capture>,
    models: HttpEpisodeModels,
    trace: JsonlTrace,
    store: Store,
    session: String,
    path: PathBuf,
    _temp: tempfile::TempDir,
}
fn fixture() -> Result<Fixture> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("trace.jsonl");
    let trace = JsonlTrace::open(TraceConfig {
        path: path.clone(),
        ..Default::default()
    })?;
    let provider = Arc::new(Capture::default());
    let store = Store::in_memory()?;
    let session = store.create_session("Side calls")?.id;
    let registry = Arc::new(ProviderRegistry::new("script", provider.clone()));
    registry.set_usage_store(store.clone());
    let cfg = EpisodeModelConfig {
        roles: ModelRoles::for_models("script/model".into()),
        retry_base_delay: Duration::ZERO,
    };
    let models = HttpEpisodeModels::from_registry(cfg, registry, Some(trace.clone()))?;
    Ok(Fixture {
        provider,
        models,
        trace,
        store,
        session,
        path,
        _temp: temp,
    })
}
impl Fixture {
    fn parent(&self, parent: &ModelRequest) {
        let mut earlier = parent.clone();
        earlier.messages.pop();
        let ledger = self.store.cache_accounting();
        ledger.context.build(earlier, &self.session, "root", &[0]);
        ledger
            .context
            .build(parent.clone(), &self.session, "root", &[0]);
    }
    fn fork(&self, request: &ModelRequest, last: &str) -> EpisodeFork {
        self.models
            .record_fork_context(&self.session, request, &[0]);
        EpisodeFork {
            request: request.clone(),
            first_message_id: "m2".into(),
            last_message_id: last.into(),
            end_message_id: last.into(),
            provider: self.provider.clone(),
            max_request_bytes: 1_000_000,
            context_window: Some(1_000_000),
            output_reserve_tokens: 100,
            dispatched: true,
        }
    }
    fn built(&self) -> Result<Vec<Value>> {
        self.trace.flush(Duration::from_secs(3))?;
        Ok(std::fs::read_to_string(&self.path)?
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).map(|r| r["record"].clone()))
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|r| r["kind"] == "context_built")
            .collect())
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.provider.requests.lock().unwrap().clone()
    }
}

fn parent() -> ModelRequest {
    let tool = ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        input_schema: json!({"type":"object"}),
        read_only: true,
        approval: Default::default(),
    };
    ModelRequest {
        model: "script/model".into(),
        system_prompt: "main system".into(),
        tools: vec![tool],
        reasoning_effort: Some(ReasoningEffort::Low),
        messages: vec![
            root_message("cold", "applied memory"),
            root_message("m2", "selected evidence"),
            root_message("m3", "latest evidence"),
        ],
        ..Default::default()
    }
}
fn summary(session: &str) -> SummaryInput {
    SummaryInput {
        session_id: session.into(),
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
    }
}
fn prefix(request: &ModelRequest, len: usize) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(
        &json!({ "system": request.system_prompt, "tools": request.tools, "messages": &request.messages[..len] }),
    )?)
}
const PARENT_TIERS: CacheTiers = CacheTiers {
    cold_end: Some(1),
    previous_len: Some(3),
};

#[tokio::test]
async fn summary_fork_sends_the_parent_prefix_with_its_cache_tiers() -> Result<()> {
    let f = fixture()?;
    let mut parent = parent();
    parent.output_schema = Some(bubblepaw_core::JsonSchema::new(
        "legacy",
        json!({"type":"object","additionalProperties":false}),
    )?);
    f.parent(&parent);
    f.models
        .summarize_fork(summary(&f.session), f.fork(&parent, "m3"))
        .await?;
    let sent = f.requests();
    assert!(
        sent.len() == 1
            && sent[0].output_schema.is_none()
            && prefix(&sent[0], 3)? == prefix(&parent, 3)?
    );
    assert!(
        sent[0].messages.len() == 4
            && sent[0].messages[3].role == Role::User
            && sent[0].messages[3]
                .text()
                .starts_with("This chat has grown long")
            && sent[0].cache_tiers == Some(PARENT_TIERS)
    );
    let built = f.built()?;
    let fork = built.last().unwrap();
    assert!(
        fork["metrics"]["request_kind"] == "summary_fork"
            && fork["metrics"]["classification"]["kind"] == "append"
            && fork["metrics"]["declared"] == false
    );
    Ok(())
}

#[tokio::test]
async fn fresh_side_calls_declare_why_they_are_not_forks() -> Result<()> {
    let f = fixture()?;
    f.models.summarize(summary(&f.session)).await?;
    let mut other = parent();
    other.reasoning_effort = None;
    f.parent(&other);
    f.models.summarize(summary(&f.session)).await?;
    let sent = f.requests();
    assert!(sent.len() == 2 && sent.iter().all(|r| r.cache_tiers.is_none()));
    for row in f.built()? {
        assert!(
            row["metrics"]["declared"] == true
                && row["metrics"]["request_kind"] == "summary"
                && row["metrics"]["declaration_reason"] == "side_call_episode_input"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_tool_call_is_refused_once_then_the_fork_is_retried() -> Result<()> {
    let f = fixture()?;
    let parent = parent();
    f.parent(&parent);
    *f.provider.tool_calls.lock().unwrap() = 1;
    let result = f
        .models
        .summarize_fork(summary(&f.session), f.fork(&parent, "m3"))
        .await?;
    assert_eq!(result.usage.input_tokens, 24);
    let sent = f.requests();
    assert!(
        sent.len() == 2
            && sent[1].messages[..4] == sent[0].messages[..4]
            && sent[1].tools.len() == parent.tools.len()
    );
    let ref_msg = &sent[1].messages[4..];
    assert!(
        ref_msg.len() == 2
            && ref_msg[0].role == Role::Assistant
            && ref_msg[0].tool_calls[0].id == "call-0"
    );
    assert!(
        ref_msg[1].role == Role::Tool
            && ref_msg[1].tool_call_id.as_deref() == Some("call-0")
            && ref_msg[1].is_error
    );
    assert!(
        ref_msg[1].text()
            == "No tools in this task, and nothing was saved. Answer with the complete text."
            && sent[1].cache_tiers == Some(PARENT_TIERS)
    );

    let f2 = fixture()?;
    f2.parent(&parent);
    *f2.provider.tool_calls.lock().unwrap() = 2;
    let error = f2
        .models
        .summarize_fork(summary(&f2.session), f2.fork(&parent, "m3"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("tool_call_returned") && f2.requests().len() == 2);
    Ok(())
}
