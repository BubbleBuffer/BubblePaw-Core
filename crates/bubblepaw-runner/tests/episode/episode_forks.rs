#[allow(unused_imports)]
use crate::hook;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextPreparation, Harness, HarnessConfig, Message, MessageOrigin,
    ModelRequest, ModelResponse, Provider, ReasoningEffort, Role, RunOptions, Store,
    StreamCallback, ToolCall, ToolDefinition, ToolRegistry,
};
use bubblepaw_runner::{
    episode_models::{EpisodeFork, EpisodeModels, SummaryInput, SummaryResult},
    lcm::{EpisodeSummaryInput, LcmConfig, SummaryConfig},
    lcm_context::LcmContext,
    usage::UsageContext,
};
use hook::prepare_fresh;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Recorded(Mutex<Vec<ModelRequest>>);
#[async_trait]
impl bubblepaw_core::Branch for Recorded {
    fn view(
        &self,
        _: &ModelRequest,
        _: &dyn Fn(&serde_json::Value) -> usize,
    ) -> bubblepaw_core::BranchView {
        bubblepaw_core::BranchView {
            mapping: Ok(None),
            estimate: Ok(None),
        }
    }
    async fn generate_branch(
        &self,
        _: ModelRequest,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        anyhow::bail!("Provider does not support isolated summary forks")
    }
}
#[async_trait]
impl Provider for Recorded {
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
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}
struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    session: String,
    provider: Arc<Recorded>,
    context: Arc<LcmContext>,
}
impl Fixture {
    fn new() -> Result<Self> {
        let mut fixture = Self::with_config(
            SummaryConfig::default(),
            Arc::new(worker::ForkModels::default()),
        )?;
        fixture.context = Arc::new(fixture.context.as_ref().clone().with_auto_summarize(false));
        Ok(fixture)
    }
    fn with_config(config: SummaryConfig, models: Arc<dyn EpisodeModels>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("fork.sqlite"))?;
        let session = store.create_session("fork")?.id;
        let provider = Arc::new(Recorded::default());
        let context = Arc::new(LcmContext::new(
            store.clone(),
            provider.clone(),
            models,
            config,
            None,
        )?);
        Ok(Self {
            _directory: dir,
            store,
            session,
            provider,
            context,
        })
    }
    fn message(&self, role: Role, content: impl Into<String>) -> Message {
        let origin = Some(if role == Role::User {
            MessageOrigin::Typed
        } else {
            MessageOrigin::Generated
        });
        Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session.clone(),
            role,
            origin,
            content: bubblepaw_core::text_blocks(content),
            created_at: "2026-10-18T00:00:00Z".into(),
            ..Default::default()
        }
    }
    fn request(&self, messages: Vec<Message>) -> ModelRequest {
        let tool = |name: &str| ToolDefinition {
            name: name.into(),
            description: "unchanged declaration".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        };
        ModelRequest {
            model: "route/exact-model".into(),
            system_prompt: "ORIGINAL\nsystem prompt".into(),
            messages,
            tools: vec![tool("tool")],
            disabled_tools: vec![tool("inactive")],
            max_output_tokens: Some(8192),
            reasoning_effort: Some(ReasoningEffort::High),
            session_id: self.session.clone(),
            ..Default::default()
        }
    }
    fn capture(&self, request: &ModelRequest) {
        self.context
            .observe_request(&self.session, request, self.provider.clone());
        self.context
            .observe_response(&self.session, &ModelResponse::default());
    }
}

#[test]
fn fork_preserves_prefix_and_suffix_evidence_without_leaks() -> Result<()> {
    let f = Fixture::new()?;
    let msgs = vec![
        f.message(Role::User, "earlier context"),
        f.message(Role::Assistant, "FIRST"),
        f.message(Role::Assistant, "END"),
        f.message(Role::User, "FUTURE SECRET"),
    ];
    f.store.append_batch(&msgs)?;
    let mut expected = f.request(msgs.clone());
    f.capture(&expected);
    let fork = f
        .context
        .episode_fork(&f.session, &msgs[1].id, &msgs[2].id)?
        .unwrap();
    expected.messages.truncate(3);
    assert_eq!(
        serde_json::to_value(fork.request)?,
        serde_json::to_value(expected)?
    );
    assert!(
        fork.dispatched && Arc::ptr_eq(&fork.provider, &(f.provider.clone() as Arc<dyn Provider>))
    );

    let f2 = Fixture::new()?;
    let user = f2.message(Role::User, "begin");
    let mut call = f2.message(Role::Assistant, "tool");
    call.tool_calls = vec![ToolCall {
        id: "call".into(),
        name: "tool".into(),
        arguments: json!({"large": "argument".repeat(6000)}),
    }];
    let mut output = f2.message(
        Role::Tool,
        format!(
            "{}UNIQUE MIDDLE EVIDENCE{}",
            "before ".repeat(5000),
            "after ".repeat(5000)
        ),
    );
    output.tool_call_id = Some("call".into());
    output.provider_state = Some(json!({"opaque":"preserve exact provider state"}));
    let source = vec![
        user,
        call,
        output,
        f2.message(Role::Assistant, "end"),
        f2.message(Role::User, "FUTURE SECRET"),
    ];
    f2.store.append_batch(&source)?;
    f2.capture(&f2.request(source[..1].to_vec()));
    let fork2 = f2
        .context
        .episode_fork(&f2.session, &source[1].id, &source[3].id)?
        .unwrap();
    assert_eq!(fork2.request.messages, source[..4]);
    assert!(
        fork2.request.messages[2]
            .text()
            .contains("UNIQUE MIDDLE EVIDENCE")
            && f2.store.messages(&f2.session)? == source
    );
    Ok(())
}

#[test]
fn projected_incomplete_future_and_fallback_route_invariants_hold() -> Result<()> {
    let f = Fixture::new()?;
    let mut call = f.message(Role::Assistant, "call");
    call.tool_calls = vec![ToolCall {
        id: "call".into(),
        name: "tool".into(),
        arguments: json!({}),
    }];
    let mut output = f.message(Role::Tool, "raw exact output");
    output.tool_call_id = Some("call".into());
    f.store.append_batch(&[call.clone(), output.clone()])?;
    assert!(
        f.context
            .episode_fork(&f.session, &call.id, &output.id)?
            .is_none()
    );
    f.capture(&f.request(vec![call.clone(), output.clone()]));
    assert!(
        f.context
            .episode_fork(&f.session, &call.id, &call.id)?
            .is_none()
    );
    let mut projected = output.clone();
    projected.content = bubblepaw_core::text_blocks("[Tool output masked]");
    f.capture(&f.request(vec![call.clone(), projected]));
    assert!(
        f.context
            .episode_fork(&f.session, &call.id, &output.id)?
            .is_none()
    );
    f.capture(&f.request(vec![output.clone()]));
    assert!(
        f.context
            .episode_fork(&f.session, &call.id, &output.id)?
            .is_none()
    );

    let f2 = Fixture::new()?;
    let source = vec![
        f2.message(Role::User, "first"),
        f2.message(Role::Assistant, "end"),
        f2.message(Role::User, "FUTURE SECRET"),
    ];
    f2.store.append_batch(&source)?;
    let mut req = f2.request(source[..2].to_vec());
    req.messages
        .push(f2.message(Role::System, "future schema correction"));
    f2.capture(&req);
    assert_eq!(
        f2.context
            .episode_fork(&f2.session, &source[0].id, &source[1].id)?
            .unwrap()
            .request
            .messages,
        source[..2]
    );
    f2.capture(&f2.request(vec![
        source[2].clone(),
        source[0].clone(),
        source[1].clone(),
    ]));
    assert!(
        f2.context
            .episode_fork(&f2.session, &source[0].id, &source[1].id)?
            .is_none()
    );

    let f3 = Fixture::new()?;
    let old_src = f3.message(Role::User, "source");
    f3.store.append_batch(std::slice::from_ref(&old_src))?;
    f3.capture(&f3.request(vec![old_src.clone()]));
    let old = f3
        .context
        .episode_fork(&f3.session, &old_src.id, &old_src.id)?
        .unwrap();
    f3.context.observe_response(
        &f3.session,
        &ModelResponse {
            provider_state: Some(json!({"_bubblepaw_selected_model":"paid/actual-success"})),
            ..Default::default()
        },
    );
    let new = f3
        .context
        .episode_fork(&f3.session, &old_src.id, &old_src.id)?
        .unwrap();
    assert!(old.request.model == "route/exact-model" && new.request.model == "paid/actual-success");
    Ok(())
}

#[tokio::test]
async fn actual_main_dispatch_through_usage_wrapper_captures_child_and_releases() -> Result<()> {
    let f = Fixture::new()?;
    let child = f.store.fork(&f.session, "native child")?;
    let ctx = Arc::new(UsageContext::new(f.store.clone(), f.context.clone()));
    let harness = Harness::new(
        f.store.clone(),
        f.provider.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context: ctx,
            ..Default::default()
        },
    );
    let opts = RunOptions {
        system_prompt: Some("exact child instructions".into()),
        max_output_tokens: Some(200),
        ..Default::default()
    };
    harness.prompt(&child.id, "child task", opts).await?;
    let main = f.provider.0.lock().unwrap()[0].clone();
    let (first, end) = (
        main.messages.first().unwrap().id.clone(),
        main.messages.last().unwrap().id.clone(),
    );
    let fork = f.context.episode_fork(&child.id, &first, &end)?.unwrap();
    assert_eq!(
        serde_json::to_value(fork.request)?,
        serde_json::to_value(main)?
    );
    assert!(fork.dispatched && f.context.episode_fork(&f.session, &first, &end)?.is_none());
    harness.release_idle_resources(&child.id).await?;
    assert!(f.context.episode_fork(&child.id, &first, &end)?.is_none());
    Ok(())
}

#[path = "episode_forks/sticky.rs"]
mod sticky;
#[path = "episode_forks/worker.rs"]
mod worker;
