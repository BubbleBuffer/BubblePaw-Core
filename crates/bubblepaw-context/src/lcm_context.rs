//! Single-stage LCM `ContextPreparation` implementation.
use crate::{
    CatalogWindowResolver, ContextLive, RuntimeInventory,
    episode_models::{EpisodeFork, EpisodeModels},
    history_snapshot::HistorySnapshot,
    lcm::SummaryConfig,
    lcm_tokens::{
        IMAGE_ATTACHMENT_TOKENS, TokenCache, canonical_message_tokens, message_fingerprint,
        source_reasoning_tokens,
    },
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bubblepaw_core::{
    ContextPreparation, ContextWriter, Message, ModelRequest, ModelResponse, PrepareCall,
    PrepareMode, PreparedContext, Provider, Role, Store, StoreError,
};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use tiktoken_rs::CoreBPE;

#[path = "lcm_context_compact.rs"]
mod compact;
#[path = "lcm_context_fork.rs"]
mod fork;
#[path = "lcm_context_meter.rs"]
mod meter;
#[path = "lcm_context_summarize.rs"]
mod summarize;
#[path = "lcm_context_view.rs"]
mod view;
pub use view::{built_after_prepare, has_inventory, prepare_main};

/// Prepare a new host-owned prompt component for an applied compaction. The
/// returned metadata is published atomically with that view, never on reuse.
pub type SurfaceRefresh =
    Arc<dyn Fn(&str, &str) -> Result<Option<bubblepaw_core::ContextSurfaceRebind>> + Send + Sync>;

/// The host's current task list for a session, as the text to send after a
/// compaction. The flag says whether the session can open original messages.
/// `None` sends nothing.
pub type TaskList = Arc<dyn Fn(&str, bool) -> Result<Option<String>> + Send + Sync>;

#[derive(Default)]
pub(super) struct Meter {
    pub(super) signature: String,
    pub(super) pending: usize,
    pub(super) pending_bytes: usize,
    pub(super) rendered_input: bool,
    pub(super) anchor: Option<(usize, usize)>,
}

#[derive(Clone)]
pub struct LcmContext {
    pub(super) store: Store,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) models: Arc<dyn EpisodeModels>,
    pub(super) config: SummaryConfig,
    notes: Option<Arc<dyn RuntimeInventory>>,
    pub(super) tokenizer: &'static CoreBPE,
    pub(super) meters: Arc<Mutex<HashMap<String, Meter>>>,
    pub(super) captures: Arc<Mutex<HashMap<String, Arc<fork::CapturedRequest>>>>,
    token_cache: Arc<Mutex<TokenCache>>,
    pub(super) prefix_changes: Arc<Mutex<HashMap<String, String>>>,
    /// What the model reads last after the summary just applied: kind and text.
    pub(super) continuations: Arc<Mutex<HashMap<String, (&'static str, String)>>>,
    automatic: bool,
    pub(super) surface_refresh: Option<SurfaceRefresh>,
    task_list: Option<TaskList>,
    pub(super) surface_rebinds: Arc<Mutex<HashSet<String>>>,
    pub(super) summary_failures: Arc<Mutex<HashMap<String, String>>>,
    live_window: Option<CatalogWindowResolver>,
    context: Option<tokio::sync::watch::Receiver<Arc<ContextLive>>>,
}

impl LcmContext {
    pub fn new(
        store: Store,
        provider: Arc<dyn Provider>,
        models: Arc<dyn EpisodeModels>,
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
            models,
            config,
            notes,
            tokenizer: crate::lcm_tokens::token_encoder(),
            meters: Arc::default(),
            captures: Arc::default(),
            token_cache: Arc::default(),
            prefix_changes: Arc::default(),
            continuations: Arc::default(),
            automatic: true,
            surface_refresh: None,
            task_list: None,
            surface_rebinds: Arc::default(),
            summary_failures: Arc::default(),
            live_window: None,
            context: None,
        })
    }

    pub fn with_auto_summarize(mut self, enabled: bool) -> Self {
        self.automatic = enabled;
        self
    }

    pub fn with_surface_refresh(mut self, refresh: SurfaceRefresh) -> Self {
        self.surface_refresh = Some(refresh);
        self
    }

    /// Send the task list again after every applied compaction.
    pub fn with_task_list(mut self, list: TaskList) -> Self {
        self.task_list = Some(list);
        self
    }

    pub fn with_live_context(
        mut self,
        context: tokio::sync::watch::Receiver<Arc<ContextLive>>,
        catalog_window: CatalogWindowResolver,
    ) -> Self {
        self.context = Some(context);
        self.live_window = Some(catalog_window);
        self
    }

    pub fn automatic(&self) -> bool {
        self.context
            .as_ref()
            .map_or(self.automatic, |context| context.borrow().auto_summarize)
    }

    #[doc(hidden)]
    pub fn meter_pending(&self, session: &str) -> usize {
        self.meters
            .lock()
            .unwrap()
            .get(session)
            .map_or(0, |m| m.pending)
    }

    #[doc(hidden)]
    pub fn meter_anchor(&self, session: &str) -> Option<(usize, usize)> {
        self.meters.lock().unwrap().get(session)?.anchor
    }

    #[doc(hidden)]
    pub fn token_cache_computations(&self) -> usize {
        self.token_cache.lock().unwrap().computations
    }

    #[doc(hidden)]
    pub fn episode_fork_route(&self, session: &str) -> Option<String> {
        self.captures
            .lock()
            .unwrap()
            .get(session)
            .and_then(|saved| saved.confirmed_route())
    }

    #[doc(hidden)]
    pub fn episode_fork(
        &self,
        session: &str,
        first: &str,
        last: &str,
    ) -> Result<Option<EpisodeFork>> {
        let snapshot = HistorySnapshot::index(&self.store, session)?;
        let config = self.config_for(session, "");
        Ok(self
            .build_fork(session, &snapshot, first, last, last, &config)?
            .map(|(fork, _)| fork))
    }

    pub(super) fn tokens(&self, text: &str) -> usize {
        self.tokenizer.encode_ordinary(text).len()
    }

    #[doc(hidden)]
    pub fn message_tokens(&self, message: &Message) -> usize {
        let key = message_fingerprint(message);
        if let Some(count) = self.token_cache.lock().unwrap().counts.get(&key).copied() {
            return count;
        }
        let count = canonical_message_tokens(message);
        let mut cache = self.token_cache.lock().unwrap();
        cache.computations += 1;
        cache.insert(key, count);
        count
    }

    pub(super) fn source_message_tokens(&self, message: &Message) -> usize {
        self.message_tokens(message)
            .saturating_add(source_reasoning_tokens(self.tokenizer, message))
    }

    fn image_attachment_tokens(&self, request: &ModelRequest) -> usize {
        if !self.provider.capabilities(&request.model).image_input {
            return 0;
        }
        let ids: HashSet<String> = request
            .messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .flat_map(|message| message.images())
            .map(|image| image.id.clone())
            .collect();
        ids.len().saturating_mul(IMAGE_ATTACHMENT_TOKENS)
    }

    pub fn estimated_tokens(&self, request: &ModelRequest) -> usize {
        self.estimated_input(request).0
    }

    pub(super) fn estimated_input(&self, request: &ModelRequest) -> (usize, bool) {
        let canonical = self.tokens(&request.system_prompt)
            + self.tokens(&json!(request.tools).to_string())
            + 8
            + request
                .messages
                .iter()
                .map(|message| self.message_tokens(message))
                .sum::<usize>()
            + self.image_attachment_tokens(request);
        match self
            .provider
            .estimate_input_tokens(request, &|input| {
                self.tokens(&input.to_string()).saturating_add(8)
            })
            .ok()
            .flatten()
        {
            Some(estimate) => (canonical.max(estimate), true),
            None => (canonical, false),
        }
    }

    #[doc(hidden)]
    pub fn config_for(&self, session: &str, model: &str) -> SummaryConfig {
        let mut config = self.config.clone();
        if let Some(context) = self.context.as_ref().map(|rx| rx.borrow().clone()) {
            config.threshold_cap = context.compact_threshold_tokens;
            config.context_window = context
                .window_tokens
                .or_else(|| self.live_window.as_ref().and_then(|lookup| lookup(model)));
        }
        if self
            .store
            .session(session)
            .is_ok_and(|s| s.parent_session_id.is_some())
            && let Some(threshold) = config.lcm.child_compact_threshold_tokens
        {
            config.threshold_cap = config.threshold_cap.min(threshold);
        }
        config
    }

    #[doc(hidden)]
    pub fn config_for_request(&self, session: &str, request: &ModelRequest) -> SummaryConfig {
        let mut config = self.config_for(session, &request.model);
        config.lcm.output_reserve_tokens = config
            .lcm
            .output_reserve_tokens
            .max(request.max_output_tokens.unwrap_or(0) as usize);
        if let Some(window) = self.provider.capabilities(&request.model).context_window {
            config.context_window =
                Some(config.context_window.map_or(window, |old| old.min(window)));
        }
        config
    }

    pub(super) fn saved_view_cold_indexes(
        &self,
        session: &str,
        request: &ModelRequest,
    ) -> Result<Vec<usize>> {
        let Some(view) = self.store.context_view(session)? else {
            return Ok(Vec::new());
        };
        let mut prefix = view.prefix.iter().peekable();
        let mut indexes = Vec::new();
        for (index, message) in request.messages.iter().enumerate() {
            if prefix.peek().is_some_and(|expected| *expected == message) {
                indexes.push(index);
                prefix.next();
            }
        }
        Ok(indexes)
    }

    fn frontier_index(
        &self,
        session: &str,
        history: &[Message],
        frontier: Option<i64>,
    ) -> Result<Option<usize>> {
        frontier
            .map(|seq| {
                let message_id = self
                    .store
                    .context_view_frontier_message_id(session, Some(seq))?
                    .context("Saved view frontier is missing")?;
                if let Some(index) = history.iter().position(|message| message.id == message_id) {
                    return Ok(Some(index));
                }
                let first_stored = history
                    .iter()
                    .find_map(
                        |message| match self.store.message_seq(session, &message.id) {
                            Ok(found) => Some(Ok(found)),
                            Err(error)
                                if error.downcast_ref::<StoreError>()
                                    == Some(&StoreError::MessageNotInSession) =>
                            {
                                None
                            }
                            Err(error) => Some(Err(error)),
                        },
                    )
                    .transpose()?;
                ensure!(
                    first_stored.is_none_or(|first| first > seq),
                    "Saved view frontier is missing from the supplied history"
                );
                Ok(None)
            })
            .transpose()
            .map(Option::flatten)
    }

    pub(super) fn serving_view(
        &self,
        session: &str,
        mut request: ModelRequest,
    ) -> Result<ModelRequest> {
        let Some(view) = self.store.context_view(session)? else {
            return Ok(request);
        };
        if !view.system_prompt.is_empty() {
            request.system_prompt = view.system_prompt.clone();
        }
        let cutoff = self.frontier_index(session, &request.messages, view.frontier)?;
        let mut messages = view.prefix;
        messages.extend_from_slice(&request.messages[cutoff.map_or(0, |index| index + 1)..]);
        request.messages = messages;
        Ok(request)
    }

    fn write_context_notes(
        &self,
        session: &str,
        writer: &ContextWriter<'_>,
        manual: bool,
    ) -> Result<()> {
        let view = self.store.context_view(session)?;
        let applied = self
            .prefix_changes
            .lock()
            .unwrap()
            .get(session)
            .is_some_and(|reason| reason == "lcm_apply");
        if let Some(notes) = &self.notes {
            let mode = self
                .store
                .candidate_execution_mode(session, bubblepaw_core::ExecutionMode::default())?;
            if manual {
                writer.remind("runtime_inventory", &notes.note(session, mode));
            } else if applied {
                writer.remind_fresh("runtime_inventory", &notes.note(session, mode));
            } else if self.automatic() || view.is_some() {
                writer.remind("runtime_inventory", &notes.live_note(session, mode));
            }
        }
        if applied && let Some(list) = &self.task_list {
            // The whole list follows; a waiting reminder would print it twice.
            writer.discard_pending_reminders(&["todo_reminder:"]);
            match list(session, self.models.has_history_tools(session)) {
                Ok(Some(text)) => writer.remind_fresh("todo", &text),
                Ok(None) => {}
                // An unreadable list must not cost the turn.
                Err(error) => tracing::warn!(%error, "Could not read the task list"),
            }
        }
        // Its own kind: inside the inventory it would change that text,
        // and the plain inventory would be sent again a step later.
        if applied && let Some((kind, text)) = self.continuations.lock().unwrap().get(session) {
            writer.remind_fresh(kind, text);
        }
        Ok(())
    }
}

#[async_trait]
impl ContextPreparation for LcmContext {
    fn validate_prepared_request(
        &self,
        session: &str,
        request: &ModelRequest,
        provider: Arc<dyn Provider>,
    ) -> Result<()> {
        self.validate_final_request(session, request, provider)
    }

    fn history_frontier(&self, session: &str) -> Result<Option<i64>> {
        Ok(self
            .store
            .context_view(session)?
            .and_then(|view| view.frontier))
    }

    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        let PrepareCall {
            session_id: session,
            request,
            provider,
            writer,
            mode,
            cancellation,
        } = call;
        let bound = Self {
            provider,
            ..self.clone()
        };
        let (manual, focus) = match mode {
            PrepareMode::Request | PrepareMode::Pressure { .. } => (false, None),
            PrepareMode::Compact { focus } => (true, focus),
        };
        let pressure = match mode {
            PrepareMode::Pressure {
                additional_tokens,
                additional_bytes,
            } => Some((additional_tokens, additional_bytes)),
            _ => None,
        };
        let prepared = bound
            .prepare_context(session, request, cancellation, manual, focus, pressure)
            .await?;
        if bound.surface_rebinds.lock().unwrap().remove(session) {
            writer.discard_pending_reminders(&["memory_files:", "skills:"]);
        }
        bound.write_context_notes(session, writer, manual)?;
        Ok(prepared)
    }

    fn observe_request(&self, session: &str, request: &ModelRequest, provider: Arc<dyn Provider>) {
        let bound = Self {
            provider: provider.clone(),
            ..self.clone()
        };
        if let Err(error) = bound.register_request(session, request) {
            tracing::warn!(%error, "Could not register final context input for calibration");
        }
        self.capture_request(session, request, provider, true);
    }

    fn release_session(&self, session: &str) {
        self.captures.lock().unwrap().remove(session);
        self.meters.lock().unwrap().remove(session);
        self.continuations.lock().unwrap().remove(session);
    }

    fn take_prefix_change(&self, session_id: &str) -> Option<String> {
        self.continuations.lock().unwrap().remove(session_id);
        self.prefix_changes.lock().unwrap().remove(session_id)
    }

    fn cold_message_indexes(&self, session: &str, request: &ModelRequest) -> Result<Vec<usize>> {
        self.saved_view_cold_indexes(session, request)
    }

    fn observe_response(&self, session: &str, response: &ModelResponse) {
        self.observe_context_response(session, response);
    }
}
