use anyhow::{Result, bail};
#[path = "summarization/chapter_ids.rs"]
mod chapter_ids;
#[path = "summarization/compaction_target.rs"]
mod compaction_target;
#[allow(unused_imports)]
use crate::hook;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextEpisode, ContextSubjectChapter, EpisodeBatch, Message, ModelRequest,
    ModelResponse, PreparedContext, Provider, Role, Store, StreamCallback, SubjectChapterStatus,
    ToolCall, Usage,
};
use bubblepaw_runner::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    summarization::{SummarizingContext, SummaryConfig},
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
    fail_after_one: AtomicBool,
    pause: AtomicBool,
    pause_on_call: AtomicUsize,
    pressure_entered: Notify,
    entered: Notify,
    release: Notify,
    active: AtomicUsize,
    peak: AtomicUsize,
    summary_tokens: AtomicUsize,
}
#[async_trait]
impl EpisodeModels for Models {
    fn record_pressure_gather(&self, _: &str, _: bool) {
        self.pressure_entered.notify_one();
    }
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        if self.pause.swap(false, Ordering::SeqCst)
            || self.pause_on_call.load(Ordering::SeqCst) == count
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst)
            || (self.fail_after_one.load(Ordering::SeqCst) && count > 1)
        {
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
    fn policy(&self, provider: Arc<dyn Provider>, cap: usize) -> Result<SummarizingContext> {
        SummarizingContext::new(
            self.store.clone(),
            provider,
            SummaryConfig {
                threshold_cap: cap,
                lcm: bubblepaw_runner::summarization::LcmConfig {
                    // Synthetic caps here measure only the prepared input.
                    output_reserve_tokens: 0,
                    // These tests measure admission alone: the apply target
                    // equals the threshold. Target behaviour has its own file.
                    apply_target_tokens: Some(cap),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        )
    }
    fn worker(
        &self,
        cap: usize,
    ) -> Result<(Arc<SummarizingContext>, Arc<EpisodeWorker>, Arc<Models>)> {
        let policy = Arc::new(self.policy(Script::normal(), cap)?);
        let models = Arc::new(Models::default());
        let worker = new_episode_worker(self.store.clone(), models.clone(), policy.clone());
        policy.set_episode_worker(&worker);
        Ok((policy, worker, models))
    }
    /// Prepares the session as a request with the policy's own provider. Every
    /// policy in this file is built with the stateless `Script::normal()`.
    async fn prepare(&self, policy: &SummarizingContext) -> Result<PreparedContext> {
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
        closed: bool,
    ) -> Result<()> {
        let mut chapter = ContextSubjectChapter {
            id: id(),
            session_id: self.session.clone(),
            ordinal: 1,
            first_episode_ordinal: 1,
            last_episode_ordinal: 1,
            status: SubjectChapterStatus::Open,
            description: None,
            summary: None,
            related_ids: vec![],
            related_evidence: vec![],
            decisions: None,
            sections: None,
            model: None,
            usage: None,
            reasoning: None,
        };
        for i in 0..count {
            chapter.last_episode_ordinal = i + 1;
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
                chapter_id: chapter.id.clone(),
            };
            let close_after_episode = if closed && i + 1 == count {
                let mut c = chapter.clone();
                c.status = SubjectChapterStatus::Closed;
                c.description = Some("subject".into());
                c.summary = Some("FUTURE_CHAPTER_SECRET".into());
                c.model = Some("fake".into());
                Some(c)
            } else {
                None
            };
            self.store.save_episode_batch(&EpisodeBatch {
                episode,
                decisions: vec![],
                open_chapter: chapter.clone(),
                closed_chapter: None,
                close_after_episode,
                expected_previous_coverage: self.store.episode_coverage_token(&self.session)?,
            })?;
        }
        Ok(())
    }
}
#[tokio::test]
async fn lcm_rebuilds_compacted_view_after_serving_wipe_without_summary_or_main_calls() -> Result<()>
{
    let fixture = Fixture::new()?;
    fixture.seed(&fixture.turns(4, 35000))?;
    let (policy, worker, models) = fixture.worker(100000)?;
    let first = fixture.prepare(&policy).await?;
    assert!(first.notice.is_some());
    let calls = models.calls.load(Ordering::SeqCst);
    assert!(calls > 0);
    let history = serde_json::to_vec(&fixture.store.messages(&fixture.session)?)?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    assert!(!episodes.is_empty());
    assert!(fixture.store.context_view(&fixture.session)?.is_some());
    drop(worker);
    drop(policy);

    fixture.store.serving_wipe()?;
    assert!(fixture.store.context_view(&fixture.session)?.is_none());
    let restarted = fixture.policy(Script::normal(), 100000)?;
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

/// Sessions saved by older releases with the retired Classical strategy still compact,
/// on the same branch-first episode path as every other session.
#[tokio::test]
async fn stored_classical_session_over_threshold_compacts_and_serves_its_next_turn() -> Result<()> {
    let fixture = Fixture::with_strategy(bubblepaw_core::ContextStrategy::Classical)?;
    fixture.seed(&fixture.turns(4, 35000))?;
    let (policy, _worker, _models) = fixture.worker(100000)?;
    let first = fixture.prepare(&policy).await?;
    assert!(first.notice.is_some());
    assert!(fixture.store.context_view(&fixture.session)?.is_some());
    assert!(policy.estimated_tokens(&first.request) < 100000);
    fixture.seed(&fixture.turns(1, 100))?;
    let next = fixture.prepare(&policy).await?;
    assert!(policy.estimated_tokens(&next.request) < 100000);
    Ok(())
}

#[tokio::test]
async fn uncovered_tool_history_cannot_be_masked_into_a_fake_summary_apply() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.tool_rounds(6, 12000);
    f.seed(&history)?;
    let (policy, _worker, models) = f.worker(60000)?;
    models.fail.store(true, Ordering::SeqCst);
    let error = match f.prepare(&policy).await {
        Err(error) => error,
        Ok(_) => panic!("uncovered tool results need a real summary"),
    };
    assert!(error.to_string().contains("Context summarization failed"));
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
    f.save_episodes(&history, 2, 0, false)?;
    let (policy, _worker, models) = f.worker(60000)?;
    let error = match f.prepare(&policy).await {
        Err(error) => error,
        Ok(_) => panic!("the unfinished tool call cannot be replaced by a summary"),
    };
    assert!(error.to_string().contains("retained recent input"));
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
    let policy = SummarizingContext::new(
        f.store.clone(),
        Script::normal(),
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
#[path = "summarization/support.rs"]
mod support;
use support::new_episode_worker;
#[path = "summarization/tool_catalog.rs"]
mod tool_catalog;
#[tokio::test]
async fn failed_catchup_after_partial_success_never_publishes_a_new_view() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.turns(5, 35_000);
    f.seed(&history)?;
    let (policy, _worker, models) = f.worker(60_000)?;
    models.fail_after_one.store(true, Ordering::SeqCst);
    let error = match f.prepare(&policy).await {
        Err(error) => error,
        Ok(_) => panic!("second summary fails"),
    };
    assert!(error.to_string().contains("gathering failed"));
    assert_eq!(f.store.context_episodes(&f.session)?.len(), 1);
    assert!(f.store.context_view(&f.session)?.is_none());
    assert_eq!(f.store.messages(&f.session)?, history);
    models.fail_after_one.store(false, Ordering::SeqCst);
    let prepared = f.prepare(&policy).await?;
    assert!(prepared.notice.is_some());
    let view = f.store.context_view(&f.session)?.unwrap();
    let frontier = f
        .store
        .context_view_frontier_message_id(&f.session, view.frontier)?
        .unwrap();
    let end = history.iter().position(|m| m.id == frontier).unwrap() + 1;
    assert_eq!(
        &prepared.request.messages[view.prefix.len()..],
        &history[end..]
    );
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}
#[tokio::test]
async fn pressure_admits_after_needed_background_episode_without_waiting_for_next_job() -> Result<()>
{
    let f = Fixture::new()?;
    let history = f.turns(4, 35_000);
    f.seed(&history)?;
    let (policy, worker, models) = f.worker(110_000)?;
    models.pause.store(true, Ordering::SeqCst);
    models.pause_on_call.store(2, Ordering::SeqCst);
    worker.trigger(&f.session, 0, 0);
    models.entered.notified().await;
    let mut preparing = tokio::spawn({
        let policy = policy.clone();
        let session = f.session.clone();
        let request = f.request(history.clone());
        async move { prepare_fresh(&*policy, Script::normal(), &session, request).await }
    });
    models.pressure_entered.notified().await;
    models.release.notify_one();
    models.entered.notified().await;
    let admitted = tokio::time::timeout(std::time::Duration::from_secs(2), &mut preparing).await;
    models.release.notify_one();
    worker.wait_idle(&f.session).await;
    let prepared = admitted
        .expect("one completed background episode must admit while the next is pending")??;
    assert!(prepared.notice.is_some());
    let view = f.store.context_view(&f.session)?.unwrap();
    assert_eq!(
        &prepared.request.messages[view.prefix.len()..],
        &history[2..]
    );
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}
#[path = "summarization/chapter_compat.rs"]
mod chapter_compat;
