//! Automatic apply gathers complete episodes until the request is admitted,
//! then keeps going, oldest first, until it is at or below the apply target.
use super::*;

/// What the gather loop needs from one automatic preparation.
pub(super) struct GatherInput<'a> {
    pub session: &'a str,
    pub snapshot: &'a HistorySnapshot,
    pub legacy: &'a [Message],
    pub legacy_cutoff: Option<usize>,
    /// First raw message of the retained recent tail (`raw_tail_tokens`).
    pub tail_start: usize,
    pub config: &'a SummaryConfig,
    pub worker: &'a Arc<EpisodeWorker>,
    pub cancellation: &'a CancellationToken,
    pub saved_frontier: Option<i64>,
}

impl SummarizingContext {
    /// Admission phase: gather until the request fits the threshold, forcing a
    /// short complete range when ordinary cadence yields nothing. Target phase:
    /// while above the apply target, gather only complete episodes that end at
    /// or before the raw-tail floor; no new coverage ends the phase, which is
    /// not an error. Every episode is committed as it is written; the view is
    /// applied once by the caller.
    pub(super) async fn gather_to_target(
        &self,
        input: GatherInput<'_>,
        mut selected: ContextView,
        mut request: ModelRequest,
    ) -> Result<(ContextView, ModelRequest)> {
        let GatherInput {
            session,
            snapshot,
            legacy,
            legacy_cutoff,
            tail_start,
            config,
            worker,
            cancellation,
            saved_frontier,
        } = input;
        let threshold = config.threshold();
        let target = config.lcm.apply_target(threshold);
        let admitted = |view: &ContextView, request: &ModelRequest| -> Result<bool> {
            Ok(view
                .frontier
                .is_some_and(|frontier| saved_frontier.is_none_or(|old| frontier > old))
                && self.estimated_tokens(request) <= config.threshold()
                && bubblepaw_core::prepared_request_bytes(request)? <= config.max_request_bytes)
        };
        let complete_end = complete_prefix_end(&snapshot.metadata, snapshot.metadata.len());
        let floor_end = complete_prefix_end(&snapshot.metadata, tail_start);
        let admission_deadline = tokio::time::Instant::now() + config.timeout;
        let mut force_next = false;
        loop {
            let force = force_next;
            let (end, deadline, to_target) = if !admitted(&selected, &request)? {
                (complete_end, admission_deadline, false)
            } else if self.estimated_tokens(&request) > target {
                (
                    floor_end,
                    tokio::time::Instant::now() + config.timeout,
                    true,
                )
            } else {
                break;
            };
            let force = force && !to_target;
            let previous_coverage = self.store.episode_coverage_token(session)?;
            // Await only the next range needed. Ordinary cadence goes first; a
            // short complete final range is an explicit pressure gather, never
            // a hidden source truncation.
            let episode_config = config.lcm.episodes.for_compaction(
                self.estimated_tokens(&request),
                target,
                config.lcm.raw_tail_tokens,
            );
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => anyhow::bail!("Context summarization cancelled"),
                result = tokio::time::timeout_at(deadline, worker.gather_pressure_step_with_config(session, end, force, previous_coverage.clone(), Some(episode_config))) => {
                    result
                        .context("Context summarization failed: gathering timed out; view was not changed")?
                        .context("Context summarization failed: gathering failed; view was not changed")?;
                }
            }
            let episodes = self.store.context_episodes(session)?;
            let subject_chapters = self.store.context_subject_chapters(session)?;
            (selected, request) = self.prepared_episode_view(
                session,
                snapshot,
                legacy,
                &episodes,
                &subject_chapters,
                legacy_cutoff,
                tail_start,
                config,
                request,
                false,
            )?;
            if self.store.episode_coverage_token(session)? == previous_coverage {
                if to_target || force {
                    break;
                }
                force_next = true;
            }
        }
        Ok((selected, request))
    }
}
