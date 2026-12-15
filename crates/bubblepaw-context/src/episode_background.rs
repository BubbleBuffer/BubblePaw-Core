//! Host-owned lifecycle wrapper for the shared episode worker.
//! Automatic episode gathering happens only under compaction pressure or manual
//! compaction; startup registers per-session worker cleanup without eager polling.
use crate::{episode_worker::EpisodeWorker, summarization::SummarizingContext};
use anyhow::Result;
use bubblepaw_core::{HarnessEvent, ModelRequest, Store};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;

/// The request an episode trigger starts from, resolved for each session it wakes.
pub type EpisodeTemplate = Arc<dyn Fn(&str) -> Result<ModelRequest> + Send + Sync>;

/// Filter deciding which sessions this background handle accepts.
pub type SessionFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct EpisodeBackground {
    worker: Arc<EpisodeWorker>,
    store: Store,
    cleanup_name: String,
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(0);

impl EpisodeBackground {
    /// A one-shot run waits this long for in-flight gathering so its usage is
    /// committed before exit.
    pub const ONE_SHOT_DRAIN: Duration = Duration::from_secs(60);
    /// A long-lived host (stdio, web) keeps a short bounded shutdown.
    pub const HOST_DRAIN: Duration = Duration::from_secs(5);

    /// Registers cleanup for root, native child, and hidden parallel-worker sessions
    /// without eagerly summarizing background episodes on turn or tool events.
    pub fn start(
        events: broadcast::Receiver<HarnessEvent>,
        store: Store,
        summary: Arc<SummarizingContext>,
        worker: Arc<EpisodeWorker>,
        template: EpisodeTemplate,
    ) -> Self {
        Self::start_filtered(events, store, summary, worker, template, Arc::new(|_| true))
    }

    pub fn start_filtered(
        _events: broadcast::Receiver<HarnessEvent>,
        store: Store,
        _summary: Arc<SummarizingContext>,
        worker: Arc<EpisodeWorker>,
        _template: EpisodeTemplate,
        _accepts_session: SessionFilter,
    ) -> Self {
        let weak_worker = Arc::downgrade(&worker);
        let cleanup_name = format!(
            "runner.episodes.{}",
            NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
        );
        store.set_session_cleanup(
            cleanup_name.clone(),
            Arc::new(move |session| {
                if let Some(worker) = weak_worker.upgrade() {
                    worker.cancel_session(session);
                }
                Ok(())
            }),
        );
        Self {
            worker,
            store,
            cleanup_name,
        }
    }

    pub async fn shutdown(self, timeout: Duration) {
        if tokio::time::timeout(timeout, self.worker.shutdown_wait())
            .await
            .is_err()
        {
            self.worker.record_shutdown_timeout(timeout);
            self.worker.abort();
        }
    }
}

impl Drop for EpisodeBackground {
    fn drop(&mut self) {
        self.worker.abort();
        self.store.remove_session_cleanup(&self.cleanup_name);
    }
}
