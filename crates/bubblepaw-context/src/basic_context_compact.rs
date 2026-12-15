//! Single-pass compaction, failure suppression, and commit for `BasicLcmContext`.
use super::summarize::SpanRequest;
use super::*;
use crate::{
    basic_lcm::{self, LcmSpan},
    episodes::text_tokens,
    history_snapshot::HistorySnapshot,
    summarization::{id, now, summarization_facts::partition_span_blocks},
};
use bubblepaw_core::{
    CancellationToken, ContextBlock, ContextBlockKind, ContextEpisode, ContextEvent,
    ContextEventKind, ContextStrategy, ContextSubjectChapter, ContextTrigger, ContextView,
    EpisodeBatch, MessageOrigin, SubjectChapterStatus,
};

impl BasicLcmContext {
    fn refresh_surface(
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
    ) -> Result<basic_lcm::VerbatimUsers> {
        let mut selected = Vec::new();
        for (index, meta) in snapshot.metadata[start..end].iter().enumerate() {
            if basic_lcm::is_verbatim_user(meta) {
                selected.push(snapshot.message(start + index)?);
            }
        }
        Ok(basic_lcm::extract_verbatim_users(
            &selected,
            basic_lcm::MAX_USER_MESSAGE_TOKENS,
            basic_lcm::MAX_SPAN_USER_TOKENS,
        ))
    }

    pub(super) async fn prepare_context(
        &self,
        session: &str,
        mut request: ModelRequest,
        cancellation: CancellationToken,
        manual: bool,
        focus: Option<&str>,
        pressure: Option<(usize, usize)>,
    ) -> Result<PreparedContext> {
        let strategy = self.store.session(session)?.context_strategy;
        if !manual && !self.automatic() && self.store.context_view(session)?.is_none() {
            return Ok(PreparedContext {
                request,
                notice: None,
                usage: None,
            });
        }
        ensure!(
            !manual || strategy == ContextStrategy::Lcm,
            "Manual compaction requires an LCM session; the session strategy is fixed"
        );
        let mut config = self.config_for_request(session, &request);
        let original_threshold = config.threshold();
        if let Some((tokens, bytes)) = pressure {
            config.threshold_cap = original_threshold
                .saturating_sub(tokens)
                .saturating_add(config.lcm.output_reserve_tokens);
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
        let Some(initial_cut) = basic_lcm::plan_cut(
            &snapshot.metadata,
            &counts,
            prev_end,
            config.lcm.raw_tail_tokens,
            config.threshold(),
            manual,
        ) else {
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

        let existing_episodes = self.store.context_episodes(session)?;
        let span_request = SpanRequest {
            session,
            snapshot: &snapshot,
            counts: &counts,
            prev_end,
            initial_cut,
            has_prior_summaries: !existing_episodes.is_empty(),
            focus,
            config: &config,
            cancellation: &cancellation,
        };
        let (final_cut, summary) = match self.summarize_span(&span_request).await {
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

        let ordinal = existing_episodes.len() + 1;
        let first_message_id = snapshot.metadata[prev_end].id.clone();
        let last_message_id = snapshot.metadata[final_cut - 1].id.clone();
        let source_tokens: usize = counts[prev_end..final_cut].iter().sum();
        let target_tokens = basic_lcm::summary_target_tokens(
            source_tokens,
            config.lcm.episodes.summary_target_tokens,
        );
        let mut chapter = match self.store.open_subject_chapter(session)? {
            Some(chapter) => chapter,
            None => ContextSubjectChapter {
                id: id(),
                session_id: session.into(),
                ordinal: self.store.context_subject_chapters(session)?.len() + 1,
                first_episode_ordinal: ordinal,
                last_episode_ordinal: ordinal,
                status: SubjectChapterStatus::Open,
                description: None,
                summary: None,
                related_ids: Vec::new(),
                related_evidence: Vec::new(),
                decisions: None,
                sections: None,
                model: None,
                usage: None,
                reasoning: None,
            },
        };
        chapter.last_episode_ordinal = ordinal;
        let title = summary
            .title
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("Summary")
            .chars()
            .take(120)
            .collect::<String>();
        let episode = ContextEpisode {
            id: id(),
            session_id: session.into(),
            ordinal,
            first_message_id: first_message_id.clone(),
            last_message_id: last_message_id.clone(),
            source_tokens,
            cap: target_tokens,
            origin_request_id: None,
            title,
            summary: summary.summary,
            model: summary.model,
            usage: Some(summary.usage),
            reasoning: summary.reasoning,
            created_at: now(),
            chapter_id: chapter.id.clone(),
        };
        let batch = EpisodeBatch {
            episode: episode.clone(),
            decisions: Vec::new(),
            open_chapter: chapter,
            closed_chapter: None,
            close_after_episode: None,
            expected_previous_coverage: token,
        };
        let trigger = if manual {
            ContextTrigger::Manual
        } else {
            ContextTrigger::Pressure
        };
        let written_event = ContextEvent {
            id: id(),
            session_id: session.into(),
            kind: ContextEventKind::EpisodeWritten,
            created_at: episode.created_at.clone(),
            trigger,
            trigger_text: if manual {
                "user asked to compact".into()
            } else {
                format!(
                    "basic lcm span: {} source tokens, target {}",
                    episode.source_tokens, target_tokens
                )
            },
            first_message_id: first_message_id.clone(),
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
            .save_episode_batch_with_events(&batch, &[written_event])?;

        request.system_prompt = current_system_prompt;
        let surface_rebind = self.refresh_surface(session, &mut request)?;
        let episodes = self.store.context_episodes(session)?;
        let mut spans = Vec::with_capacity(episodes.len());
        let mut span_blocks = Vec::with_capacity(episodes.len());
        let mut total_source_tokens = 0_u64;
        let mut total_summary_tokens = 0_u64;
        for ep in &episodes {
            let start = snapshot.position(&ep.first_message_id)?;
            let end = snapshot.position(&ep.last_message_id)? + 1;
            let verbatim = self.verbatim_for_range(&snapshot, start, end)?;
            let body = basic_lcm::render_span_body(&verbatim, &ep.summary);
            total_source_tokens = total_source_tokens.saturating_add(ep.source_tokens as u64);
            total_summary_tokens =
                total_summary_tokens.saturating_add(self.tokens(&ep.summary) as u64);
            spans.push(LcmSpan {
                ordinal: ep.ordinal,
                first_message_id: ep.first_message_id.clone(),
                last_message_id: ep.last_message_id.clone(),
                body,
            });
            span_blocks.push(ContextBlock {
                kind: ContextBlockKind::EpisodeSummary,
                tokens: 0,
                id: Some(ep.id.clone()),
                first_message_id: Some(ep.first_message_id.clone()),
                last_message_id: Some(ep.last_message_id.clone()),
            });
        }
        let (lcm_text, span_ends) =
            basic_lcm::render_lcm_message(&spans, self.models.has_history_tools(session));
        let lcm_message = Message {
            id: format!(
                "context:lcm:{}",
                bubblepaw_core::fingerprint(lcm_text.as_bytes())
            ),
            session_id: session.into(),
            role: Role::User,
            origin: Some(MessageOrigin::Generated),
            content: bubblepaw_core::text_blocks(lcm_text),
            created_at: episode.created_at.clone(),
            ..Default::default()
        };
        let mut blocks = partition_span_blocks(
            self.tokenizer,
            &lcm_message,
            0,
            span_ends.into_iter().zip(span_blocks).collect(),
        );
        let mut messages = vec![lcm_message];
        snapshot.walk(final_cut, snapshot.metadata.len(), |_, message| {
            messages.push(message);
            Ok(())
        })?;
        request.messages = messages;

        let after = self.estimated_tokens(&request);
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
            "Context summarization failed: retained recent input still exceeds the context budget; view was not changed"
        );
        ensure!(
            after_bytes <= config.max_request_bytes,
            "Context summarization failed: prepared request exceeds the byte budget; view was not changed"
        );
        ensure!(
            !cancellation.is_cancelled(),
            "Context summarization cancelled"
        );

        let header =
            self.tokens(&request.system_prompt) + self.tokens(&json!(request.tools).to_string());
        let canonical = header
            + 8
            + request
                .messages
                .iter()
                .map(|message| self.message_tokens(message))
                .sum::<usize>();
        blocks.insert(
            0,
            ContextBlock {
                kind: ContextBlockKind::Opening,
                tokens: (header + after.saturating_sub(canonical)) as u64,
                id: None,
                first_message_id: None,
                last_message_id: None,
            },
        );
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
        let view = ContextView {
            session_id: session.into(),
            frontier: Some(snapshot.seq(final_cut - 1)),
            system_prompt: String::new(),
            prefix: vec![request.messages[0].clone()],
            masked_tool_output_ids: Vec::new(),
            clipped_tool_call_ids: Vec::new(),
            created_at: now(),
            threshold: config.threshold(),
            budget: target_tokens,
            tokens: after,
            blocks,
            blocks_estimated: true,
        };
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
            id: id(),
            session_id: session.into(),
            kind: ContextEventKind::Applied,
            created_at: now(),
            trigger,
            trigger_text,
            first_message_id: snapshot.metadata[0].id.clone(),
            last_message_id,
            episode_ids: episodes.iter().map(|ep| ep.id.clone()).collect(),
            summary_id: (episodes.len() == 1).then(|| episode.id.clone()),
            tokens_before: Some(total_source_tokens),
            tokens_after: total_summary_tokens,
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
}
