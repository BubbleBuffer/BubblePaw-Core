//! Background episode coverage. This never prepares or changes the compaction view.
use crate::{
    episode_models::{EpisodeModels, SummaryInput},
    episodes::{EpisodeConfig, EpisodeSummaryInput, text_tokens, token_excerpt},
    history_snapshot::HistorySnapshot,
    summarization::SummarizingContext,
};
use anyhow::Result;
use bubblepaw_core::{
    ContextEpisode, ContextEvent, ContextEventKind, ContextSubjectChapter, ContextTrigger,
    EpisodeBatch, Message, MessageOrigin, RequestKind, Role, Store, SubjectChapterStatus,
    is_typed_user,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, task::AbortHandle};

#[path = "episode_worker_chapters.rs"]
mod chapters;
#[path = "episode_worker_context.rs"]
mod context_provenance;
#[path = "episode_worker_events.rs"]
mod events;
#[path = "episode_worker_gather.rs"]
mod gather;
#[path = "episode_worker_render.rs"]
mod render;

#[cfg(test)]
use render::{render_episode, render_episode_with_budget, tool_evidence, tool_result_failed};
pub(crate) use render::{render_episode_range, render_task_anchor};

#[derive(Default)]
struct SessionWorker {
    running: bool,
    dirty: bool,
    task: Option<AbortHandle>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct GatherAttempt {
    pub(super) previous_coverage: Option<String>,
    pub(super) first_message_id: String,
    pub(super) last_message_id: String,
    pub(super) model_revision: u64,
    pub(super) main_route: Option<String>,
}

impl GatherAttempt {
    pub(super) fn suppresses(&self, next: &Self) -> bool {
        self.previous_coverage == next.previous_coverage
            && self.first_message_id == next.first_message_id
            && self.last_message_id == next.last_message_id
            && self.model_revision == next.model_revision
            // An absent or pending capture does not confirm a route change.
            && (next.main_route.is_none() || self.main_route == next.main_route)
    }
}

pub struct EpisodeWorker {
    pub(super) store: Store,
    pub(super) models: Arc<dyn EpisodeModels>,
    pub(super) estimator: Arc<SummarizingContext>,
    pub(super) config: EpisodeConfig,
    sessions: Mutex<HashMap<String, SessionWorker>>,
    idle: Notify,
    stopping: AtomicBool,
    pub(super) gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) failed_attempts: Mutex<HashMap<String, GatherAttempt>>,
    /// Diagnostics for a timed-out shutdown: model calls still running, and
    /// completed results per session awaiting an uncommitted derived batch.
    calls_in_flight: AtomicUsize,
    uncommitted_calls: Mutex<HashMap<String, usize>>,
}

impl EpisodeWorker {
    pub fn new(
        store: Store,
        models: Arc<dyn EpisodeModels>,
        estimator: Arc<SummarizingContext>,
    ) -> Arc<Self> {
        Self::new_with_config(store, models, estimator, EpisodeConfig::default())
            .expect("Default episode configuration is valid")
    }

    pub fn new_with_config(
        store: Store,
        models: Arc<dyn EpisodeModels>,
        estimator: Arc<SummarizingContext>,
        config: EpisodeConfig,
    ) -> Result<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self {
            store,
            models,
            estimator,
            config,
            sessions: Mutex::default(),
            idle: Notify::new(),
            stopping: AtomicBool::new(false),
            gates: Mutex::default(),
            failed_attempts: Mutex::default(),
            calls_in_flight: AtomicUsize::new(0),
            uncommitted_calls: Mutex::default(),
        }))
    }

    pub(super) fn session_exists(&self, session: &str) -> Result<bool> {
        Ok(self.store.active_session_metadata(session)?.is_some())
    }

    pub fn cancel_session(&self, session: &str) {
        self.estimator.forget_episode_capture(session);
        if let Some(state) = self.sessions.lock().unwrap().remove(session)
            && let Some(task) = state.task
        {
            task.abort();
        }
        self.gates.lock().unwrap().remove(session);
        self.failed_attempts.lock().unwrap().remove(session);
        self.uncommitted_calls.lock().unwrap().remove(session);
        self.idle.notify_waiters();
    }

    pub fn reconcile_sessions(&self, live: &[String]) {
        self.estimator.reconcile_episode_captures(live);
        let stale: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .keys()
            .filter(|id| !live.contains(id))
            .cloned()
            .collect();
        for session in stale {
            self.cancel_session(&session);
        }
    }

    /// Gather from complete source rounds independently of serving pressure.
    pub fn trigger(
        self: &Arc<Self>,
        session: &str,
        _context_estimate: usize,
        _threshold: usize,
    ) -> bool {
        if self.stopping.load(Ordering::Acquire) || !self.session_exists(session).unwrap_or(false) {
            return false;
        }
        let mut sessions = self.sessions.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return false;
        }
        let state = sessions.entry(session.into()).or_default();
        if state.running {
            state.dirty = true;
            return true;
        }
        state.running = true;
        state.dirty = false;
        let worker = self.clone();
        let session = session.to_owned();
        let task = tokio::spawn(async move {
            worker.run(session).await;
        });
        state.task = Some(task.abort_handle());
        true
    }

    /// Wait for the current wake and any triggers coalesced into it.
    pub async fn wait_idle(&self, session: &str) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self
                .sessions
                .lock()
                .unwrap()
                .get(session)
                .is_some_and(|s| s.running)
            {
                return;
            }
            notified.await;
        }
    }

    /// Prevent new wakes and allow in-flight coverage to finish.
    pub async fn shutdown_wait(&self) {
        self.stopping.store(true, Ordering::Release);
        let sessions: Vec<_> = self.sessions.lock().unwrap().keys().cloned().collect();
        for session in sessions {
            self.wait_idle(&session).await;
        }
        self.estimator.clear_episode_captures();
    }

    /// Trace in-flight calls and derived results a bounded shutdown may discard.
    /// Completed physical-attempt usage is preserved separately by its scope.
    pub fn record_shutdown_timeout(&self, drain_timeout: Duration) {
        let aborted = self.calls_in_flight.load(Ordering::Acquire);
        let uncommitted = self.uncommitted_calls.lock().unwrap().values().sum();
        self.models
            .record_shutdown_abort(aborted, uncommitted, drain_timeout);
    }

    pub(super) async fn counted<T>(
        &self,
        session: &str,
        kind: RequestKind,
        call: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        struct InFlight<'a>(&'a AtomicUsize);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.calls_in_flight.fetch_add(1, Ordering::AcqRel);
        let _in_flight = InFlight(&self.calls_in_flight);
        self.store.flush_request_usage(session)?;
        let (result, records) = bubblepaw_core::capture_request_usage_with_store(
            &self.store,
            session,
            None,
            kind,
            call,
        )
        .await;
        for record in records {
            self.store.queue_request_usage(record)?;
        }
        if result.is_err() {
            self.store.flush_request_usage(session)?;
        }
        if result.is_ok() {
            *self
                .uncommitted_calls
                .lock()
                .unwrap()
                .entry(session.into())
                .or_default() += 1;
        }
        result
    }

    /// Completed calls are no longer pending once their batch commits, or once
    /// a failed drain deliberately leaves the source uncovered.
    pub(super) fn settle_calls(&self, session: &str) {
        self.uncommitted_calls.lock().unwrap().remove(session);
    }

    /// Cancel remaining model calls after the host's bounded graceful shutdown.
    pub fn abort(&self) {
        self.stopping.store(true, Ordering::Release);
        self.estimator.clear_episode_captures();
        for state in self.sessions.lock().unwrap().values_mut() {
            if let Some(task) = state.task.take() {
                task.abort();
            }
            state.running = false;
            state.dirty = false;
        }
        self.idle.notify_waiters();
    }

    async fn run(&self, session: String) {
        loop {
            let _ = self
                .drain(
                    &session,
                    DrainOptions {
                        automatic_wake: true,
                        ..Default::default()
                    },
                )
                .await;
            let mut sessions = self.sessions.lock().unwrap();
            let Some(state) = sessions.get_mut(&session) else {
                return;
            };
            if state.dirty && !self.stopping.load(Ordering::Acquire) {
                state.dirty = false;
                continue;
            }
            state.running = false;
            state.task = None;
            self.idle.notify_waiters();
            return;
        }
    }

    /// Synchronous compaction catch-up shares the background worker's session gate.
    /// Only complete planned episodes ending before the unchanged newest tail are made.
    pub async fn catch_up_until(&self, session: &str, newest_tail_start: usize) -> Result<()> {
        self.drain(
            session,
            DrainOptions {
                end_limit: Some(newest_tail_start),
                ..Default::default()
            },
        )
        .await
    }

    /// Deterministic background-equivalent work for hosts that need to observe failures.
    pub async fn precompute(&self, session: &str) -> Result<()> {
        self.drain(session, DrainOptions::default()).await
    }

    /// Explicit compaction bypasses activation and episode-size thresholds. Focus
    /// is local to this drain and is never retained by background workers.
    pub async fn compact_until(
        &self,
        session: &str,
        end: usize,
        focus: Option<&str>,
    ) -> Result<()> {
        self.compact_until_with_config(session, end, focus, None)
            .await
    }

    /// Explicit compaction using window-scaled episode bounds when `config` is supplied.
    pub async fn compact_until_with_config(
        &self,
        session: &str,
        end: usize,
        focus: Option<&str>,
        config: Option<EpisodeConfig>,
    ) -> Result<()> {
        self.drain(
            session,
            DrainOptions {
                end_limit: Some(end),
                manual: Some(focus),
                config,
                ..Default::default()
            },
        )
        .await
    }

    /// Pressure admission rechecks after each completed episode, so a later
    /// unrelated gather cannot delay a request which already fits. Force permits
    /// one short complete episode only after ordinary cadence has no next range.
    pub async fn gather_pressure_step(
        &self,
        session: &str,
        end: usize,
        force: bool,
        expected_coverage: Option<String>,
    ) -> Result<()> {
        self.gather_pressure_step_with_config(session, end, force, expected_coverage, None)
            .await
    }

    /// Pressure admission step using window-scaled episode bounds when `config` is supplied.
    pub async fn gather_pressure_step_with_config(
        &self,
        session: &str,
        end: usize,
        force: bool,
        expected_coverage: Option<String>,
        config: Option<EpisodeConfig>,
    ) -> Result<()> {
        self.models.record_pressure_gather(session, force);
        self.drain(
            session,
            DrainOptions {
                end_limit: Some(end),
                manual: force.then_some(None),
                one_episode: true,
                expected_coverage: Some(expected_coverage),
                config,
                ..Default::default()
            },
        )
        .await
    }

    async fn drain(&self, session: &str, options: DrainOptions<'_>) -> Result<()> {
        let result = self.drain_inner(session, options).await;
        self.store.flush_request_usage(session)?;
        self.settle_calls(session);
        if let Err(error) = &result {
            self.models.record_drain_failure(session, error);
        }
        result
    }
}

#[derive(Default)]
pub(super) struct DrainOptions<'a> {
    pub end_limit: Option<usize>,
    pub manual: Option<Option<&'a str>>,
    pub one_episode: bool,
    pub expected_coverage: Option<Option<String>>,
    pub automatic_wake: bool,
    pub config: Option<EpisodeConfig>,
}

pub(super) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(super) fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// An episode stored before today's validation may hold invalid memory. It is
/// never shown as PREVIOUS EPISODE; the last valid summary, or none, is.
pub(super) fn last_valid_summary(episodes: &[ContextEpisode]) -> Option<String> {
    episodes
        .iter()
        .rev()
        .find(|episode| {
            crate::episode_models::summary_output_reason("summary", &episode.summary).is_none()
        })
        .map(|episode| episode.summary.clone())
}

#[cfg(test)]
#[path = "episode_worker_input_tests.rs"]
mod summary_input_tests;
