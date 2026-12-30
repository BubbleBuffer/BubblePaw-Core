//! Span summarization (fork, shrink-once, and auto span-only fallback) for `LcmContext`.
use super::*;
use crate::{
    episode_models::{SummaryInput, SummaryResult, summary_output_reason},
    history_snapshot::HistorySnapshot,
    lcm::{self, EpisodeSummaryInput, SummaryConfig},
    lcm_archive::{self, MemorySizes, Record},
    lcm_memory::{has_open_work, running_span},
    lcm_render::render_span_range,
    lcm_tokens::text_tokens,
};
use bubblepaw_core::{CancellationToken, ContextEpisode, ProviderError, RequestKind, Usage};
use std::{ops::RangeInclusive, time::Duration};

pub(super) struct SpanRequest<'a> {
    pub(super) session: &'a str,
    pub(super) snapshot: &'a HistorySnapshot,
    pub(super) counts: &'a [usize],
    pub(super) prev_end: usize,
    pub(super) initial_cut: usize,
    pub(super) episodes: &'a [ContextEpisode],
    pub(super) leaving: RangeInclusive<usize>,
    pub(super) sizes: MemorySizes,
    pub(super) focus: Option<&'a str>,
    pub(super) manual: bool,
    pub(super) config: &'a SummaryConfig,
    pub(super) cancellation: &'a CancellationToken,
}

impl SpanRequest<'_> {
    /// `preview` is how much of each typed message goes in, `None` for all of it.
    fn build_input(
        &self,
        cut: usize,
        span_text: String,
        preview: Option<usize>,
    ) -> Result<SummaryInput> {
        let first = self.prev_end;
        let last = cut - 1;
        let users = span_users(&self.snapshot.metadata, first, cut, preview, &mut |index| {
            self.snapshot.message(index)
        })?;
        let archive = lcm_archive::current_archive(self.episodes)
            .map(|(_, text)| text)
            .unwrap_or_default();
        let list = lcm_archive::current_list(self.episodes);
        let episode = self
            .episodes
            .last()
            .map_or(1, |episode| episode.ordinal + 1);
        let leaving = if self.leaving.start() > self.leaving.end() {
            String::new()
        } else if self.leaving.start() == self.leaving.end() {
            self.leaving.start().to_string()
        } else {
            format!("{}-{}", self.leaving.start(), self.leaving.end())
        };
        let leaving_text = self.leaving_episodes()?;
        let running = running_span(&self.snapshot.metadata, cut);
        Ok(SummaryInput {
            session_id: self.session.into(),
            focus: self.focus.map(str::to_owned),
            span_text,
            first,
            last,
            users,
            episode,
            episode_tokens: self.sizes.episode,
            list_tokens: self.sizes.list,
            list,
            running,
            leaving,
            leaving_text,
            archive_tokens: self.sizes.archive,
            archive,
        })
    }

    /// The episodes that leave the context now, in full, each under the source
    /// its index lines name.
    fn leaving_episodes(&self) -> Result<String> {
        let mut blocks = Vec::new();
        for episode in self
            .episodes
            .iter()
            .filter(|episode| self.leaving.contains(&episode.ordinal))
        {
            let parsed = lcm_archive::parse(&episode.summary, &episode.title);
            blocks.push(format!(
                "[E{}, messages {}-{}]\n# {}\n{}",
                episode.ordinal,
                self.snapshot.position(&episode.first_message_id)?,
                self.snapshot.position(&episode.last_message_id)?,
                parsed.title,
                parsed.episode
            ));
        }
        Ok(blocks.join("\n\n"))
    }
}

impl LcmContext {
    async fn counted_summary<T>(
        &self,
        session: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
        call: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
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
        let input = req.build_input(cut, span_text, Some(PREVIEW_CHARS))?;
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

    /// The report of a fork cut at the span end, with what it was asked from.
    async fn summarize_forked(
        &self,
        req: &SpanRequest<'_>,
        cut: usize,
        (fork, cold): (EpisodeFork, Vec<usize>),
    ) -> Result<((SummaryInput, EpisodeFork), SummaryResult)> {
        // The request for the list takes the typed messages whole.
        let input = req.build_input(cut, String::new(), None)?;
        self.models
            .record_fork_context(req.session, &fork.request, &cold);
        let report = self
            .counted_summary(
                req.session,
                req.config.timeout,
                req.cancellation,
                self.models.summarize_fork(input.clone(), fork.clone()),
            )
            .await?;
        Ok(((input, fork), report))
    }

    /// The cut, its summary, and the note on the open work with the number of the
    /// message it was written at.
    pub(super) async fn summarize_span(
        &self,
        req: &SpanRequest<'_>,
    ) -> Result<(usize, SummaryResult, Option<(usize, String)>)> {
        let (cut, forked, mut summary) = self.report_span(req).await?;
        // The list and the index follow a forked report in requests of their own,
        // whose failure fails the summary like that of a fresh one.
        if let Some((input, fork)) = forked {
            // Each of them has the time of one request.
            let requests = [Record::Index, Record::List]
                .into_iter()
                .filter(|record| input.can_change(*record))
                .count();
            summary = self
                .counted_summary(
                    req.session,
                    req.config.timeout * requests.max(1) as u32,
                    req.cancellation,
                    self.models.complete_report(input, fork, summary),
                )
                .await?;
        }
        validate_summary(&summary)?;
        let note = self.note_open_work(req, cut, &mut summary).await;
        Ok((cut, summary, note))
    }

    /// The note on the open work, from a fork at the end of the chat: there the
    /// model still has its reasoning, which the applied summary makes unusable.
    /// Best effort, so whatever goes wrong the summary stands without it.
    async fn note_open_work(
        &self,
        req: &SpanRequest<'_>,
        cut: usize,
        summary: &mut SummaryResult,
    ) -> Option<(usize, String)> {
        let history = &req.snapshot.metadata;
        if req.manual
            || req.config.lcm.summary_input == EpisodeSummaryInput::Episode
            || !has_open_work(history)
        {
            return None;
        }
        let end = lcm::complete_prefix_end(history, history.len()).max(cut);
        match self.note_fork_at(req, cut, end).await {
            Ok(Some((note, usage))) => {
                summary.usage.add(&usage);
                Some((end - 1, note))
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "No note on the open work");
                None
            }
        }
    }

    async fn note_fork_at(
        &self,
        req: &SpanRequest<'_>,
        cut: usize,
        end: usize,
    ) -> Result<Option<(String, Usage)>> {
        let history = &req.snapshot.metadata;
        let Some((fork, cold)) = self.build_fork(
            req.session,
            req.snapshot,
            &history[req.prev_end].id,
            &history[cut - 1].id,
            &history[end - 1].id,
            req.config,
        )?
        else {
            return Ok(None);
        };
        if fork.provider.branch(&fork.request.model).is_none() {
            return Ok(None);
        }
        let input = req.build_input(cut, String::new(), None)?;
        self.models
            .record_fork_context(req.session, &fork.request, &cold);
        self.counted_summary(
            req.session,
            req.config.timeout,
            req.cancellation,
            self.models.note_fork(input, fork),
        )
        .await
    }

    /// The cut and its summary. A forked report comes with what it was asked from,
    /// because the list and the index are still to be added; a fresh summary holds
    /// them.
    async fn report_span(
        &self,
        req: &SpanRequest<'_>,
    ) -> Result<(usize, Option<(SummaryInput, EpisodeFork)>, SummaryResult)> {
        let span_tokens: usize = req.counts[req.prev_end..req.initial_cut].iter().sum();
        let policy = req.config.lcm.summary_input;
        if policy == EpisodeSummaryInput::Episode {
            let summary = self.summarize_span_only(req, req.initial_cut).await?;
            return Ok((req.initial_cut, None, summary));
        }
        let first_id = &req.snapshot.metadata[req.prev_end].id;
        let last_id = &req.snapshot.metadata[req.initial_cut - 1].id;
        let fork = self.build_fork(
            req.session,
            req.snapshot,
            first_id,
            last_id,
            last_id,
            req.config,
        )?;
        let (fork, cold) = match fork {
            Some((fork, _))
                if policy == EpisodeSummaryInput::Auto
                    && fork.provider.branch(&fork.request.model).is_none() =>
            {
                self.models
                    .record_fork_fallback(req.session, "unsupported_protocol");
                let summary = self.summarize_span_only(req, req.initial_cut).await?;
                return Ok((req.initial_cut, None, summary));
            }
            Some(found) => found,
            None if policy == EpisodeSummaryInput::Auto => {
                self.models
                    .record_fork_fallback(req.session, "capture_missing_or_source_incompatible");
                let summary = self.summarize_span_only(req, req.initial_cut).await?;
                return Ok((req.initial_cut, None, summary));
            }
            None => {
                self.models
                    .record_fork_fallback(req.session, "capture_missing_or_source_incompatible");
                anyhow::bail!(
                    "Episode fork capture is not ready; canonical source remains uncovered"
                );
            }
        };
        let impossible =
            |error: &anyhow::Error| ProviderError::of(error).is_some_and(|err| err.fork_impossible);
        let mut error = match self
            .summarize_forked(req, req.initial_cut, (fork.clone(), cold))
            .await
        {
            Ok((input, report)) => return Ok((req.initial_cut, Some(input), report)),
            Err(error) => error,
        };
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
            && let Some(shrunk) = self.build_fork(
                req.session,
                req.snapshot,
                first_id,
                &req.snapshot.metadata[shrunk_cut - 1].id,
                &req.snapshot.metadata[shrunk_cut - 1].id,
                req.config,
            )?
        {
            match self.summarize_forked(req, shrunk_cut, shrunk).await {
                Ok((input, report)) => return Ok((shrunk_cut, Some(input), report)),
                Err(next_error) => error = next_error,
            }
        }
        // Step 2: under `auto`, any failed fork falls back to a fresh span-only summary. It
        // costs one uncached request; without a summary a full chat cannot go on.
        if policy == EpisodeSummaryInput::Auto && !req.cancellation.is_cancelled() {
            let reason = if impossible(&error) {
                "fork_impossible_at_cut"
            } else {
                "fork_failed"
            };
            self.models.record_fork_fallback(req.session, reason);
            let summary = self.summarize_span_only(req, req.initial_cut).await?;
            return Ok((req.initial_cut, None, summary));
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

/// What the one-piece request shows of a typed message.
const PREVIEW_CHARS: usize = 2_000;

fn span_users(
    metadata: &[bubblepaw_ai::Message],
    start: usize,
    end: usize,
    preview: Option<usize>,
    load: &mut dyn FnMut(usize) -> Result<bubblepaw_ai::Message>,
) -> Result<String> {
    let mut lines = Vec::new();
    for (index, message) in metadata.iter().enumerate().take(end).skip(start) {
        if !bubblepaw_core::is_typed_user(message) {
            continue;
        }
        let raw = load(index)?.text().into_owned();
        let text = match preview {
            Some(chars) => clip(&raw.split_whitespace().collect::<Vec<_>>().join(" "), chars),
            None => raw,
        };
        lines.push(format!("(message {index}) {text}"));
    }
    Ok(if lines.is_empty() {
        "(none)".into()
    } else {
        lines.join("\n")
    })
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    const MARKER: &str = " [...]";
    let keep = max.saturating_sub(MARKER.chars().count());
    let mut out = text.chars().take(keep).collect::<String>();
    out.push_str(MARKER);
    out
}
