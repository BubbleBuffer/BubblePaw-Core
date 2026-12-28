//! Rendered `<harness kind="lcm_memory">` view assembly, legacy/serving rebuild, and test helpers.
use super::*;
use crate::{
    history_snapshot::HistorySnapshot,
    lcm::{self, LcmSpan, SummaryConfig},
    lcm_tokens::partition_span_blocks,
};
use bubblepaw_core::{
    CancellationToken, ContextBlock, ContextBlockKind, ContextEpisode, ContextView, MessageOrigin,
};

pub(super) struct RenderedLcm {
    pub(super) message: Message,
    pub(super) blocks: Vec<ContextBlock>,
    pub(super) total_source_tokens: u64,
    pub(super) total_summary_tokens: u64,
    pub(super) episode_ids: Vec<String>,
}

impl LcmContext {
    pub(super) fn refresh_surface(
        &self,
        session: &str,
        request: &mut ModelRequest,
    ) -> Result<Option<bubblepaw_core::ContextSurfaceRebind>> {
        let update = self
            .surface_refresh
            .as_ref()
            .map(|refresh| refresh(session, &request.system_prompt))
            .transpose()?
            .flatten();
        if let Some(update) = &update {
            request.system_prompt = update.system_prompt.clone();
        }
        Ok(update)
    }

    fn verbatim_for_range(
        &self,
        snapshot: &HistorySnapshot,
        start: usize,
        end: usize,
        context_window: Option<usize>,
    ) -> Result<lcm::VerbatimUsers> {
        let mut selected = Vec::new();
        for (index, meta) in snapshot.metadata[start..end].iter().enumerate() {
            if lcm::is_verbatim_user(meta) {
                selected.push(snapshot.message(start + index)?);
            }
        }
        let (per_message, per_span) = lcm::user_message_limits(context_window);
        Ok(lcm::extract_verbatim_users(
            &selected,
            per_message,
            per_span,
        ))
    }

    fn render_episodes(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        episodes: &[ContextEpisode],
        context_window: Option<usize>,
    ) -> Result<RenderedLcm> {
        let mut spans = Vec::with_capacity(episodes.len());
        let mut span_blocks = Vec::with_capacity(episodes.len());
        let mut total_source_tokens = 0_u64;
        let mut total_summary_tokens = 0_u64;
        let mut episode_ids = Vec::with_capacity(episodes.len());
        for ep in episodes {
            let start = snapshot.position(&ep.first_message_id)?;
            let end = snapshot.position(&ep.last_message_id)? + 1;
            let verbatim = self.verbatim_for_range(snapshot, start, end, context_window)?;
            let body = lcm::render_span_body(&verbatim, &ep.summary);
            total_source_tokens = total_source_tokens.saturating_add(ep.source_tokens as u64);
            total_summary_tokens =
                total_summary_tokens.saturating_add(self.tokens(&ep.summary) as u64);
            spans.push(LcmSpan {
                ordinal: ep.ordinal,
                first_message_id: ep.first_message_id.clone(),
                last_message_id: ep.last_message_id.clone(),
                body,
            });
            episode_ids.push(ep.id.clone());
            span_blocks.push(ContextBlock {
                kind: ContextBlockKind::EpisodeSummary,
                tokens: 0,
                id: Some(ep.id.clone()),
                first_message_id: Some(ep.first_message_id.clone()),
                last_message_id: Some(ep.last_message_id.clone()),
            });
        }
        let (lcm_text, span_ends) =
            lcm::render_lcm_message(&spans, self.models.has_history_tools(session));
        let created_at = episodes
            .last()
            .map(|ep| ep.created_at.clone())
            .unwrap_or_else(lcm::now);
        let message = Message {
            id: format!(
                "context:lcm:{}",
                bubblepaw_core::fingerprint(lcm_text.as_bytes())
            ),
            session_id: session.into(),
            role: Role::User,
            origin: Some(MessageOrigin::Generated),
            content: bubblepaw_core::text_blocks(lcm_text),
            created_at,
            ..Default::default()
        };
        let blocks = partition_span_blocks(
            self.tokenizer,
            &message,
            0,
            span_ends.into_iter().zip(span_blocks).collect(),
        );
        Ok(RenderedLcm {
            message,
            blocks,
            total_source_tokens,
            total_summary_tokens,
            episode_ids,
        })
    }

    fn assemble_request(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        episodes: &[ContextEpisode],
        tail_start: usize,
        context_window: Option<usize>,
        request: &mut ModelRequest,
    ) -> Result<RenderedLcm> {
        let rendered = self.render_episodes(session, snapshot, episodes, context_window)?;
        let mut messages = vec![rendered.message.clone()];
        snapshot.walk(tail_start, snapshot.metadata.len(), |_, message| {
            messages.push(message);
            Ok(())
        })?;
        request.messages = messages;
        Ok(rendered)
    }

    /// Build request from `episodes` + raw tail after `tail_start`. If legacy stored
    /// episodes alone exceed budget, drop the oldest episodes from the rendered prefix
    /// (without altering stored rows) until the view fits or only one episode remains.
    pub(super) fn assemble_bounded(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        episodes: &[ContextEpisode],
        tail_start: usize,
        config: &SummaryConfig,
        request: &mut ModelRequest,
    ) -> Result<(RenderedLcm, usize)> {
        let mut rendered = self.assemble_request(
            session,
            snapshot,
            episodes,
            tail_start,
            config.context_window,
            request,
        )?;
        let mut tokens = self.estimated_tokens(request);
        let mut trim = 0;
        while (tokens > config.threshold()
            || bubblepaw_core::prepared_request_bytes(request)? > config.max_request_bytes)
            && trim + 1 < episodes.len()
        {
            trim += 1;
            rendered = self.assemble_request(
                session,
                snapshot,
                &episodes[trim..],
                tail_start,
                config.context_window,
                request,
            )?;
            tokens = self.estimated_tokens(request);
        }
        Ok((rendered, tokens))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_view(
        &self,
        session: &str,
        frontier_seq: i64,
        target_tokens: usize,
        tokens: usize,
        rendered: &RenderedLcm,
        request: &ModelRequest,
        config: &SummaryConfig,
    ) -> ContextView {
        let header =
            self.tokens(&request.system_prompt) + self.tokens(&json!(request.tools).to_string());
        let canonical = header
            + 8
            + request
                .messages
                .iter()
                .map(|message| self.message_tokens(message))
                .sum::<usize>();
        let mut blocks = Vec::with_capacity(rendered.blocks.len() + 2);
        blocks.push(ContextBlock {
            kind: ContextBlockKind::Opening,
            tokens: (header + tokens.saturating_sub(canonical)) as u64,
            id: None,
            first_message_id: None,
            last_message_id: None,
        });
        blocks.extend(rendered.blocks.iter().cloned());
        let raw = &request.messages[1..];
        if let Some(first) = raw.first() {
            blocks.push(ContextBlock {
                kind: ContextBlockKind::RawSuffix,
                tokens: raw
                    .iter()
                    .map(|message| self.message_tokens(message) as u64)
                    .sum(),
                id: None,
                first_message_id: Some(first.id.clone()),
                last_message_id: raw.last().map(|message| message.id.clone()),
            });
        }
        ContextView {
            session_id: session.into(),
            frontier: Some(frontier_seq),
            system_prompt: String::new(),
            prefix: vec![rendered.message.clone()],
            masked_tool_output_ids: Vec::new(),
            clipped_tool_call_ids: Vec::new(),
            created_at: lcm::now(),
            threshold: config.threshold(),
            budget: target_tokens,
            tokens,
            blocks,
            blocks_estimated: true,
        }
    }

    /// Rebuild `serving.db` from already stored `context_episodes` when the view is missing
    /// (serving wipe), lags behind episode coverage, or holds a legacy two-level view.
    pub(super) fn rebuild_stored_view(
        &self,
        session: &str,
        existing_episodes: &[ContextEpisode],
        config: &SummaryConfig,
        request: &mut ModelRequest,
    ) -> Result<()> {
        let Some(last) = existing_episodes.last() else {
            return Ok(());
        };
        let last_seq = self.store.message_seq(session, &last.last_message_id)?;
        let current_view = self.store.context_view(session)?;
        if let Some(view) = &current_view
            && let Some(frontier) = view.frontier
        {
            let is_lcm_view =
                view.prefix.len() == 1 && view.prefix[0].id.starts_with("context:lcm:");
            if frontier > last_seq || (frontier == last_seq && is_lcm_view) {
                return Ok(());
            }
        }
        let snapshot = HistorySnapshot::index(&self.store, session)?;
        let tail_start = snapshot.position(&last.last_message_id)? + 1;
        let (rendered, tokens) = self.assemble_bounded(
            session,
            &snapshot,
            existing_episodes,
            tail_start,
            config,
            request,
        )?;
        if tokens <= config.threshold()
            && bubblepaw_core::prepared_request_bytes(request)? <= config.max_request_bytes
        {
            let view = self.finish_view(
                session, last_seq, last.cap, tokens, &rendered, request, config,
            );
            self.store
                .save_context_view_with_surface(&view, None, None)?;
        }
        Ok(())
    }
}

/// One ordinary preparation on a fresh root-lineage writer.
#[doc(hidden)]
pub async fn prepare_main(
    context: &dyn ContextPreparation,
    provider: Arc<dyn Provider>,
    session: &str,
    request: ModelRequest,
) -> Result<(bubblepaw_core::ContextState, PreparedContext)> {
    let state = bubblepaw_core::ContextState::default();
    let prepared = {
        let writer = ContextWriter::new(&state, session);
        context
            .prepare(PrepareCall {
                session_id: session,
                request,
                provider,
                writer: &writer,
                mode: PrepareMode::Request,
                cancellation: CancellationToken::new(),
            })
            .await?
    };
    Ok((state, prepared))
}

/// The request the harness builds after one ordinary preparation.
#[doc(hidden)]
pub async fn built_after_prepare(
    context: &dyn ContextPreparation,
    provider: Arc<dyn Provider>,
    store: &Store,
    session: &str,
) -> Result<ModelRequest> {
    let request = ModelRequest {
        messages: store.messages(session)?,
        ..Default::default()
    };
    let (state, prepared) = prepare_main(context, provider, session, request).await?;
    let cold = context.cold_message_indexes(session, &prepared.request)?;
    Ok(state
        .build_persisted(prepared.request, session, "root", &cold, store, |_| Ok(()))?
        .request)
}

#[doc(hidden)]
pub fn has_inventory(request: &ModelRequest) -> bool {
    request
        .messages
        .iter()
        .any(|message| message.text().contains("kind=\"runtime_inventory\""))
}
