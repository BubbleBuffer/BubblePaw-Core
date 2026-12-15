#[path = "episode_worker/events.rs"]
mod events;
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_context::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    episodes::{EpisodeConfig, EpisodeSummaryInput},
    summarization::{SummarizingContext, SummaryConfig},
};
use bubblepaw_core::{
    CancellationToken, ContextPreparation, Harness, HarnessConfig, Message, ModelRequest,
    ModelResponse, Provider, Role, RunOptions, Store, StreamCallback, ToolCall, ToolRegistry,
    Usage,
};

fn new_episode_worker(
    store: Store,
    models: Arc<dyn EpisodeModels>,
    estimator: Arc<SummarizingContext>,
) -> Arc<EpisodeWorker> {
    EpisodeWorker::new_with_config(
        store,
        models,
        estimator,
        EpisodeConfig {
            summary_input: EpisodeSummaryInput::Episode,
            ..Default::default()
        },
    )
    .unwrap()
}
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

struct MainProvider;

#[tokio::test]
async fn completed_episode_background_planning_skips_unrelated_cold_bodies() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open_with_options(
        directory.path(),
        bubblepaw_core::StoreOptions {
            archive_after_days: 0,
            cold_min_messages: 0,
            cold_min_bytes: 0,
            cold_tail_messages: 0,
            cold_row_min_bytes: 0,
            ..Default::default()
        },
    )?;
    let session = store.create_session("cold background")?.id;
    let make = |index: usize| Message {
        id: format!("background-{index}"),
        session_id: session.clone(),
        role: if index.is_multiple_of(2) {
            Role::User
        } else {
            Role::Assistant
        },
        content: if index.is_multiple_of(2) {
            bubblepaw_core::text_blocks(format!("Original task {index}."))
        } else {
            bubblepaw_core::text_blocks(" datum".repeat(17_000))
        },
        origin: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        created_at: "2026-10-12T00:00:00Z".into(),
        ..Default::default()
    };
    let history: Vec<_> = (0..12).map(make).collect();
    store.append_batch(&history)?;
    let estimator = Arc::new(SummarizingContext::new(
        store.clone(),
        Arc::new(MainProvider),
        SummaryConfig::default(),
        None,
    )?);
    let models = Arc::new(Models::default());
    let worker = new_episode_worker(store.clone(), models.clone(), estimator.clone());
    worker.catch_up_until(&session, history.len()).await?;
    assert_eq!(store.context_episodes(&session)?.len(), 5);
    assert!(store.compress_cold_messages(&session)? > 0);
    let connection = rusqlite::Connection::open(store.chat_path(&session)?.unwrap())?;
    let data: String = connection.query_row(
        "SELECT data FROM messages WHERE message_id=?1",
        [&history[1].id],
        |row| row.get(0),
    )?;
    let mut data: serde_json::Value = serde_json::from_str(&data)?;
    assert_eq!(data["_row_codec"], "zstd-dict-v1");
    data["data"] = serde_json::json!("not-valid-base64!");
    connection.execute(
        "UPDATE messages SET data=?1 WHERE message_id=?2",
        rusqlite::params![data.to_string(), history[1].id],
    )?;
    drop(connection);
    assert!(store.messages(&session).is_err());
    let more: Vec<_> = (12..18).map(make).collect();
    store.append_batch(&more)?;
    // A fresh worker has no parsed-history or legacy-prefix cache to hide a read.
    let restarted = new_episode_worker(store.clone(), models.clone(), estimator);
    restarted.catch_up_until(&session, 18).await?;
    assert_eq!(store.context_episodes(&session)?.len(), 8);
    let summaries = models.summaries.lock().unwrap();
    assert_eq!(summaries.len(), 8);
    assert!(summaries[5].episode_text.contains(&*history[10].text()));
    assert!(summaries[5].episode_text.contains(&*history[11].text()));
    Ok(())
}

#[async_trait]
impl Provider for MainProvider {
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

#[derive(Default)]
struct Models {
    summaries: Mutex<Vec<SummaryInput>>,
    fail: AtomicBool,
    blank_summary: AtomicBool,
    protocol_summary: AtomicBool,
    fail_after_one: AtomicBool,
    revision: AtomicUsize,
    failures: Mutex<Vec<String>>,
    pause: AtomicBool,
    entered: Notify,
    release: Notify,
    active: AtomicUsize,
    peak: AtomicUsize,
    summary_repetitions: AtomicUsize,
}

#[async_trait]
impl EpisodeModels for Models {
    fn gather_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst) as u64
    }
    fn record_drain_failure(&self, session: &str, _error: &anyhow::Error) {
        self.failures.lock().unwrap().push(session.into());
    }
    async fn summarize(&self, input: SummaryInput) -> Result<SummaryResult> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let count = {
            let mut calls = self.summaries.lock().unwrap();
            calls.push(input);
            calls.len()
        };
        if self.pause.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst)
            || (self.fail_after_one.load(Ordering::SeqCst) && count > 1)
        {
            bail!("fake exhausted model retries");
        }
        Ok(SummaryResult {
            title: format!("Episode {count}"),
            summary: if self.protocol_summary.load(Ordering::SeqCst) {
                "<｜DSML｜function_calls><｜DSML｜invoke name=\"read\"/></｜DSML｜function_calls>"
                    .into()
            } else if self.blank_summary.load(Ordering::SeqCst) {
                " \n".into()
            } else {
                format!(
                    "# Episode {count}\n{}",
                    format!("Retained summary {count}.")
                        .repeat(1 + self.summary_repetitions.load(Ordering::SeqCst))
                )
            },
            model: "fake-summary".into(),
            usage: Usage::default(),
            reasoning: Some("summary reasoning".into()),
        })
    }
}

struct Fixture {
    store: Store,
    session: String,
    harness: Harness,
    estimator: Arc<SummarizingContext>,
}
impl Fixture {
    async fn new(turns: usize) -> Result<Self> {
        Self::with_provider(turns, Arc::new(MainProvider)).await
    }
    async fn with_provider(turns: usize, provider: Arc<dyn Provider>) -> Result<Self> {
        let store = Store::in_memory()?;
        let session = store.create_session("episode worker")?.id;
        let harness = Harness::new(
            store.clone(),
            provider.clone(),
            ToolRegistry::new(),
            HarnessConfig::default(),
        );
        for index in 0..turns {
            harness
                .prompt(&session, format!("request {index}"), RunOptions::default())
                .await?;
        }
        let estimator = Arc::new(SummarizingContext::new(
            store.clone(),
            provider,
            SummaryConfig::default(),
            None,
        )?);
        Ok(Self {
            store,
            session,
            harness,
            estimator,
        })
    }
    fn worker(&self, models: Arc<Models>) -> Arc<EpisodeWorker> {
        new_episode_worker(self.store.clone(), models, self.estimator.clone())
    }
}

async fn wait(worker: &EpisodeWorker, session: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), worker.wait_idle(session)).await?;
    Ok(())
}

#[tokio::test]
async fn small_source_wakes_without_model_calls_and_full_source_ignores_serving_threshold()
-> Result<()> {
    let fixture = Fixture::new(0).await?;
    let models = Arc::new(Models::default());
    let worker = fixture.worker(models.clone());
    let before = fixture.store.storage_stats()?.transaction_count;
    assert!(worker.trigger(&fixture.session, 0, 256_000));
    wait(&worker, &fixture.session).await?;
    assert!(models.summaries.lock().unwrap().is_empty());
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before);
    fixture
        .harness
        .prompt(&fixture.session, "one task", RunOptions::default())
        .await?;
    fixture
        .harness
        .prompt(&fixture.session, "continue", RunOptions::default())
        .await?;
    assert!(worker.trigger(&fixture.session, 1, 256_000));
    wait(&worker, &fixture.session).await?;
    assert!(!fixture.store.context_episodes(&fixture.session)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn model_failure_leaves_pending_rows_and_main_run_remains_usable() -> Result<()> {
    let fixture = Fixture::new(3).await?;
    let models = Arc::new(Models::default());
    models.fail.store(true, Ordering::SeqCst);
    let worker = fixture.worker(models.clone());
    let before = fixture.store.storage_stats()?.transaction_count;
    worker.trigger(&fixture.session, 50, 100);
    wait(&worker, &fixture.session).await?;
    assert!(fixture.store.context_episodes(&fixture.session)?.is_empty());
    assert_eq!(
        *models.failures.lock().unwrap(),
        vec![fixture.session.clone()]
    );
    assert!(
        fixture
            .store
            .context_subject_chapters(&fixture.session)?
            .is_empty()
    );
    assert!(
        fixture
            .store
            .context_decisions(&fixture.session)?
            .is_empty()
    );
    assert_eq!(fixture.store.storage_stats()?.transaction_count, before);
    fixture
        .harness
        .prompt(
            &fixture.session,
            "main run still works",
            RunOptions::default(),
        )
        .await?;
    models.fail.store(false, Ordering::SeqCst);
    // New ordinary wakes cannot spend another configured attempt on the same
    // failed source. Explicit work can retry after the provider recovers.
    assert!(worker.trigger(&fixture.session, 1, 100));
    wait(&worker, &fixture.session).await?;
    assert!(fixture.store.context_episodes(&fixture.session)?.is_empty());
    assert_eq!(models.summaries.lock().unwrap().len(), 1);
    worker.precompute(&fixture.session).await?;
    assert!(!fixture.store.context_episodes(&fixture.session)?.is_empty());
    assert_eq!(models.failures.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_triggers_are_single_flight_and_dirty_is_drained() -> Result<()> {
    let fixture = Fixture::new(3).await?;
    let models = Arc::new(Models::default());
    models.pause.store(true, Ordering::SeqCst);
    let worker = fixture.worker(models.clone());
    worker.trigger(&fixture.session, 50, 100);
    tokio::time::timeout(Duration::from_secs(15), models.entered.notified()).await?;
    fixture
        .harness
        .prompt(
            &fixture.session,
            "next committed turn",
            RunOptions::default(),
        )
        .await?;
    worker.trigger(&fixture.session, 70, 100);
    worker.trigger(&fixture.session, 80, 100);
    assert_eq!(models.summaries.lock().unwrap().len(), 1);
    models.release.notify_one();
    wait(&worker, &fixture.session).await?;
    assert_eq!(models.peak.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.store.context_episodes(&fixture.session)?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn stale_coverage_discards_old_result_and_replans_from_saved_coverage() -> Result<()> {
    let fixture = Fixture::new(7).await?;
    let delayed = Arc::new(Models::default());
    delayed.pause.store(true, Ordering::SeqCst);
    let delayed_worker = fixture.worker(delayed.clone());
    delayed_worker.trigger(&fixture.session, 50, 100);
    tokio::time::timeout(Duration::from_secs(15), delayed.entered.notified()).await?;
    let winner = Arc::new(Models::default());
    winner.fail_after_one.store(true, Ordering::SeqCst);
    let winner_worker = fixture.worker(winner);
    let before = fixture.store.storage_stats()?.transaction_count;
    winner_worker.trigger(&fixture.session, 50, 100);
    wait(&winner_worker, &fixture.session).await?;
    assert_eq!(fixture.store.context_episodes(&fixture.session)?.len(), 1);
    delayed.release.notify_one();
    wait(&delayed_worker, &fixture.session).await?;
    let episodes = fixture.store.context_episodes(&fixture.session)?;
    assert_eq!(episodes.len(), 6);
    assert!(
        delayed.summaries.lock().unwrap()[1]
            .previous_summary
            .is_some()
    );
    assert_eq!(
        fixture.store.storage_stats()?.transaction_count,
        before + episodes.len() as u64
    );
    Ok(())
}

#[tokio::test]
async fn abort_cancels_background_calls_and_prevents_new_wakes() -> Result<()> {
    let fixture = Fixture::new(3).await?;
    let models = Arc::new(Models::default());
    models.pause.store(true, Ordering::SeqCst);
    let worker = fixture.worker(models.clone());
    worker.trigger(&fixture.session, 50, 100);
    tokio::time::timeout(Duration::from_secs(15), models.entered.notified()).await?;
    worker.abort();
    wait(&worker, &fixture.session).await?;
    assert!(!worker.trigger(&fixture.session, 100, 100));
    assert!(fixture.store.context_episodes(&fixture.session)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn explicit_lossy_summary_budget_preserves_archive_and_continuation_context() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("worker-summary-input.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("summary input projection")?.id;
    let message = |role, content| Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session.clone(),
        role,
        content: bubblepaw_core::text_blocks(content),
        tool_calls: vec![],
        tool_call_id: None,
        origin: None,
        provider_state: None,
        created_at: "2026-10-08T00:00:00Z".into(),
        ..Default::default()
    };
    let request = "literal current request\n".repeat(150);
    let arguments = serde_json::json!({"code":"serialized call argument ".repeat(200)});
    let mut history = vec![message(Role::User, request.clone())];
    for round in 0..3 {
        let call_id = format!("round-{round}");
        let mut assistant = message(Role::Assistant, format!("literal assistant round {round}"));
        assistant.tool_calls.push(ToolCall {
            id: call_id.clone(),
            name: "synthetic".into(),
            arguments: arguments.clone(),
        });
        let mut output = message(Role::Tool, serde_json::json!({"handle":format!("process:{round}"),"status":"exited","exitCode":if round == 1 { 2 } else { 0 },"stdout":format!("CANONICAL_SECRET_DATUM{}"," datum".repeat(70000)),"stderr":""}).to_string());
        output.tool_call_id = Some(call_id);
        history.extend([assistant, output]);
    }
    history.push(message(Role::User, "next typed request".into()));
    let original = serde_json::to_vec(&history)?;
    store.append_batch(&history)?;
    let estimator = Arc::new(SummarizingContext::new(
        store.clone(),
        Arc::new(MainProvider),
        SummaryConfig::default(),
        None,
    )?);
    let models = Arc::new(Models::default());
    let worker = EpisodeWorker::new_with_config(
        store.clone(),
        models.clone(),
        estimator,
        bubblepaw_context::episodes::EpisodeConfig {
            summary_input: bubblepaw_context::episodes::EpisodeSummaryInput::Episode,
            tool_evidence_tokens: 4_000,
            ..Default::default()
        },
    )?;
    worker.precompute(&session).await?;
    let episodes = store.context_episodes(&session)?;
    let summaries = models.summaries.lock().unwrap();
    assert_eq!(summaries.len(), 3);
    for (round, input) in summaries.iter().enumerate() {
        let output = &history[2 + 2 * round];
        let chars = output.text().chars().count();
        assert!(input.episode_text.contains(&format!(
            "[tool output round-{round}, {chars} chars, {}]",
            if round == 1 { "error" } else { "ok" }
        )));
        assert!(input.episode_text.contains("CANONICAL_SECRET_DATUM"));
        assert!(input.episode_text.contains(&arguments.to_string()));
        assert!(input.episode_text.contains("excerpt clipped"));
        assert!(
            input
                .episode_text
                .contains(&format!("literal assistant round {round}"))
        );
        if round == 0 {
            assert!(input.episode_text.contains(&request));
            assert!(input.previous_summary.is_none());
            assert!(input.turn_request.is_none());
        } else {
            assert_eq!(
                input.previous_summary.as_ref(),
                Some(&episodes[round - 1].summary)
            );
            assert!(
                input
                    .turn_request
                    .as_ref()
                    .is_some_and(|text| text.contains(&request)
                        && text.contains(&history[0].id)
                        && text.contains("Typed request"))
            );
        }
    }
    assert_eq!(serde_json::to_vec(&store.messages(&session)?)?, original);
    Ok(())
}

// These tests exercise gathering/apply with deterministic episode-only models.
// Fork transport is covered separately by captured-request adapter tests.
#[path = "episode_worker/chapter_compat.rs"]
mod chapter_compat;

#[path = "episode_worker/retry.rs"]
mod retry;
