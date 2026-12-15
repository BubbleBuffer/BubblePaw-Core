//! A failed summary must not cost the turn while the request can still be sent.
//! The failure is remembered in memory for the current user turn only.
use super::*;

impl SummarizingContext {
    /// The newest typed user message identifies the turn a failure belongs to.
    fn user_turn(messages: &[Message]) -> Option<String> {
        messages
            .iter()
            .rev()
            .find(|message| is_typed_user(message))
            .map(|message| message.id.clone())
    }

    /// Whether `request` fits the model's real window (with the output reserve and
    /// `extra` tokens of later reminders) and the byte limit. An unknown window
    /// never counts as fitting: the fallback cap is a compaction threshold only.
    pub(super) fn fits_actual_window(
        &self,
        request: &ModelRequest,
        config: &SummaryConfig,
        extra: usize,
    ) -> Result<bool> {
        let Some(window) = config.context_window else {
            return Ok(false);
        };
        let tokens = self
            .estimated_tokens(request)
            .saturating_add(extra)
            .saturating_add(config.lcm.output_reserve_tokens);
        Ok(tokens <= window
            && bubblepaw_core::prepared_request_bytes(request)? <= config.max_request_bytes)
    }

    pub(super) fn remember_summary_failure(&self, session: &str, request: &ModelRequest) {
        if let Some(turn) = Self::user_turn(&request.messages) {
            self.summary_failures
                .lock()
                .unwrap()
                .insert(session.into(), turn);
        }
    }

    pub(super) fn forget_summary_failure(&self, session: &str) {
        self.summary_failures.lock().unwrap().remove(session);
    }

    /// A summary already failed in this user turn, so it is not retried before
    /// every model request.
    pub(super) fn summary_failed_this_turn(&self, session: &str, request: &ModelRequest) -> bool {
        let turn = Self::user_turn(&request.messages);
        turn.is_some() && self.summary_failures.lock().unwrap().get(session) == turn.as_ref()
    }

    /// Final admission accepts a request above the compaction threshold when this
    /// turn's summary failed and the request still fits the real window.
    pub(super) fn admit_after_summary_failure(
        &self,
        session: &str,
        request: &ModelRequest,
        config: &SummaryConfig,
    ) -> bool {
        self.summary_failed_this_turn(session, request)
            && self.fits_actual_window(request, config, 0).unwrap_or(false)
    }

    pub(super) fn summary_failure_notice(error: &anyhow::Error) -> String {
        format!(
            "Context summarization failed ({error:#}); continuing without it because the request still fits the model's context window."
        )
    }

    /// The summary failed: apply the complete episodes that were committed when
    /// that is a valid view that fits, else serve the view unchanged, else fail
    /// with the summary error.
    pub(super) fn fall_back(
        &self,
        input: FallbackInput<'_>,
        request: ModelRequest,
        served: ModelRequest,
        error: anyhow::Error,
    ) -> Result<Fallback> {
        let FallbackInput {
            session,
            snapshot,
            legacy,
            legacy_cutoff,
            tail_start,
            config,
            saved_frontier,
            extra,
        } = input;
        let episodes = self.store.context_episodes(session)?;
        let subject_chapters = self.store.context_subject_chapters(session)?;
        let (view, rebuilt) = self.prepared_episode_view(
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
        let advances = view
            .frontier
            .is_some_and(|frontier| saved_frontier.is_none_or(|old| frontier > old));
        if advances && self.fits_actual_window(&rebuilt, config, extra)? {
            return Ok(Fallback::Apply(
                view,
                rebuilt,
                Self::summary_failure_notice(&error),
            ));
        }
        if self.fits_actual_window(&served, config, extra)? {
            self.remember_summary_failure(session, &served);
            return Ok(Fallback::Serve(PreparedContext {
                request: served,
                notice: Some(Self::summary_failure_notice(&error)),
                usage: None,
            }));
        }
        Err(error)
    }
}

pub(super) struct FallbackInput<'a> {
    pub session: &'a str,
    pub snapshot: &'a HistorySnapshot,
    pub legacy: &'a [Message],
    pub legacy_cutoff: Option<usize>,
    pub tail_start: usize,
    pub config: &'a SummaryConfig,
    pub saved_frontier: Option<i64>,
    pub extra: usize,
}

pub(super) enum Fallback {
    Apply(ContextView, ModelRequest, String),
    Serve(PreparedContext),
}
