//! Immutable context chapters are a disposable model view over the unchanged archive.
use crate::RuntimeInventory;
use crate::episode_worker::EpisodeWorker;
use crate::episodes::complete_prefix_end;
use crate::history_snapshot::HistorySnapshot;
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, ContextBlock, ContextBlockKind, ContextChapter, ContextCheckpoint,
    ContextEpisode, ContextEvent, ContextEventKind, ContextPreparation, ContextStrategy,
    ContextSubjectChapter, ContextTrigger, ContextView, ContextWriter, Message, ModelRequest,
    ModelResponse, PrepareCall, PrepareMode, PreparedContext, Provider, Role, Store,
    SubjectChapterStatus, is_typed_user,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tiktoken_rs::CoreBPE;

#[path = "episode_fork.rs"]
mod episode_fork;
#[path = "summarization_context.rs"]
mod summarization_context;
#[path = "summarization_degraded.rs"]
mod summarization_degraded;
#[path = "summarization_episode_prefix.rs"]
mod summarization_episode_prefix;
#[path = "summarization_facts.rs"]
pub(crate) mod summarization_facts;
#[path = "summarization_gather.rs"]
mod summarization_gather;
#[path = "summarization_hook.rs"]
mod summarization_hook;
#[path = "summarization_legacy.rs"]
mod summarization_legacy;
#[path = "summarization_prepare.rs"]
mod summarization_prepare;
#[path = "summarization_settings.rs"]
mod summarization_settings;
#[path = "summarization_tokens.rs"]
pub(crate) mod summarization_tokens;
#[path = "summarization_view.rs"]
mod summarization_view;

pub use crate::episodes::LcmConfig;
#[doc(hidden)]
pub use summarization_hook::{built_after_prepare, has_inventory, prepare_main};
pub use summarization_settings::SurfaceRefresh;
use summarization_tokens::TokenCache;
pub use summarization_tokens::{IMAGE_ATTACHMENT_TOKENS, canonical_message_tokens};

impl LcmConfig {
    pub fn validate(&self) -> Result<()> {
        match self.compactor {
            crate::basic_lcm::LcmCompactor::Episodes => self.episodes.validate()?,
            crate::basic_lcm::LcmCompactor::Basic => self.episodes.validate_basic()?,
        }
        ensure!(
            self.raw_tail_tokens > 0,
            "context.lcm.raw_tail_tokens must be positive"
        );
        ensure!(
            self.apply_target_tokens != Some(0),
            "context.lcm.apply_target_tokens must be positive"
        );
        ensure!(
            self.child_compact_threshold_tokens != Some(0),
            "context.lcm.child_compact_threshold_tokens must be positive"
        );
        Ok(())
    }
    /// Automatic apply summarizes complete episodes until the request is at or
    /// below this: `apply_target_tokens` when set, else half the threshold.
    pub(crate) fn apply_target(&self, threshold: usize) -> usize {
        self.apply_target_tokens
            .unwrap_or(threshold / 2)
            .min(threshold)
    }
}

pub const HISTORY_RETRIEVAL_INSTRUCTION: &str = "Continue from this memory. Original messages remain available through the history_search and history_read tools. Retrieve only when a needed detail is missing, ambiguous or conflicting, or original wording is required; a fact being summarized does not itself require a lookup.";

#[doc(hidden)]
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[doc(hidden)]
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub const SUMMARY_PROMPT: &str = include_str!("summary_prompt.md");

#[derive(Clone, Debug)]
pub struct SummaryConfig {
    pub lcm: LcmConfig,
    pub context_window: Option<usize>,
    pub threshold_cap: usize,
    pub timeout: Duration,
    pub max_request_bytes: usize,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            lcm: LcmConfig::default(),
            context_window: None,
            threshold_cap: 200_000,
            timeout: Duration::from_secs(180),
            max_request_bytes: 2 * 1024 * 1024,
        }
    }
}

impl SummaryConfig {
    pub fn threshold(&self) -> usize {
        self.context_window
            .unwrap_or(self.threshold_cap)
            .min(self.threshold_cap)
            .saturating_sub(self.lcm.output_reserve_tokens)
    }
}

/// Local metadata is a capacity hint, not a tokenizer or an effective-window multiplier.
pub fn cached_context_window(path: &Path, model: &str) -> Option<usize> {
    let cache: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    cache["models"]
        .as_array()?
        .iter()
        .find(|entry| entry["slug"].as_str() == Some(model))?["context_window"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
}

#[derive(Default)]
struct Meter {
    signature: String,
    pending: usize,
    pending_bytes: usize,
    rendered_input: bool,
    anchor: Option<(usize, usize)>,
}

#[derive(Clone)]
pub struct SummarizingContext {
    store: Store,
    provider: Arc<dyn Provider>,
    worker: Arc<Mutex<Weak<EpisodeWorker>>>,
    config: SummaryConfig,
    notes: Option<Arc<dyn RuntimeInventory>>,
    tokenizer: &'static CoreBPE,
    meters: Arc<Mutex<HashMap<String, Meter>>>,
    captures: Arc<Mutex<HashMap<String, Arc<episode_fork::CapturedRequest>>>>,
    token_cache: Arc<Mutex<TokenCache>>,
    /// Per session: why the serving prefix changed and has not been reported yet.
    prefix_changes: Arc<Mutex<HashMap<String, String>>>,
    metadata: Option<(String, PathBuf)>,
    automatic: bool,
    surface_refresh: Option<SurfaceRefresh>,
    surface_rebinds: Arc<Mutex<HashSet<String>>>,
    /// Per session: the user turn in which a summary failed and was skipped.
    summary_failures: Arc<Mutex<HashMap<String, String>>>,
    live_window: Option<crate::CatalogWindowResolver>,
    context: Option<tokio::sync::watch::Receiver<Arc<crate::ContextLive>>>,
}

impl SummarizingContext {
    pub fn new(
        store: Store,
        provider: Arc<dyn Provider>,
        config: SummaryConfig,
        notes: Option<Arc<dyn RuntimeInventory>>,
    ) -> Result<Self> {
        config.lcm.validate()?;
        ensure!(
            config
                .context_window
                .is_none_or(|window| window > config.lcm.output_reserve_tokens),
            "Model context window must exceed the configured output reserve"
        );
        ensure!(
            config.threshold() > 0,
            "Context summarization threshold must be positive"
        );
        Ok(Self {
            store,
            provider,
            worker: Arc::new(Mutex::new(Weak::new())),
            config,
            notes,
            tokenizer: crate::episodes::token_encoder(),
            meters: Arc::default(),
            captures: Arc::default(),
            token_cache: Arc::default(),
            prefix_changes: Arc::default(),
            metadata: None,
            automatic: true,
            surface_refresh: None,
            surface_rebinds: Arc::default(),
            summary_failures: Arc::default(),
            live_window: None,
            context: None,
        })
    }

    /// Attach after constructing the worker, which itself holds the estimator.
    pub fn set_episode_worker(&self, worker: &Arc<EpisodeWorker>) {
        *self.worker.lock().unwrap() = Arc::downgrade(worker);
    }

    /// Capacity inferred for one model must not silently apply to a model override.
    pub fn with_model_metadata(mut self, model: String, path: PathBuf) -> Self {
        self.metadata = Some((model, path));
        self
    }

    #[doc(hidden)]
    pub fn config_for(&self, session: &str, model: &str) -> SummaryConfig {
        let mut config = self.config.clone();
        if self.context.is_some() {
            self.apply_live_context(&mut config, model);
        }
        if self
            .store
            .session(session)
            .is_ok_and(|s| s.parent_session_id.is_some())
            && let Some(threshold) = config.lcm.child_compact_threshold_tokens
        {
            config.threshold_cap = config.threshold_cap.min(threshold);
        }
        if self.live_window.is_none()
            && let Some((configured_model, path)) = &self.metadata
            && configured_model != model
        {
            config.context_window = cached_context_window(path, model);
        }
        config
    }

    #[doc(hidden)]
    pub fn shares_state_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.worker, &other.worker)
            && Arc::ptr_eq(&self.meters, &other.meters)
            && Arc::ptr_eq(&self.token_cache, &other.token_cache)
    }

    #[doc(hidden)]
    pub fn meter_pending(&self, session: &str) -> usize {
        self.meters.lock().unwrap()[session].pending
    }

    #[doc(hidden)]
    pub fn meter_anchor(&self, session: &str) -> Option<(usize, usize)> {
        self.meters.lock().unwrap()[session].anchor
    }

    #[doc(hidden)]
    pub fn token_cache_computations(&self) -> usize {
        self.token_cache.lock().unwrap().computations
    }

    fn tokens(&self, text: &str) -> usize {
        self.tokenizer.encode_ordinary(text).len()
    }

    fn excerpt(&self, text: &str, budget: usize) -> String {
        let mut tokens = self.tokenizer.encode_ordinary(text);
        tokens.truncate(budget);
        loop {
            if let Ok(text) = self.tokenizer.decode(&tokens) {
                return text;
            }
            if tokens.pop().is_none() {
                return String::new();
            }
        }
    }

    fn task_anchor(message: &Message) -> bool {
        is_typed_user(message)
            || (message.role == Role::User
                && message.origin == Some(bubblepaw_core::MessageOrigin::ChildTask))
    }

    fn task_anchors(&self, history: &[Message], cutoff: Option<usize>) -> Vec<Message> {
        let Some(cutoff) = cutoff else {
            return Vec::new();
        };
        let mut indices = Vec::new();
        if let Some(index) = history.iter().position(Self::task_anchor) {
            indices.push(index);
        }
        if let Some(index) = history
            .iter()
            .position(|m| m.origin == Some(bubblepaw_core::MessageOrigin::ChildTask))
            && !indices.contains(&index)
        {
            indices.push(index);
        }
        if let Some(index) = history.iter().rposition(is_typed_user)
            && !indices.contains(&index)
        {
            indices.push(index);
        }
        if let Some(index) = history.iter().rposition(Self::task_anchor)
            && !indices.contains(&index)
        {
            indices.push(index);
        }
        indices.retain(|index| *index <= cutoff);
        indices.sort_unstable();
        indices
            .into_iter()
            .map(|index| history[index].clone())
            .collect()
    }

    #[doc(hidden)]
    pub fn frozen_request(&self, session: &str, request: ModelRequest) -> Result<ModelRequest> {
        let threshold = self.config_for_request(session, &request).threshold();
        self.serving_view(session, request, threshold)
    }

    /// Wake episode work from committed-message events without preparing or changing the view.
    /// Returns true when the wake is handled without loading serving history.
    pub fn trigger_lcm_worker(&self, worker: &Arc<EpisodeWorker>, session: &str) -> Result<bool> {
        if !self.automatic() {
            return Ok(true);
        }
        if self
            .store
            .active_session_metadata(session)?
            .is_some_and(|session| session.context_strategy == ContextStrategy::Lcm)
        {
            worker.trigger(session, 0, 0);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn trigger_episode_worker(
        &self,
        worker: &Arc<EpisodeWorker>,
        session: &str,
        request: ModelRequest,
    ) -> Result<()> {
        if !self.automatic() {
            return Ok(());
        }
        if self.trigger_lcm_worker(worker, session)? {
            return Ok(());
        }
        let config = self.config_for_request(session, &request);
        let request = self.serving_view(session, request, config.threshold())?;
        let estimate = self.estimated_tokens(&request);
        let estimate = self
            .meters
            .lock()
            .unwrap()
            .get(session)
            .and_then(|meter| meter.anchor)
            .map(|(previous, measured)| measured.saturating_add(estimate).saturating_sub(previous))
            .unwrap_or(estimate);
        worker.trigger(session, estimate, config.threshold());
        Ok(())
    }

    #[doc(hidden)]
    pub fn synthetic(session: &str, role: Role, content: String) -> Message {
        Message {
            id: id(),
            session_id: session.into(),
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

    fn register_request(
        &self,
        session: &str,
        request: &ModelRequest,
        checkpoint: Option<&ContextCheckpoint>,
        chapters: &[ContextChapter],
    ) -> Result<usize> {
        let (estimated, rendered_input) = self.estimated_input(request);
        let signature = self.request_meter_signature(session, request, checkpoint, chapters)?;
        let mut meters = self.meters.lock().unwrap();
        if meters.len() >= 64 && !meters.contains_key(session) {
            meters.clear();
        }
        let meter = meters.entry(session.into()).or_default();
        if meter.signature != signature || meter.rendered_input != rendered_input {
            meter.signature = signature;
            meter.anchor = None;
        }
        meter.pending = estimated;
        meter.pending_bytes = bubblepaw_core::prepared_request_bytes(request)?;
        meter.rendered_input = rendered_input;
        Ok(meter
            .anchor
            .map(|(previous_estimate, measured)| {
                measured
                    .saturating_add(estimated)
                    .saturating_sub(previous_estimate)
                    .max(estimated)
            })
            .unwrap_or(estimated))
    }
}

#[cfg(test)]
#[path = "summarization_token_tests.rs"]
mod token_cache_tests;

#[cfg(test)]
#[path = "summarization_cache_tests.rs"]
mod cold_cache_tests;
