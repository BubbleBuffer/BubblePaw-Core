#[allow(unused_imports)]
use crate::episode_fixture;
#[allow(unused_imports)]
use crate::hook;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, EventKind, Harness, HarnessConfig, HarnessEvent, ModelRequest,
    ModelResponse, Provider, RunOptions, Store, StreamCallback, ToolRegistry, Usage,
};
use bubblepaw_runner::{
    episode_background::EpisodeBackground,
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    summarization::{SummarizingContext, SummaryConfig},
    usage::{UsageSettings, session_usage},
};
use episode_fixture::new_episode_worker;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct MainModel;
#[async_trait]
impl Provider for MainModel {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: " abc".repeat(35_000),
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct Models {
    summaries: AtomicUsize,
}
#[async_trait]
impl EpisodeModels for Models {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        Ok(SummaryResult {
            title: "Episode".into(),
            summary: "# Episode\nRetained facts.".into(),
            model: "fake-summary".into(),
            usage: Usage::default(),
            reasoning: Some("fake reasoning".into()),
        })
    }
}

fn tpl() -> ModelRequest {
    ModelRequest {
        model: "fake-main".into(),
        ..Default::default()
    }
}
fn mk_summary(store: &Store, provider: Arc<dyn Provider>) -> Result<Arc<SummarizingContext>> {
    let cfg = SummaryConfig {
        threshold_cap: 100_000,
        ..Default::default()
    };
    Ok(Arc::new(SummarizingContext::new(
        store.clone(),
        provider,
        cfg,
        None,
    )?))
}
fn mk_harness(
    store: &Store,
    provider: Arc<dyn Provider>,
    summary: Arc<SummarizingContext>,
) -> Harness {
    let cfg = HarnessConfig {
        model: "fake-main".into(),
        context: summary,
        ..Default::default()
    };
    Harness::new(store.clone(), provider, ToolRegistry::new(), cfg)
}

#[tokio::test]
async fn turns_below_threshold_do_not_eagerly_summarize_in_background() -> Result<()> {
    let store = Store::in_memory()?;
    let sid = store.create_session("no eager episodes")?.id;
    let provider: Arc<dyn Provider> = Arc::new(MainModel);
    let summary = mk_summary(&store, provider.clone())?;
    let models = Arc::new(Models::default());
    let harness = mk_harness(&store, provider, summary.clone());
    let worker = new_episode_worker(store.clone(), models.clone(), summary.clone());
    let bg = EpisodeBackground::start(
        harness.subscribe(),
        store.clone(),
        summary.clone(),
        worker,
        hook::fixed_template(tpl()),
    );
    for text in ["first", "second"] {
        harness.prompt(&sid, text, RunOptions::default()).await?;
    }
    let mut req = tpl();
    req.messages = store.messages(&sid)?;
    let before = hook::prepare_fresh(&*summary, Arc::new(MainModel), &sid, req.clone())
        .await?
        .request;
    bg.shutdown(Duration::from_secs(10)).await;
    let after = hook::prepare_fresh(&*summary, Arc::new(MainModel), &sid, req)
        .await?
        .request;
    assert_eq!(serde_json::to_vec(&before)?, serde_json::to_vec(&after)?);
    assert_eq!(models.summaries.load(Ordering::SeqCst), 0);
    assert!(store.context_episodes(&sid)?.is_empty());
    assert!(store.context_chapters(&sid)?.is_empty());
    Ok(())
}

struct SlowModels {
    delay: Duration,
    aborted: Mutex<Option<(usize, usize)>>,
}
#[async_trait]
impl EpisodeModels for SlowModels {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        tokio::time::sleep(self.delay).await;
        Ok(SummaryResult {
            title: "Episode".into(),
            summary: "# Episode\nRetained facts.".into(),
            model: "fake-summary".into(),
            usage: Usage {
                input_tokens: 1234,
                output_tokens: 56,
                ..Usage::default()
            },
            reasoning: None,
        })
    }
    fn record_shutdown_abort(&self, aborted: usize, lost: usize, _: Duration) {
        *self.aborted.lock().unwrap() = Some((aborted, lost));
    }
}

async fn finish_one_shot(
    delay: Duration,
    drain: Duration,
) -> Result<(Store, String, Arc<SlowModels>)> {
    let store = Store::in_memory()?;
    let sid = store.create_session("one-shot exit")?.id;
    let provider: Arc<dyn Provider> = Arc::new(MainModel);
    let summary = mk_summary(&store, provider.clone())?;
    let models = Arc::new(SlowModels {
        delay,
        aborted: Mutex::new(None),
    });
    let worker = new_episode_worker(store.clone(), models.clone(), summary.clone());
    let harness = mk_harness(&store, provider, summary.clone());
    let bg = EpisodeBackground::start(
        harness.subscribe(),
        store.clone(),
        summary,
        worker.clone(),
        hook::fixed_template(tpl()),
    );
    harness.prompt(&sid, "first", RunOptions::default()).await?;
    worker.trigger(&sid, 0, 0);
    bg.shutdown(drain).await;
    Ok((store, sid, models))
}

#[tokio::test]
async fn one_shot_drain_commits_a_slow_in_flight_gather_into_session_usage() -> Result<()> {
    let (store, sid, models) = finish_one_shot(
        Duration::from_millis(500),
        EpisodeBackground::ONE_SHOT_DRAIN,
    )
    .await?;
    assert_eq!(store.context_episodes(&sid)?.len(), 1);
    let u = session_usage(&store, &sid, &UsageSettings::default())?;
    assert_eq!(
        (u.own.tokens.input_tokens, u.own.tokens.output_tokens),
        (1234, 56)
    );
    assert_eq!(*models.aborted.lock().unwrap(), None);
    Ok(())
}

#[tokio::test]
async fn timed_out_drain_traces_the_aborted_call_before_aborting() -> Result<()> {
    let (store, sid, models) =
        finish_one_shot(Duration::from_secs(30), Duration::from_millis(200)).await?;
    assert!(store.context_episodes(&sid)?.is_empty());
    assert_eq!(*models.aborted.lock().unwrap(), Some((1, 0)));
    assert_eq!(
        session_usage(&store, &sid, &UsageSettings::default())?
            .own
            .tokens
            .input_tokens,
        0
    );
    Ok(())
}

#[tokio::test]
async fn session_settled_events_do_not_eagerly_summarize_visible_or_hidden_sessions() -> Result<()>
{
    let store = Store::in_memory()?;
    let visible = store.create_session("ordinary chat")?;
    let hidden = store.create_session_with_visibility(
        "internal worker",
        Default::default(),
        Some(&visible.id),
        true,
    )?;
    let native = store.create_session_with_visibility(
        "native child",
        Default::default(),
        Some(&visible.id),
        false,
    )?;
    let provider: Arc<dyn Provider> = Arc::new(MainModel);
    let cfg = HarnessConfig {
        model: "fake-main".into(),
        ..Default::default()
    };
    let harness = Harness::new(store.clone(), provider.clone(), ToolRegistry::new(), cfg);
    for s in [&visible, &native, &hidden] {
        for task in ["first", "second"] {
            harness.prompt(&s.id, task, RunOptions::default()).await?;
        }
    }
    let summary = mk_summary(&store, provider)?;
    let models = Arc::new(Models::default());
    let worker = new_episode_worker(store.clone(), models.clone(), summary.clone());
    let (events, receiver) = tokio::sync::broadcast::channel(16);
    let wake = |s: &str, sequence| HarnessEvent {
        sequence,
        durable: true,
        origin: None,
        session_id: s.into(),
        run_id: String::new(),
        created_at: String::new(),
        kind: EventKind::SessionSettled {},
    };
    events.send(wake(&hidden.id, 1))?;
    events.send(wake(&native.id, 2))?;
    events.send(wake(&visible.id, 3))?;
    let bg = EpisodeBackground::start(
        receiver,
        store.clone(),
        summary,
        worker.clone(),
        hook::fixed_template(tpl()),
    );
    tokio::task::yield_now().await;
    bg.shutdown(Duration::from_secs(10)).await;
    for s in [&visible.id, &native.id, &hidden.id] {
        assert!(store.context_episodes(s)?.is_empty());
    }
    assert_eq!(models.summaries.load(Ordering::SeqCst), 0);

    // Explicit precompute still summarizes each session on demand.
    for s in [&visible.id, &native.id, &hidden.id] {
        worker.precompute(s).await?;
        assert_eq!(store.context_episodes(s)?.len(), 2);
    }
    assert_eq!(models.summaries.load(Ordering::SeqCst), 6);
    Ok(())
}

#[path = "episode_background/runner_policy.rs"]
mod runner_policy;
