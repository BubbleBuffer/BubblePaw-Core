//! Single-pass compaction, failure suppression, and atomic episode/view commit.
use super::summarize::SpanRequest;
use super::*;
use crate::{
    history_snapshot::HistorySnapshot,
    lcm::{self, RESUME_AFTER_COMPACTION},
    lcm_archive,
    lcm_tokens::text_tokens,
};
use bubblepaw_core::{
    CancellationToken, ContextEpisode, ContextEvent, ContextEventKind, ContextTrigger,
    ContextWriter,
};

impl LcmContext {
    pub(super) async fn prepare_context(
        &self,
        session: &str,
        mut request: ModelRequest,
        cancellation: CancellationToken,
        manual: bool,
        focus: Option<&str>,
        pressure: Option<(usize, usize)>,
    ) -> Result<PreparedContext> {
        self.store.session(session)?;
        if !manual && !self.automatic() && self.store.context_view(session)?.is_none() {
            let episodes = self.store.context_episodes(session)?;
            if episodes.is_empty() {
                return Ok(PreparedContext {
                    request,
                    notice: None,
                    usage: None,
                });
            }
        }
        let mut config = self.config_for_request(session, &request);
        let original_threshold = config.threshold();
        if let Some((tokens, bytes)) = pressure {
            config.pressure_tokens = tokens;
            config.max_request_bytes = config.max_request_bytes.saturating_sub(bytes);
            ensure!(
                config.threshold() > 0,
                "Prepared request including harness reminders exceeds the context budget ({tokens} > {original_threshold} tokens)"
            );
        }
        ensure!(
            config.threshold() > 0,
            "Model context window must exceed the configured output reserve"
        );
        let current_system_prompt = request.system_prompt.clone();
        request = self.serving_view(session, request)?;
        let existing_episodes = self.store.context_episodes(session)?;
        if !existing_episodes.is_empty() {
            self.rebuild_stored_view(session, &existing_episodes, &config, &mut request)?;
        }
        if !manual && !self.automatic() {
            return Ok(PreparedContext {
                request,
                notice: None,
                usage: None,
            });
        }
        let before = self.register_request(session, &request)?;
        let input_before = self.estimated_tokens(&request);
        let bytes_before = bubblepaw_core::prepared_request_bytes(&request)?;
        if !manual
            && pressure.is_none()
            && before <= config.threshold()
            && bytes_before <= config.max_request_bytes
        {
            return Ok(PreparedContext {
                request,
                notice: None,
                usage: None,
            });
        }
        self.capture_request(session, &request, self.provider.clone(), false);
        let served = (!manual).then(|| request.clone());
        let extra = pressure.map_or(0, |(tokens, _)| tokens);
        if !manual
            && let Some(served) = &served
            && self.summary_failed_this_turn(session, served)
            && self.fits_actual_window(served, &config, extra)?
        {
            return Ok(PreparedContext {
                request: served.clone(),
                notice: None,
                usage: None,
            });
        }
        self.forget_summary_failure(session);

        let mut snapshot = HistorySnapshot::index(&self.store, session)?;
        let token = self.store.episode_coverage_token(session)?;
        let prev_end = token
            .as_deref()
            .map(|id| snapshot.position(id).map(|index| index + 1))
            .transpose()?
            .unwrap_or(0);
        if prev_end > 0 {
            snapshot.seed_complete_prefix(prev_end);
        }
        let counts = snapshot.scan_with(prev_end, |message| self.source_message_tokens(message))?;
        // A provider overflow or a request over the byte cap plans one pressure
        // cut whose raw tail really fits the tail budget.
        let squeeze = !manual && (pressure.is_some() || bytes_before > config.max_request_bytes);
        let planned = if squeeze {
            lcm::plan_cut_squeezed(
                &snapshot.metadata,
                &counts,
                prev_end,
                config.lcm.raw_tail_tokens,
                config.threshold(),
            )
        } else {
            lcm::plan_cut(
                &snapshot.metadata,
                &counts,
                prev_end,
                config.lcm.raw_tail_tokens,
                config.threshold(),
                manual,
            )
        };
        let Some(initial_cut) = planned else {
            if manual {
                return Ok(PreparedContext {
                    request,
                    notice: Some("Nothing to compact: no older complete messages before the retained recent turn. Original history retained.".into()),
                    usage: None,
                });
            }
            if let Some(served) = served
                && self.fits_actual_window(&served, &config, extra)?
            {
                return Ok(PreparedContext {
                    request: served,
                    notice: Some("Nothing to compact; continuing because the request still fits the model's context window.".into()),
                    usage: None,
                });
            }
            anyhow::bail!("Context summarization failed: no complete messages can be compacted");
        };

        let sizes = config.memory_sizes();
        let leaving = lcm_archive::leaving(&existing_episodes, &sizes);
        let span_request = SpanRequest {
            session,
            snapshot: &snapshot,
            counts: &counts,
            prev_end,
            initial_cut,
            episodes: &existing_episodes,
            leaving: leaving.clone(),
            sizes,
            focus,
            config: &config,
            cancellation: &cancellation,
        };
        let (final_cut, summary, notes_at) = match self.summarize_span(&span_request).await {
            Ok(done) => done,
            Err(error) if manual || cancellation.is_cancelled() => return Err(error),
            Err(error) => {
                if let Some(served) = served
                    && self.fits_actual_window(&served, &config, extra)?
                {
                    self.remember_summary_failure(session, &served);
                    return Ok(PreparedContext {
                        request: served,
                        notice: Some(Self::summary_failure_notice(&error)),
                        usage: None,
                    });
                }
                return Err(error);
            }
        };
        ensure!(
            !cancellation.is_cancelled(),
            "Context summarization cancelled"
        );

        let ordinal = existing_episodes
            .last()
            .map_or(1, |episode| episode.ordinal + 1);
        let first_message_id = snapshot.metadata[prev_end].id.clone();
        let last_message_id = snapshot.metadata[final_cut - 1].id.clone();
        let source_tokens: usize = counts[prev_end..final_cut].iter().sum();
        let target_tokens = sizes.episode;
        let mut parsed = lcm_archive::parse(&summary.summary, &summary.title);
        let title_source = parsed
            .title
            .lines()
            .chain(summary.title.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("Summary");
        let title = title_source.chars().take(120).collect::<String>();
        parsed.title = title.clone();
        let archive_through = (leaving.start() <= leaving.end()
            && parsed
                .archive
                .as_ref()
                .is_some_and(|(_, archive)| !archive.trim().is_empty()))
        .then(|| *leaving.end());
        let stored = lcm_archive::stored_summary(&parsed, archive_through);
        let episode = ContextEpisode {
            id: lcm::id(),
            session_id: session.into(),
            ordinal,
            first_message_id: first_message_id.clone(),
            last_message_id: last_message_id.clone(),
            source_tokens,
            cap: target_tokens,
            origin_request_id: None,
            title,
            summary: stored,
            model: summary.model,
            usage: Some(summary.usage),
            reasoning: summary.reasoning,
            created_at: lcm::now(),
            chapter_id: String::new(),
        };
        let trigger = if manual {
            ContextTrigger::Manual
        } else {
            ContextTrigger::Pressure
        };
        let written_event = ContextEvent {
            id: lcm::id(),
            session_id: session.into(),
            kind: ContextEventKind::EpisodeWritten,
            created_at: episode.created_at.clone(),
            trigger,
            trigger_text: if manual {
                "user asked to compact".into()
            } else {
                format!(
                    "lcm span: {} source tokens, target {}",
                    episode.source_tokens, target_tokens
                )
            },
            first_message_id,
            last_message_id: last_message_id.clone(),
            episode_ids: vec![episode.id.clone()],
            summary_id: Some(episode.id.clone()),
            tokens_before: Some(episode.source_tokens as u64),
            tokens_after: text_tokens(&episode.summary) as u64,
            input_before: None,
            input_after: None,
            input_estimated: true,
        };
        self.store
            .save_episode_with_events(&episode, token.as_deref(), &[written_event])?;

        request.system_prompt = current_system_prompt;
        let surface_rebind = self.refresh_surface(session, &mut request)?;
        let episodes = self.store.context_episodes(session)?;
        let (rendered, after) = self.assemble_bounded(
            session,
            &snapshot,
            &episodes,
            final_cut,
            &config,
            &mut request,
        )?;
        let after_bytes = bubblepaw_core::prepared_request_bytes(&request)?;
        if let Some((tokens, _)) = pressure {
            ensure!(
                after <= config.threshold(),
                "Prepared request including harness reminders exceeds the context budget ({} > {original_threshold} tokens)",
                after.saturating_add(tokens)
            );
            ensure!(
                after_bytes <= config.max_request_bytes,
                "Prepared request including harness reminders exceeds the byte budget"
            );
        }
        ensure!(
            after <= config.threshold(),
            "Context summarization failed: retained recent input still exceeds the context budget ({after} > {} tokens); view was not changed",
            config.threshold()
        );
        ensure!(
            after_bytes <= config.max_request_bytes,
            "Context summarization failed: prepared request exceeds the byte budget; view was not changed"
        );
        ensure!(
            !cancellation.is_cancelled(),
            "Context summarization cancelled"
        );

        let view = self.finish_view(
            session,
            snapshot.seq(final_cut - 1),
            target_tokens,
            after,
            &rendered,
            &request,
            &config,
        );
        let trigger_text = if manual {
            "User asked to compact".into()
        } else if bytes_before > config.max_request_bytes {
            format!(
                "Input reached {bytes_before} bytes, cap {}",
                config.max_request_bytes
            )
        } else {
            let measurement = if before > input_before {
                "Calibrated input"
            } else {
                "Input"
            };
            format!(
                "{measurement} reached {before} tokens, cap {}",
                config.threshold()
            )
        };
        let applied_event = ContextEvent {
            id: lcm::id(),
            session_id: session.into(),
            kind: ContextEventKind::Applied,
            created_at: lcm::now(),
            trigger,
            trigger_text,
            first_message_id: snapshot.metadata[0].id.clone(),
            last_message_id,
            episode_ids: rendered.episode_ids,
            summary_id: (episodes.len() == 1).then_some(episode.id),
            tokens_before: Some(rendered.total_source_tokens),
            tokens_after: rendered.total_summary_tokens,
            input_before: Some(input_before as u64),
            input_after: Some(after as u64),
            input_estimated: true,
        };
        self.store.save_context_view_with_surface(
            &view,
            Some(&applied_event),
            surface_rebind.as_ref(),
        )?;
        self.captures.lock().unwrap().remove(session);
        self.keep_working_notes(session, notes_at.zip(parsed.working_notes));
        if surface_rebind.is_some() {
            self.surface_rebinds.lock().unwrap().insert(session.into());
        }
        self.prefix_changes
            .lock()
            .unwrap()
            .insert(session.into(), "lcm_apply".into());
        self.register_request(session, &request)?;
        self.store.flush_request_usage(session)?;
        Ok(PreparedContext {
            request,
            notice: Some(format!(
                "Context summarized. Original history retained; estimated active context: {after} tokens."
            )),
            usage: None,
        })
    }

    /// Hold the notes of the summary just applied for the next request's tail.
    fn keep_working_notes(&self, session: &str, notes: Option<(usize, String)>) {
        let mut held = self.working_notes.lock().unwrap();
        match notes {
            Some((at, notes)) => held.insert(
                session.into(),
                format!(
                    "Working notes at message {at} (a newer user message takes precedence):\n{notes}\n\nContinue with the next step."
                ),
            ),
            None => held.remove(session),
        };
    }

    /// What the model reads last after an applied compaction: its working notes,
    /// or else, after an automatic one, the plain instruction to go on.
    pub(super) fn write_continuation(
        &self,
        session: &str,
        writer: &ContextWriter<'_>,
        resume: bool,
    ) {
        // Its own kind: inside the inventory it would change that text,
        // and the plain inventory would be sent again a step later.
        match self.working_notes.lock().unwrap().get(session) {
            Some(notes) => writer.remind_fresh("working_notes", notes),
            None if resume => writer.remind_fresh("resume", RESUME_AFTER_COMPACTION),
            None => {}
        }
    }
}
