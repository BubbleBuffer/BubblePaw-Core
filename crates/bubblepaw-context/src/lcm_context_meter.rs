//! Token metering, response calibration, and final admission for `LcmContext`.
use super::*;
use crate::{lcm::id, lcm_tokens::readable_thinking_tokens};
use bubblepaw_core::is_typed_user;

impl LcmContext {
    pub(super) fn request_meter_signature(
        &self,
        session: &str,
        request: &ModelRequest,
    ) -> Result<String> {
        let frozen = self.store.context_view(session)?;
        Ok(bubblepaw_core::fingerprint(
            json!({
                "view": frozen,
                "model": request.model,
                "system": request.system_prompt,
                "tools": request.tools,
            })
            .to_string()
            .as_bytes(),
        ))
    }

    #[doc(hidden)]
    pub fn register_request(&self, session: &str, request: &ModelRequest) -> Result<usize> {
        let (estimated, rendered_input) = self.estimated_input(request);
        let signature = self.request_meter_signature(session, request)?;
        let mut meters = self.meters.lock().unwrap();
        if meters.len() >= 64 && !meters.contains_key(session) {
            meters.clear();
        }
        let meter = meters.entry(session.into()).or_default();
        if meter.signature != signature || meter.rendered_input != rendered_input {
            meter.signature = signature;
            meter.anchor = None;
        }
        meter.pending = estimated;
        meter.pending_bytes = bubblepaw_core::prepared_request_bytes(request)?;
        meter.rendered_input = rendered_input;
        Ok(meter
            .anchor
            .map(|(previous_estimate, measured)| {
                measured
                    .saturating_add(estimated)
                    .saturating_sub(previous_estimate)
                    .max(estimated)
            })
            .unwrap_or(estimated))
    }

    pub(super) fn observe_context_response(&self, session: &str, response: &ModelResponse) {
        self.observe_capture_route(session, response);
        let multiple = response.multiple_requests()
            || response
                .last_request_usage
                .as_ref()
                .and_then(|last| last.input_tokens)
                .zip(response.usage.as_ref())
                .is_some_and(|(last, total)| total.input_tokens != last);
        let physical = match &response.last_request_usage {
            Some(_) if last_request_omits_reasoning(response) => None,
            Some(last) => last.input_tokens.map(|input| (input, last.output_tokens)),
            None if multiple => None,
            None => response
                .usage
                .as_ref()
                .filter(|usage| usage.input_tokens > 0)
                .map(|usage| (usage.input_tokens, Some(usage.output_tokens))),
        };
        let message = Message {
            id: id(),
            session_id: session.into(),
            role: Role::Assistant,
            content: bubblepaw_core::text_blocks(response.text.clone()),
            tool_calls: response.tool_calls.clone(),
            provider_state: response.provider_state.clone(),
            ..Default::default()
        };
        let opaque_blocks = response
            .provider_state
            .as_ref()
            .and_then(|state| state.get("content"))
            .filter(|blocks| {
                blocks.as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        (block["type"] == "thinking"
                            && block["signature"]
                                .as_str()
                                .is_some_and(|signature| !signature.is_empty()))
                            || (block["type"] == "redacted_thinking" && !block["data"].is_null())
                    })
                })
            });
        let mut meters = self.meters.lock().unwrap();
        if let Some(meter) = meters.get_mut(session) {
            meter.anchor = physical.and_then(|(input, output)| {
                // The last of several requests already has the reply's earlier
                // output in its input, so its output has to be counted with it.
                if meter.rendered_input && opaque_blocks.is_none() && !multiple {
                    Some((meter.pending, input as usize))
                } else {
                    output.map(|output| {
                        let represented = self.message_tokens(&message).saturating_add(
                            opaque_blocks.map_or(0, |blocks| {
                                readable_thinking_tokens(self.tokenizer, blocks, false)
                            }),
                        );
                        (
                            meter.pending.saturating_add(represented),
                            input.saturating_add(output) as usize,
                        )
                    })
                }
            });
        }
    }

    pub fn validate_final_request(
        &self,
        session: &str,
        request: &ModelRequest,
        provider: Arc<dyn Provider>,
    ) -> Result<()> {
        let bound = Self {
            provider,
            ..self.clone()
        };
        let config = bound.config_for_request(session, request);
        if !self.automatic() {
            let Some(window) = config.context_window else {
                return Ok(());
            };
            let estimate = bound.estimated_input(request).0;
            let reserve = config.lcm.output_reserve_tokens;
            ensure!(
                estimate.saturating_add(reserve) <= window,
                "Prepared request is about {estimate} tokens, which with {reserve} reserved for output exceeds the {window}-token context window, and auto-summarize is off. Compact the session manually (or turn auto_summarize on) before continuing."
            );
            return Ok(());
        }
        let threshold = config.threshold();
        ensure!(
            threshold > 0,
            "Model context window must exceed the configured output reserve"
        );
        let (unadjusted, rendered) = bound.estimated_input(request);
        let signature = self.request_meter_signature(session, request)?;
        let estimate = self
            .meters
            .lock()
            .unwrap()
            .get(session)
            .filter(|meter| meter.signature == signature && meter.rendered_input == rendered)
            .and_then(|meter| meter.anchor)
            .map(|(previous, measured)| {
                measured
                    .saturating_add(unadjusted)
                    .saturating_sub(previous)
                    .max(unadjusted)
            })
            .unwrap_or(unadjusted);
        let bytes = bubblepaw_core::prepared_request_bytes(request)?;
        if (estimate > threshold || bytes > config.max_request_bytes)
            && !bound.admit_after_summary_failure(session, request, &config)
        {
            let meters = self.meters.lock().unwrap();
            let meter = meters.get(session);
            return Err(bubblepaw_core::ContextBudgetExceeded {
                additional_tokens: meter.map_or(0, |m| unadjusted.saturating_sub(m.pending)),
                additional_bytes: meter.map_or(0, |m| bytes.saturating_sub(m.pending_bytes)),
                message: if estimate > threshold {
                    format!(
                        "Prepared request including harness reminders exceeds the context budget ({estimate} > {threshold} tokens)"
                    )
                } else {
                    "Prepared request including harness reminders exceeds the byte budget".into()
                },
            }
            .into());
        }
        Ok(())
    }

    fn user_turn(&self, session: &str, messages: &[Message]) -> Option<String> {
        if let Some(id) = messages
            .iter()
            .rev()
            .find(|message| is_typed_user(message))
            .map(|message| message.id.clone())
        {
            return Some(id);
        }
        let mut latest = None;
        let _ = self.store.for_each_message_header(session, |_, message| {
            if is_typed_user(&message) {
                latest = Some(message.id);
            }
            Ok(())
        });
        latest
    }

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
        if let Some(turn) = self.user_turn(session, &request.messages) {
            self.summary_failures
                .lock()
                .unwrap()
                .insert(session.into(), turn);
        }
    }

    pub(super) fn forget_summary_failure(&self, session: &str) {
        self.summary_failures.lock().unwrap().remove(session);
    }

    pub(super) fn summary_failed_this_turn(&self, session: &str, request: &ModelRequest) -> bool {
        let turn = self.user_turn(session, &request.messages);
        turn.is_some() && self.summary_failures.lock().unwrap().get(session) == turn.as_ref()
    }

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
}

/// Whether the last request of a split reply may lack reasoning that the next
/// request has. A Responses model can leave out reasoning from before the last
/// user message, here the continue prompt, which the stored reply does not keep.
fn last_request_omits_reasoning(response: &ModelResponse) -> bool {
    let responses = response
        .provider_state
        .as_ref()
        .is_some_and(|state| state["adapter"] == "responses");
    responses
        && response
            .request_usages
            .split_last()
            .is_some_and(|(_, earlier)| {
                earlier
                    .iter()
                    .any(|usage| usage.reasoning_tokens.is_some_and(|tokens| tokens > 0))
            })
}
