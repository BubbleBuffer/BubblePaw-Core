//! Branch-first fork selection with safe episode fallback under `auto`.
use super::*;
use crate::episode_models::{EpisodeFork, SummaryInput, SummaryResult};

impl EpisodeWorker {
    pub(super) fn context_fork(
        &self,
        session: &str,
        first: &str,
        last: &str,
    ) -> Result<Option<(EpisodeFork, Vec<usize>)>> {
        let input = self.config.summary_input;
        if input == EpisodeSummaryInput::Episode {
            return Ok(None);
        }
        match self
            .estimator
            .episode_fork_with_context(session, first, last)
        {
            Ok(Some((fork, _)))
                if input == EpisodeSummaryInput::Auto
                    && fork.provider.branch(&fork.request.model).is_none() =>
            {
                self.models
                    .record_fork_fallback(session, "unsupported_protocol");
                Ok(None)
            }
            Ok(Some(fork)) => Ok(Some(fork)),
            Ok(None) if input == EpisodeSummaryInput::Auto => {
                // Under `auto`, fall back to episode-only summarization when no
                // compatible warm prefix capture is ready yet.
                self.models
                    .record_fork_fallback(session, "capture_missing_or_source_incompatible");
                Ok(None)
            }
            Ok(None) => {
                self.models
                    .record_fork_fallback(session, "capture_missing_or_source_incompatible");
                anyhow::bail!(
                    "Episode fork capture is not ready; canonical source remains uncovered"
                )
            }
            Err(error) => {
                self.models
                    .record_fork_fallback(session, "canonical_source_unavailable");
                Err(error.context(
                    "Episode fork source is unavailable; canonical source remains uncovered",
                ))
            }
        }
    }

    /// Summarize as a branch fork of the main prefix. Under `auto`, a provider
    /// reporting the fork impossible at this cut falls back to episode-only input;
    /// an explicit `fork` preserves the error.
    pub(super) async fn summarize_forked(
        &self,
        session: &str,
        input: SummaryInput,
        fork: EpisodeFork,
    ) -> Result<SummaryResult> {
        let forked = self
            .counted(
                session,
                RequestKind::SummaryFork,
                self.models.summarize_fork(input.clone(), fork),
            )
            .await;
        match forked {
            Err(error)
                if self.config.summary_input == EpisodeSummaryInput::Auto
                    && bubblepaw_core::ProviderError::of(&error)
                        .is_some_and(|error| error.fork_impossible) =>
            {
                self.models
                    .record_fork_fallback(session, "fork_impossible_at_cut");
                self.counted(
                    session,
                    RequestKind::SummaryFork,
                    self.models.summarize(input),
                )
                .await
            }
            other => other,
        }
    }
}
