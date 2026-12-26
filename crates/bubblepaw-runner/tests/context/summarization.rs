use anyhow::{Result, bail};
#[path = "summarization/compaction_failure.rs"]
mod compaction_failure;
#[allow(unused_imports)]
use crate::hook;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextEpisode, Message, ModelRequest, ModelResponse, PreparedContext,
    Provider, Role, Store, StreamCallback, ToolCall, Usage,
};
use bubblepaw_runner::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    lcm::SummaryConfig,
    lcm_context::LcmContext,
};
use hook::prepare_fresh;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
fn now() -> String {
    "2026-10-01T00:00:00Z".into()
}
struct Script;
impl Script {
    fn normal() -> Arc<Self> {
        Arc::new(Self)
    }
}
#[async_trait]
impl Provider for Script {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        bail!("main provider must not be called during compaction")
    }
}
#[derive(Default)]
struct Models {
    calls: AtomicUsize,
    fail: AtomicBool,
    pause: AtomicBool,
    entered: Notify,
    release: Notify,
    summary_tokens: AtomicUsize,
}
#[async_trait]
impl EpisodeModels for Models {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.pause.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if self.fail.load(Ordering::SeqCst) {
            bail!("fake exhausted retries");
        }
        Ok(SummaryResult {
            title: format!("Episode {count}"),
            summary: format!(
                "Retained {count}.{}",
                " datum".repeat(self.summary_tokens.load(Ordering::SeqCst))
            ),
            model: "fake".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}
struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    session: String,
}
impl Fixture {
    fn new() -> Result<Self> {
        Self::with_strategy(bubblepaw_core::ContextStrategy::default())
    }
    fn with_strategy(strategy: bubblepaw_core::ContextStrategy) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("archive.sqlite"))?;
        let session = store
            .create_session_with_strategy("view fixture", strategy)?
            .id;
        Ok(Self {
            _directory: directory,
            store,
            session,
        })
    }
    fn seed(&self, messages: &[Message]) -> Result<()> {
        self.store.append_batch(messages)
    }
    fn message(&self, role: Role, content: impl Into<String>) -> Message {
        Message {
            id: id(),
            session_id: self.session.clone(),
            role,
            content: bubblepaw_core::text_blocks(content),
            tool_calls: vec![],
            tool_call_id: None,
            origin: None,
            provider_state: None,
            created_at: now(),
            ..Default::default()
        }
    }
    fn turns(&self, count: usize, tokens: usize) -> Vec<Message> {
        (0..count)
            .flat_map(|i| {
                [
                    self.message(Role::User, format!("request {i}")),
                    self.message(Role::Assistant, " datum".repeat(tokens)),
                ]
            })
            .collect()
    }
    fn tool_rounds(&self, count: usize, tokens: usize) -> Vec<Message> {
        (0..count)
            .flat_map(|index| {
                let mut call = self.message(Role::Assistant, "");
                let call_id = format!("round-{index}");
                call.tool_calls.push(ToolCall {
                    id: call_id.clone(),
                    name: "js".into(),
                    arguments: json!({"code": "exact source ".repeat(400)}),
                });
                let mut result = self.message(Role::Tool, " datum".repeat(tokens));
                result.tool_call_id = Some(call_id);
                [call, result]
            })
            .collect()
    }
    fn request(&self, messages: Vec<Message>) -> ModelRequest {
        ModelRequest {
            model: "fake".into(),
            system_prompt: "Instructions".into(),
            messages,
            tools: vec![],
            max_output_tokens: None,
            ..Default::default()
        }
    }
    fn policy(
        &self,
        provider: Arc<dyn Provider>,
        models: Arc<dyn EpisodeModels>,
        cap: usize,
    ) -> Result<LcmContext> {
        LcmContext::new(
            self.store.clone(),
            provider,
            models,
            SummaryConfig {
                threshold_cap: cap,
                lcm: bubblepaw_runner::lcm::LcmConfig {
                    // Synthetic caps here measure only the prepared input.
                    output_reserve_tokens: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        )
    }
    fn lcm(&self, cap: usize) -> Result<(Arc<LcmContext>, Arc<Models>)> {
        let models = Arc::new(Models::default());
        let policy = Arc::new(self.policy(Script::normal(), models.clone(), cap)?);
        Ok((policy, models))
    }
    /// Prepares the session as a request with the policy's own provider. Every
    /// policy in this file is built with the stateless `Script::normal()`.
    async fn prepare(&self, policy: &LcmContext) -> Result<PreparedContext> {
        prepare_fresh(
            policy,
            Script::normal(),
            &self.session,
            self.request(self.store.messages(&self.session)?),
        )
        .await
    }
    fn save_episodes(
        &self,
        history: &[Message],
        count: usize,
        summary_tokens: usize,
    ) -> Result<()> {
        for i in 0..count {
            let episode = ContextEpisode {
                id: id(),
                session_id: self.session.clone(),
                ordinal: i + 1,
                first_message_id: history[2 * i].id.clone(),
                last_message_id: history[2 * i + 1].id.clone(),
                source_tokens: 35000,
                cap: 2200,
                origin_request_id: None,
                title: format!("title {i}"),
                summary: format!("summary {i}{}", " datum".repeat(summary_tokens)),
                model: "fake".into(),
                usage: None,
                reasoning: None,
                created_at: now(),
                chapter_id: String::new(),
            };
            let prev = self.store.episode_coverage_token(&self.session)?;
            self.store
                .save_episode_with_events(&episode, prev.as_deref(), &[])?;
        }
        Ok(())
    }
}
#[tokio::test]
async fn lcm_rebuilds_compacted_view_after_serving_wipe_without_summary_or_main_calls() -> Result<()>
{
    let fixture = Fixture::new()?;
    fixture.seed(&fixture.turns(4, 35000))?;
    let (policy, models) = fixture.lcm(100000)?;
    let first = fixture.prepare(&policy).await?;
    assert!(first.notice.is_some());
    let calls = models.calls.load(Ordering::SeqCst);
    assert!(calls > 0);
    let history = serde_json::to_vec(&fixture.store.messages(&fixture.session)?)?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    assert!(!episodes.is_empty());
    assert!(fixture.store.context_view(&fixture.session)?.is_some());
    drop(policy);

    fixture.store.serving_wipe()?;
    assert!(fixture.store.context_view(&fixture.session)?.is_none());
    let restarted = fixture.policy(Script::normal(), models.clone(), 100000)?;
    let recovered = fixture.prepare(&restarted).await?;
    assert!(restarted.estimated_tokens(&recovered.request) < 100000);
    assert_eq!(models.calls.load(Ordering::SeqCst), calls);
    assert_eq!(
        serde_json::to_vec(&fixture.store.messages(&fixture.session)?)?,
        history
    );
    let recovered_episodes = fixture.store.context_episodes(&fixture.session)?;
    assert_eq!(recovered_episodes.len(), episodes.len());
    for (before, after) in episodes.iter().zip(&recovered_episodes) {
        assert_eq!(
            (
                &before.id,
                &before.summary,
                &before.first_message_id,
                &before.last_message_id
            ),
            (
                &after.id,
                &after.summary,
                &after.first_message_id,
                &after.last_message_id
            )
        );
    }
    // Rebuilding creates fresh synthetic message IDs/timestamps; the ordered
    // model-facing content must still match the original selected view.
    let content = |request: &ModelRequest| {
        request.messages.iter().map(|message| json!({"role":message.role,"content":message.text(),"tool_calls":message.tool_calls,"tool_call_id":message.tool_call_id,"provider_state":message.provider_state,"is_error":message.is_error})).collect::<Vec<_>>()
    };
    assert_eq!(content(&first.request), content(&recovered.request));
    assert_eq!(first.request.system_prompt, recovered.request.system_prompt);
    assert_eq!(
        serde_json::to_vec(&fixture.prepare(&restarted).await?.request)?,
        serde_json::to_vec(&recovered.request)?
    );
    Ok(())
}

#[tokio::test]
async fn uncovered_tool_history_cannot_be_masked_into_a_fake_summary_apply() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.tool_rounds(6, 12000);
    f.seed(&history)?;
    let (policy, models) = f.lcm(60000)?;
    models.fail.store(true, Ordering::SeqCst);
    let error = match f.prepare(&policy).await {
        Err(error) => error,
        Ok(_) => panic!("uncovered tool results need a real summary"),
    };
    assert!(error.to_string().contains("fake exhausted retries"));
    assert!(f.store.context_view(&f.session)?.is_none());
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}

#[tokio::test]
async fn pressure_fallback_cannot_summarize_an_incomplete_call_group() -> Result<()> {
    let f = Fixture::new()?;
    let mut history = f.turns(2, 20000);
    let mut pending = f.message(Role::Assistant, "");
    pending.tool_calls.push(ToolCall {
        id: "unfinished-effect".into(),
        name: "js".into(),
        arguments: json!({"code":" datum".repeat(70000)}),
    });
    history.push(pending);
    f.seed(&history)?;
    f.save_episodes(&history, 2, 0)?;
    let (policy, models) = f.lcm(60000)?;
    let error = match f.prepare(&policy).await {
        Err(error) => error,
        Ok(_) => panic!("the unfinished tool call cannot be replaced by a summary"),
    };
    assert!(
        error
            .to_string()
            .contains("no complete messages can be compacted")
    );
    assert_eq!(models.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.store.context_episodes(&f.session)?.len(), 2);
    assert!(f.store.context_view(&f.session)?.is_none());
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}

#[tokio::test]
async fn canonical_chat_journal_does_not_compact_but_active_byte_pressure_is_checked() -> Result<()>
{
    let f = Fixture::new()?;
    let mut archived = f.message(Role::Assistant, "visible");
    archived.provider_state = Some(json!({"adapter":"chat-completions",
        "message_fields":{"reasoning_content":"native"},
        "opaque_stream_fragments":[{"event":"x".repeat(3 * 1024 * 1024)}]}));
    f.seed(&[f.message(Role::User, "short"), archived.clone()])?;
    let models = Arc::new(Models::default());
    models.summary_tokens.store(2000, Ordering::SeqCst);
    let policy = LcmContext::new(
        f.store.clone(),
        Script::normal(),
        models,
        SummaryConfig {
            threshold_cap: 100000,
            max_request_bytes: 4096,
            ..Default::default()
        },
        None,
    )?;
    let prepared = f.prepare(&policy).await?;
    assert!(prepared.notice.is_none());
    assert!(f.store.context_view(&f.session)?.is_none());
    assert_eq!(f.store.messages(&f.session)?[1], archived);
    assert!(serde_json::to_vec(&prepared.request)?.len() > 2 * 1024 * 1024);
    assert!(bubblepaw_core::prepared_request_bytes(&prepared.request)? < 4096);
    f.seed(&[f.message(Role::User, "active".repeat(1000))])?;
    let request = f.request(f.store.messages(&f.session)?);
    assert!(policy.estimated_tokens(&request) < 100000);
    let error = prepare_fresh(&policy, Script::normal(), &f.session, request)
        .await
        .expect_err("active byte overflow");
    assert!(
        error
            .to_string()
            .contains("prepared request exceeds the byte budget")
    );
    assert!(f.store.context_view(&f.session)?.is_none());
    Ok(())
}
#[path = "summarization/stored_classical.rs"]
mod stored_classical;
#[path = "summarization/tool_catalog.rs"]
mod tool_catalog;
