//! Serving-view rendering, projection clipping/masking, and context preparation.
use super::*;

impl SummarizingContext {
    pub(super) fn apply_projection(
        message: &mut Message,
        masked: &HashSet<&str>,
        clipped: &HashSet<&str>,
    ) {
        if masked.contains(message.id.as_str()) {
            message.content = bubblepaw_core::text_blocks(format!(
                "[tool output {}, {} chars; history_read can fetch it]",
                message.id,
                message.text().chars().count()
            ));
            let output = message.text().into_owned();
            if let Some(state) = &mut message.provider_state
                && let Some(items) = state["items"].as_array_mut()
            {
                for item in items {
                    if item["type"] == "function_call_output" {
                        item["output"] = json!(&output);
                    }
                }
            }
        }
        for (index, call) in message.tool_calls.iter_mut().enumerate() {
            if clipped.contains(call.id.as_str()) {
                let original = call.arguments.to_string();
                let preview: String = original.chars().take(500).collect();
                call.arguments = json!({"_history_preview":format!("{preview} [… {} chars clipped; history_read can fetch it] (tool call {})", original.chars().count().saturating_sub(500), call.id)});
                if let Some(state) = &mut message.provider_state {
                    bubblepaw_ai::adapter::replay_state::clear_argument_layout(state, index);
                    for item in state["items"].as_array_mut().into_iter().flatten() {
                        if item["type"] == "function_call" && item["call_id"] == call.id {
                            item["arguments"] = json!(call.arguments.to_string());
                        }
                    }
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn render_saved(
        &self,
        session: &str,
        history: &[Message],
        view: &ContextView,
    ) -> Result<Vec<Message>> {
        let cutoff = self.frontier_index(session, history, view.frontier)?;
        let masked = view
            .masked_tool_output_ids
            .iter()
            .map(String::as_str)
            .collect();
        let clipped = view
            .clipped_tool_call_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut messages = view.prefix.clone();
        for original in history.iter().skip(cutoff.map_or(0, |i| i + 1)) {
            let mut message = original.clone();
            Self::apply_projection(&mut message, &masked, &clipped);
            messages.push(message);
        }
        Ok(messages)
    }

    pub(super) fn active_view(
        &self,
        session: &str,
        history: &[Message],
        checkpoint: Option<&ContextCheckpoint>,
        chapters: &[ContextChapter],
        threshold: usize,
    ) -> Result<Vec<Message>> {
        if let Some(view) = self.store.context_view(session)? {
            return self.render_saved(session, history, &view);
        }
        if self.store.session(session)?.context_strategy != ContextStrategy::Lcm {
            return Ok(history.to_vec());
        }
        let mut messages = self.legacy_prefix(session, history, checkpoint, chapters, threshold)?;
        let cutoff = Self::covered_cutoff(history, checkpoint, chapters)?;
        if let Some(index) = history.iter().rposition(is_typed_user)
            && cutoff.is_some_and(|cutoff| index <= cutoff)
        {
            messages.push(history[index].clone());
        }
        messages.extend_from_slice(&history[cutoff.map_or(0, |i| i + 1)..]);
        Ok(messages)
    }

    #[cfg(test)]
    pub(super) fn tail_start(&self, history: &[Message]) -> usize {
        let mut tokens = 0;
        for index in (0..history.len()).rev() {
            tokens += self.message_tokens(&history[index]);
            if tokens >= self.config.lcm.raw_tail_tokens {
                return index;
            }
        }
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepared_episode_view(
        &self,
        session: &str,
        snapshot: &HistorySnapshot,
        legacy: &[Message],
        episodes: &[ContextEpisode],
        subject_chapters: &[ContextSubjectChapter],
        legacy_cutoff: Option<usize>,
        tail_start: usize,
        config: &SummaryConfig,
        mut request: ModelRequest,
        manual: bool,
    ) -> Result<(ContextView, ModelRequest)> {
        let saved_frontier = self
            .store
            .context_view(session)?
            .and_then(|view| view.frontier);
        let saved_cutoff = saved_frontier
            .map(|seq| {
                snapshot
                    .metadata
                    .iter()
                    .enumerate()
                    .find(|(index, _)| snapshot.seq(*index) == seq)
                    .map(|(index, _)| index)
                    .context("Saved view frontier is missing from canonical history")
            })
            .transpose()?;
        let boundaries = episodes
            .iter()
            .map(|episode| snapshot.position(&episode.last_message_id))
            .collect::<Result<Vec<_>>>()?;
        let initial_cutoff = boundaries
            .iter()
            .copied()
            .filter(|end| !manual || *end < tail_start)
            .max()
            .into_iter()
            .chain(saved_cutoff)
            .chain(legacy_cutoff)
            .max();
        let mut selected = self.cold_candidate_view(
            session,
            snapshot,
            legacy,
            episodes,
            subject_chapters,
            initial_cutoff,
            config.threshold(),
            tail_start,
        )?;
        request.messages = self.render_cold_saved(session, snapshot, &selected)?;
        selected.tokens = self.estimated_tokens(&request);
        request.messages = self.render_cold_saved(session, snapshot, &selected)?;
        let after = self.estimated_tokens(&request);
        selected.tokens = after;
        Ok((selected, request))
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
        let checkpoint = if strategy == ContextStrategy::Lcm {
            self.store.context_checkpoint(session)?
        } else {
            None
        };
        let chapters = self.store.context_chapters(session)?;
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
        let history = request.messages.clone();
        let current_system_prompt = request.system_prompt.clone();
        request = self.serving_view(session, request, config.threshold())?;
        if !manual && !self.automatic() {
            return Ok(PreparedContext {
                request,
                notice: None,
                usage: None,
            });
        }
        let before = self.register_request(session, &request, checkpoint.as_ref(), &chapters)?;
        let input_before = self.estimated_tokens(&request);
        let bytes_before = bubblepaw_core::prepared_request_bytes(&request)?;
        if !manual
            && pressure.is_none()
            && before <= config.threshold()
            && bubblepaw_core::prepared_request_bytes(&request)? <= config.max_request_bytes
        {
            return Ok(PreparedContext {
                request,
                notice: None,
                usage: None,
            });
        }
        self.capture_episode_request(session, &request, self.provider.clone(), false);
        drop(history);
        let served = (!manual).then(|| request.clone());
        let mut snapshot = HistorySnapshot::index(&self.store, session)?;
        let saved_frontier = self
            .store
            .context_view(session)?
            .and_then(|view| view.frontier);
        let scan_start = if let Some(frontier) = saved_frontier {
            let saved_end = snapshot
                .metadata
                .iter()
                .enumerate()
                .find(|(index, _)| snapshot.seq(*index) == frontier)
                .map(|(index, _)| index + 1)
                .context("Saved view frontier is missing from canonical history")?;
            let covered_end = self
                .store
                .episode_coverage_token(session)?
                .as_deref()
                .map(|id| snapshot.position(id).map(|index| index + 1))
                .transpose()?
                .unwrap_or(0);
            saved_end.min(covered_end)
        } else if strategy == ContextStrategy::Lcm {
            Self::covered_cutoff(&snapshot.metadata, checkpoint.as_ref(), &chapters)?
                .map_or(0, |index| index + 1)
        } else {
            0
        };
        snapshot.scan(scan_start, self)?;
        let mut tail_start = snapshot.tail_start(self.config.lcm.raw_tail_tokens);
        if manual {
            tail_start = tail_start.max(
                snapshot
                    .metadata
                    .iter()
                    .rposition(is_typed_user)
                    .unwrap_or(0),
            );
            tail_start = complete_prefix_end(&snapshot.metadata, tail_start);
            let applied = self
                .store
                .context_view(session)?
                .and_then(|view| view.frontier);
            if tail_start == 0
                || applied.is_some_and(|frontier| snapshot.seq(tail_start - 1) <= frontier)
            {
                return Ok(PreparedContext {
                    request,
                    notice: Some("Nothing to compact: no older complete messages before the retained recent turn. Original history retained.".into()),
                    usage: None,
                });
            }
        }
        let worker = self.worker.lock().unwrap().upgrade();
        if manual {
            let worker = worker
                .as_ref()
                .context("Manual compaction requires a summary worker")?;
            let episode_config = config.lcm.episodes.for_compaction(
                input_before,
                config.lcm.apply_target(config.threshold()),
                config.lcm.raw_tail_tokens,
            );
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => anyhow::bail!("Context summarization cancelled"),
                result = tokio::time::timeout(config.timeout, worker.compact_until_with_config(session, tail_start, focus, Some(episode_config))) => {
                    result.context("Manual compaction timed out")??;
                }
            }
        }

        ensure!(
            !cancellation.is_cancelled(),
            "Context summarization cancelled"
        );
        request.system_prompt = current_system_prompt;
        let surface_rebind = self.refresh_surface(session, &mut request)?;
        let episodes = self.store.context_episodes(session)?;
        let subject_chapters = self.store.context_subject_chapters(session)?;
        let legacy = self.legacy_prefix(
            session,
            &snapshot.metadata,
            checkpoint.as_ref(),
            &chapters,
            config.threshold(),
        )?;
        let legacy_cutoff =
            Self::covered_cutoff(&snapshot.metadata, checkpoint.as_ref(), &chapters)?;
        let (mut selected, mut request) = self.prepared_episode_view(
            session,
            &snapshot,
            &legacy,
            &episodes,
            &subject_chapters,
            legacy_cutoff,
            tail_start,
            &config,
            request,
            manual,
        )?;
        let advances_coverage = |view: &ContextView| {
            view.frontier
                .is_some_and(|frontier| saved_frontier.is_none_or(|old| frontier > old))
        };
        let extra = pressure.map_or(0, |(tokens, _)| tokens);
        let mut degraded: Option<String> = None;
        if !manual
            && let Some(worker) = &worker
            && let Some(served) = served
        {
            if self.summary_failed_this_turn(session, &served)
                && self.fits_actual_window(&served, &config, extra)?
            {
                // A summary already failed in this user turn: do not retry it
                // before every model request while the request still fits.
                return Ok(PreparedContext {
                    request: served,
                    notice: None,
                    usage: None,
                });
            }
            self.forget_summary_failure(session);
            let gathered = self
                .gather_to_target(
                    summarization_gather::GatherInput {
                        session,
                        snapshot: &snapshot,
                        legacy: &legacy,
                        legacy_cutoff,
                        tail_start,
                        config: &config,
                        worker,
                        cancellation: &cancellation,
                        saved_frontier,
                    },
                    selected.clone(),
                    request.clone(),
                )
                .await;
            match gathered {
                Ok(done) => (selected, request) = done,
                Err(error) if cancellation.is_cancelled() => return Err(error),
                Err(error) => {
                    let input = summarization_degraded::FallbackInput {
                        session,
                        snapshot: &snapshot,
                        legacy: &legacy,
                        legacy_cutoff,
                        tail_start,
                        config: &config,
                        saved_frontier,
                        extra,
                    };
                    match self.fall_back(input, request, served, error)? {
                        summarization_degraded::Fallback::Apply(view, next, warning) => {
                            (selected, request) = (view, next);
                            degraded = Some(warning);
                        }
                        summarization_degraded::Fallback::Serve(prepared) => return Ok(prepared),
                    }
                }
            }
        }
        let after = self.estimated_tokens(&request);
        if degraded.is_none()
            && let Some((tokens, _)) = pressure
        {
            ensure!(
                after <= config.threshold(),
                "Prepared request including harness reminders exceeds the context budget ({} > {original_threshold} tokens)",
                after.saturating_add(tokens)
            );
            ensure!(
                bubblepaw_core::prepared_request_bytes(&request)? <= config.max_request_bytes,
                "Prepared request including harness reminders exceeds the byte budget"
            );
            ensure!(
                advances_coverage(&selected),
                "Prepared request including harness reminders exceeds the context budget; no new complete episode coverage is ready"
            );
        }
        ensure!(
            degraded.is_some() || after <= config.threshold(),
            "Context summarization failed: retained recent input still exceeds the context budget; view was not changed"
        );
        ensure!(
            degraded.is_some()
                || bubblepaw_core::prepared_request_bytes(&request)? <= config.max_request_bytes,
            "Context summarization failed: prepared request exceeds the byte budget; view was not changed"
        );
        ensure!(
            advances_coverage(&selected),
            "Context summarization failed: no new complete episode coverage is ready; view was not changed"
        );
        ensure!(
            !cancellation.is_cancelled(),
            "Context summarization cancelled"
        );
        self.finish_view_blocks(&mut selected, &request);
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
        let event = self.applied_event(
            session,
            &snapshot,
            &selected,
            &legacy,
            input_before,
            after,
            trigger_text,
            manual,
        )?;
        self.store.save_context_view_with_surface(
            &selected,
            Some(&event),
            surface_rebind.as_ref(),
        )?;
        if surface_rebind.is_some() {
            self.surface_rebinds.lock().unwrap().insert(session.into());
        }
        self.mark_prefix_change(session, "lcm_apply");
        self.register_request(session, &request, checkpoint.as_ref(), &chapters)?;
        if let Some(warning) = &degraded {
            self.remember_summary_failure(session, &request);
            return Ok(PreparedContext {
                request,
                notice: Some(format!(
                    "{warning} Applied the episodes that were already summarized; estimated active context: {after} tokens."
                )),
                usage: None,
            });
        }
        Ok(PreparedContext {
            request,
            notice: Some(format!(
                "Context summarized. Original history retained; estimated active context: {after} tokens."
            )),
            usage: None,
        })
    }
}
