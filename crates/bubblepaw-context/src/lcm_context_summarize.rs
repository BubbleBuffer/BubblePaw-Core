//! Span summarization (fork, shrink-once, and auto span-only fallback) for `LcmContext`.
use super::*;
use crate::{
    episode_models::{SummaryInput, SummaryResult, summary_output_reason},
    history_snapshot::HistorySnapshot,
    lcm::{self, EpisodeSummaryInput, SummaryConfig},
    lcm_render::render_span_range,
    lcm_tokens::text_tokens,
    lcm_turns,
};
use bubblepaw_core::{CancellationToken, ProviderError, RequestKind};
use std::time::Duration;

pub(super) struct SpanRequest<'a> {
    pub(super) session: &'a str,
    pub(super) snapshot: &'a HistorySnapshot,
    pub(super) counts: &'a [usize],
    pub(super) prev_end: usize,
    pub(super) initial_cut: usize,
    pub(super) turns: String,
    pub(super) rules: String,
    pub(super) has_prior_summaries: bool,
    pub(super) focus: Option<&'a str>,
    pub(super) config: &'a SummaryConfig,
    pub(super) cancellation: &'a CancellationToken,
}

impl LcmContext {
    async fn counted_summary(
        &self,
        session: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
        call: impl std::future::Future<Output = Result<SummaryResult>>,
    ) -> Result<SummaryResult> {
        self.store.flush_request_usage(session)?;
        let (result, records) = bubblepaw_core::capture_request_usage_with_store(
            &self.store,
            session,
            None,
            RequestKind::SummaryFork,
            async {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => anyhow::bail!("Context summarization cancelled"),
                    res = tokio::time::timeout(timeout, call) => {
                        res.context("Context summarization timed out")?
                    }
                }
            },
        )
        .await;
        for record in records {
            self.store.queue_request_usage(record)?;
        }
        if result.is_err() {
            self.store.flush_request_usage(session)?;
        }
        result
    }

    async fn summarize_span_only(
        &self,
        req: &SpanRequest<'_>,
        cut: usize,
        target_tokens: usize,
    ) -> Result<SummaryResult> {
        let configured_evidence = req.config.lcm.tool_evidence_tokens;
        let mut span_text =
            render_span_range(req.snapshot, req.prev_end, cut, configured_evidence)?;
        if configured_evidence == 0 {
            let max_input_tokens = req.config.context_window.map(|window| {
                window
                    .saturating_sub(req.config.lcm.output_reserve_tokens)
                    .saturating_sub(4_000)
            });
            let max_input_bytes = req.config.max_request_bytes.saturating_sub(16_384);
            if max_input_tokens.is_some_and(|cap| text_tokens(&span_text) > cap)
                || span_text.len() > max_input_bytes
            {
                let budget = max_input_tokens
                    .unwrap_or(64_000)
                    .min(max_input_bytes / 4)
                    .max(512);
                span_text = render_span_range(req.snapshot, req.prev_end, cut, budget)?;
            }
        }
        let input = SummaryInput {
            session_id: req.session.into(),
            focus: req.focus.map(str::to_owned),
            span_text,
            target_tokens,
            has_prior_summaries: req.has_prior_summaries,
            turns: req.turns.clone(),
            rules: req.rules.clone(),
        };
        let summary = self
            .counted_summary(
                req.session,
                req.config.timeout,
                req.cancellation,
                self.models.summarize(input),
            )
            .await?;
        validate_summary(&summary)?;
        Ok(summary)
    }

    pub(super) async fn summarize_span(
        &self,
        req: &SpanRequest<'_>,
    ) -> Result<(usize, SummaryResult)> {
        let span_tokens: usize = req.counts[req.prev_end..req.initial_cut].iter().sum();
        let target_tokens =
            lcm::summary_target_tokens(span_tokens, req.config.lcm.summary_target_tokens);
        let summary_input = req.config.lcm.summary_input;
        if summary_input == EpisodeSummaryInput::Episode {
            let summary = self
                .summarize_span_only(req, req.initial_cut, target_tokens)
                .await?;
            return Ok((req.initial_cut, summary));
        }
        let first_id = &req.snapshot.metadata[req.prev_end].id;
        let last_id = &req.snapshot.metadata[req.initial_cut - 1].id;
        let fork = self.build_fork(req.session, req.snapshot, first_id, last_id, req.config)?;
        let (fork, cold) = match fork {
            Some((fork, _))
                if summary_input == EpisodeSummaryInput::Auto
                    && fork.provider.branch(&fork.request.model).is_none() =>
            {
                self.models
                    .record_fork_fallback(req.session, "unsupported_protocol");
                let summary = self
                    .summarize_span_only(req, req.initial_cut, target_tokens)
                    .await?;
                return Ok((req.initial_cut, summary));
            }
            Some(found) => found,
            None if summary_input == EpisodeSummaryInput::Auto => {
                self.models
                    .record_fork_fallback(req.session, "capture_missing_or_source_incompatible");
                let summary = self
                    .summarize_span_only(req, req.initial_cut, target_tokens)
                    .await?;
                return Ok((req.initial_cut, summary));
            }
            None => {
                self.models
                    .record_fork_fallback(req.session, "capture_missing_or_source_incompatible");
                anyhow::bail!(
                    "Episode fork capture is not ready; canonical source remains uncovered"
                );
            }
        };
        let fork_input = SummaryInput {
            session_id: req.session.into(),
            focus: req.focus.map(str::to_owned),
            span_text: String::new(),
            target_tokens,
            has_prior_summaries: req.has_prior_summaries,
            turns: req.turns.clone(),
            rules: req.rules.clone(),
        };
        self.models
            .record_fork_context(req.session, &fork.request, &cold);
        let attempt = self
            .counted_summary(
                req.session,
                req.config.timeout,
                req.cancellation,
                self.models.summarize_fork(fork_input, fork.clone()),
            )
            .await;
        let mut error = match attempt {
            Ok(summary) => {
                validate_summary(&summary)?;
                return Ok((req.initial_cut, summary));
            }
            Err(error) => error,
        };
        let impossible =
            |error: &anyhow::Error| ProviderError::of(error).is_some_and(|err| err.fork_impossible);
        // Step 1: when the fork is too large, step `cut` backward once to fit the forked
        // prefix if >= 25% of span remains.
        let fork_window = match (
            req.config.context_window,
            fork.provider
                .capabilities(&fork.request.model)
                .context_window,
        ) {
            (Some(configured), Some(physical)) => Some(configured.min(physical)),
            (configured, physical) => configured.or(physical),
        };
        let fork_overhead = self
            .estimated_tokens(&fork.request)
            .saturating_sub(span_tokens);
        let max_span_tokens = fork_window
            .map(|window| {
                window
                    .saturating_sub(req.config.lcm.output_reserve_tokens)
                    .saturating_sub(4_000)
                    .saturating_sub(fork_overhead)
            })
            .filter(|cap| *cap < span_tokens)
            .unwrap_or(span_tokens / 2);
        if impossible(&error)
            && !req.cancellation.is_cancelled()
            && let Some(shrunk_cut) = lcm::shrink_cut_for_fork(
                &req.snapshot.metadata,
                req.counts,
                req.prev_end,
                req.initial_cut,
                max_span_tokens,
            )
            && let Some((shrunk_fork, shrunk_cold)) = self.build_fork(
                req.session,
                req.snapshot,
                first_id,
                &req.snapshot.metadata[shrunk_cut - 1].id,
                req.config,
            )?
        {
            let shrunk_tokens: usize = req.counts[req.prev_end..shrunk_cut].iter().sum();
            let shrunk_target =
                lcm::summary_target_tokens(shrunk_tokens, req.config.lcm.summary_target_tokens);
            let shrunk_turns = lcm_turns::span_turns(
                &req.snapshot.metadata,
                req.prev_end,
                shrunk_cut,
                &mut |index| req.snapshot.message(index),
            )?;
            let shrunk_input = SummaryInput {
                session_id: req.session.into(),
                focus: req.focus.map(str::to_owned),
                span_text: String::new(),
                target_tokens: shrunk_target,
                has_prior_summaries: req.has_prior_summaries,
                turns: shrunk_turns,
                rules: req.rules.clone(),
            };
            self.models
                .record_fork_context(req.session, &shrunk_fork.request, &shrunk_cold);
            match self
                .counted_summary(
                    req.session,
                    req.config.timeout,
                    req.cancellation,
                    self.models.summarize_fork(shrunk_input, shrunk_fork),
                )
                .await
            {
                Ok(summary) => {
                    validate_summary(&summary)?;
                    return Ok((shrunk_cut, summary));
                }
                Err(next_error) => error = next_error,
            }
        }
        // Step 2: under `auto`, any failed fork falls back to a fresh span-only summary. It
        // costs one uncached request; without a summary a full chat cannot go on.
        if summary_input == EpisodeSummaryInput::Auto && !req.cancellation.is_cancelled() {
            let reason = if impossible(&error) {
                "fork_impossible_at_cut"
            } else {
                "fork_failed"
            };
            self.models.record_fork_fallback(req.session, reason);
            let summary = self
                .summarize_span_only(req, req.initial_cut, target_tokens)
                .await?;
            return Ok((req.initial_cut, summary));
        }
        Err(error)
    }
}

fn validate_summary(summary: &SummaryResult) -> Result<()> {
    ensure!(
        !summary.title.trim().is_empty() && !summary.summary.trim().is_empty(),
        "Episode summarization returned an empty title or summary"
    );
    if let Some(reason) = summary_output_reason("summary", &summary.summary) {
        anyhow::bail!("Episode summarization returned invalid memory: {reason}");
    }
    Ok(())
}
