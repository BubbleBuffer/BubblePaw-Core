//! Single-flight episode gather loop and atomic commit.
use super::*;

impl EpisodeWorker {
    pub(super) async fn drain_inner(&self, session: &str, options: DrainOptions<'_>) -> Result<()> {
        let DrainOptions {
            end_limit,
            manual,
            one_episode,
            expected_coverage,
            automatic_wake,
            config: override_config,
        } = options;
        let config = override_config.as_ref().unwrap_or(&self.config);
        let gate = self
            .gates
            .lock()
            .unwrap()
            .entry(session.into())
            .or_default()
            .clone();
        if !self.session_exists(session)? {
            return Ok(());
        }
        loop {
            let _guard = gate.lock().await;
            if !self.session_exists(session)? {
                return Ok(());
            }
            let token = self.store.episode_coverage_token(session)?;
            if expected_coverage
                .as_ref()
                .is_some_and(|expected| *expected != token)
            {
                return Ok(());
            }
            let mut snapshot = HistorySnapshot::index(&self.store, session)?;
            let coverage_end = token
                .as_ref()
                .map(|id| snapshot.position(id).map(|index| index + 1))
                .transpose()?
                .unwrap_or(0);
            let episodes = self.store.context_episodes(session)?;
            if episodes
                .last()
                .is_some_and(|episode| Some(&episode.last_message_id) == token.as_ref())
            {
                snapshot.seed_complete_prefix(coverage_end);
            }
            snapshot.scan(coverage_end, &self.estimator)?;
            let Some(planned) = chapters::next_episode(
                &snapshot,
                coverage_end,
                end_limit,
                manual.is_some(),
                config,
            )?
            else {
                return Ok(());
            };
            let chapters = self.store.context_subject_chapters(session)?;
            let attempt = GatherAttempt {
                previous_coverage: token.clone(),
                first_message_id: planned.message_range.first_message_id.clone(),
                last_message_id: planned.message_range.last_message_id.clone(),
                model_revision: self.models.gather_revision(),
                main_route: self.estimator.episode_fork_route(session),
            };
            if automatic_wake
                && self
                    .failed_attempts
                    .lock()
                    .unwrap()
                    .get(session)
                    .is_some_and(|failed| failed.suppresses(&attempt))
            {
                return Ok(());
            }
            let open = chapters
                .iter()
                .find(|c| c.status == SubjectChapterStatus::Open)
                .cloned();
            let ordinal = episodes.len() + 1;
            let cap = config.summary_target_tokens;
            let input = SummaryInput {
                session_id: session.into(),
                focus: manual.flatten().map(str::to_owned),
                previous_summary: last_valid_summary(&episodes),
                turn_request: planned
                    .origin_request_id
                    .as_ref()
                    .map(|id| {
                        snapshot
                            .message(snapshot.position(id)?)
                            .map(|m| render_task_anchor(&m))
                    })
                    .transpose()?,
                episode_text: render_episode_range(
                    &snapshot,
                    planned.message_range.start,
                    planned.message_range.end,
                    config.tool_evidence_tokens,
                )?,
                cap,
            };
            let fork = self.context_fork(
                session,
                &planned.message_range.first_message_id,
                &planned.message_range.last_message_id,
            )?;
            self.failed_attempts
                .lock()
                .unwrap()
                .insert(session.into(), attempt);
            let summary = match fork {
                Some((fork, cold)) => {
                    self.models
                        .record_fork_context(session, &fork.request, &cold);
                    self.summarize_forked(session, input, fork).await?
                }
                None => {
                    self.counted(
                        session,
                        RequestKind::SummaryFork,
                        self.models.summarize(input),
                    )
                    .await?
                }
            };
            anyhow::ensure!(
                !summary.title.trim().is_empty() && !summary.summary.trim().is_empty(),
                "Episode summarization returned an empty title or summary"
            );
            if let Some(reason) =
                crate::episode_models::summary_output_reason("summary", &summary.summary)
            {
                anyhow::bail!("Episode summarization returned invalid memory: {reason}");
            }
            if !self.session_exists(session)? {
                return Ok(());
            }
            let mut chapter = match open {
                Some(chapter) => chapter,
                None => chapters::new_open_chapter(session, chapters.len() + 1, ordinal),
            };
            chapter.last_episode_ordinal = ordinal;
            let episode = ContextEpisode {
                id: new_id(),
                session_id: session.into(),
                ordinal,
                first_message_id: planned.message_range.first_message_id,
                last_message_id: planned.message_range.last_message_id,
                source_tokens: planned.source_tokens,
                cap,
                origin_request_id: planned.origin_request_id,
                title: summary.title,
                summary: summary.summary,
                model: summary.model,
                usage: Some(summary.usage),
                reasoning: summary.reasoning,
                created_at: now(),
                chapter_id: chapter.id.clone(),
            };
            let batch = EpisodeBatch {
                episode,
                decisions: Vec::new(),
                open_chapter: chapter,
                closed_chapter: None,
                close_after_episode: None,
                expected_previous_coverage: token.clone(),
            };
            let trigger = match (one_episode, manual.is_some()) {
                (true, true) => ContextTrigger::Emergency,
                (true, false) => ContextTrigger::Pressure,
                (false, true) => ContextTrigger::Manual,
                (false, false) => ContextTrigger::SourceSize,
            };
            let events = events::gather_events(&batch, trigger, config);
            if !self.session_exists(session)? {
                return Ok(());
            }
            if let Err(error) = self.store.save_episode_batch_with_events(&batch, &events) {
                if self.store.episode_coverage_token(session)? != token {
                    continue;
                }
                return Err(error);
            }
            self.settle_calls(session);
            self.failed_attempts.lock().unwrap().remove(session);
            if one_episode {
                return Ok(());
            }
        }
    }
}
