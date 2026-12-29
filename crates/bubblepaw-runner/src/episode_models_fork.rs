//! Full-prefix fork assembly and dispatch; provider decorators do not rebuild it.
use super::*;
use bubblepaw_core::{ModelResponse, Reminder, request_components};
#[path = "episode_models_admission.rs"]
mod admission;
#[path = "episode_models_delivery.rs"]
mod delivery;
pub(super) use delivery::{ForkDelivery, message_numbers};

pub(super) async fn summarize_fork_attempt(
    models: &HttpEpisodeModels,
    prompt: &SummaryInput,
    fork: &EpisodeFork,
    route: &str,
    attempt: usize,
) -> Result<SummaryResult> {
    let session_id = prompt.session_id.as_str();
    let mut request = fork.request.clone();
    request.output_schema = None;
    request.model = route.to_owned();
    let unavailable = |reason: &str| models.fork_unavailable(session_id, route, reason);
    if fork.provider.branch(&request.model).is_none() {
        // An explicit `fork` on a provider that cannot fork never summarizes; say so
        // once per session instead of leaving only a suppressed retry.
        models.context_route.warn_once(
            session_id,
            "summary_input_unsupported",
            json!({
                "model": route,
                "summary_input": "fork",
                "reason": "unsupported_protocol",
                "message": "context.lcm.summary_input = \"fork\" cannot run on this provider, so episodes are not summarized; set summary_input to \"auto\" or \"episode\"",
            }),
        );
        return Err(unavailable("unsupported_protocol"));
    }
    let delivery = ForkDelivery::new(&request, "submit_summary");
    let first = request
        .messages
        .iter()
        .position(|message| message.id == fork.first_message_id);
    let last = request
        .messages
        .iter()
        .position(|message| message.id == fork.last_message_id);
    let (Some(first), Some(last)) = (first, last) else {
        return Err(unavailable("source_range_missing"));
    };
    if first > last {
        return Err(unavailable("source_range_invalid"));
    }
    // Never let a concurrent main continuation leak future events into an
    // earlier episode, even when a caller supplies a later capture.
    request.messages.truncate(last + 1);
    let fork_point = request.messages.len();
    if !BranchView::of(fork.provider.as_ref(), &request, &|_| 0)
        .mapping
        .is_ok_and(|mapping| {
            mapping.is_some_and(|mapping| mapping.get("sources").is_some_and(Value::is_array))
        })
    {
        return Err(unavailable("source_mapping_unavailable"));
    }
    let selected = &request.messages[first..=last];
    let numbers = if prompt
        .last
        .checked_sub(prompt.first)
        .is_some_and(|span| span.checked_add(1) == Some(selected.len()))
    {
        message_numbers(selected, prompt.first)
    } else {
        String::new()
    };
    let mut control = format!(
        "SPAN MEMORY BRANCH (host control, not a source event or user request). Write span memory; do not continue the workspace task.\nSummarize messages {}-{} of the chat, the ones after the memory that are not summarized yet; earlier text is background only. Cite messages by number, never by a position or an id.\n{}",
        prompt.first,
        prompt.last,
        delivery.instruction()
    );
    if !numbers.is_empty() {
        control.push('\n');
        control.push_str(&numbers);
    }
    control.push_str("\n\n");
    control.push_str(&summary_instructions(prompt));
    let return_control = format!(
        "HOST SUMMARY RETURN CONTROL (not a user request). Return the summary of messages {}-{} now. {}",
        prompt.first,
        prompt.last,
        delivery.instruction()
    );
    // The return control is host-generated, not a typed request: a Generated
    // user message keeps the captured open tool loop open, so providers that
    // replay reasoning per loop send the same prefix as the main request.
    for (role, origin, content) in [
        (Role::System, None, control),
        (Role::User, Some(MessageOrigin::Generated), return_control),
    ] {
        request.messages.push(Message {
            id: String::new(),
            session_id: session_id.to_owned(),
            role,
            origin,
            content: bubblepaw_core::text_blocks(content),
            tool_calls: Vec::new(),
            tool_call_id: None,
            provider_state: None,
            is_error: false,
            created_at: String::new(),
            ..Default::default()
        });
    }
    // The summary target is prose guidance, not a hard combined thinking/text
    // ceiling. Preserve the main allowance unless the summary role sets one.
    let (roles, _) = models.current_models();
    request.max_output_tokens = roles
        .summary
        .max_output_tokens
        .or(request.max_output_tokens);
    request.session_id.clear();
    request.history = Default::default();
    let admission::ForkSize {
        input_bytes,
        tokens,
        output_reserve,
        window,
    } = admission::admit_fork(models, fork, session_id, &request)?;
    if let Some(trace) = &models.trace {
        trace.runtime_info(json!({
                "event":"episode_summary_input", "mode":"fork", "session_id":session_id,
                "model":request.model,"dispatched":fork.dispatched,"input_bytes":input_bytes,
                "estimated_input_tokens":tokens,"output_reserve_tokens":output_reserve,
                "context_window":window,"context_window_known":window.is_some(),"source_first":fork.first_message_id,"source_last":fork.last_message_id,
            }));
    }
    let model = request
        .model
        .split_once('/')
        .map(|(_, model)| model)
        .unwrap_or(&request.model)
        .to_owned();
    let cold = models
        .context_route
        .fork_cold(session_id, &fork.request)
        .into_iter()
        .filter(|index| *index < fork_point)
        .collect::<Vec<_>>();
    // The summary control stays as measured: system plus return control after
    // the parent prefix, with the parent's cold and previous-tail breakpoints.
    let (response, usage) = dispatch_fork(
        models,
        fork,
        session_id,
        ForkCall {
            delivery,
            request,
            fork_point,
            cold: &cold,
            task: None,
            lineage: "summary_fork",
            kind: "summary_fork",
            model: &model,
            attempt,
            require_list: !prompt.users.trim().is_empty() && prompt.users.trim() != "(none)",
        },
        &|text| summary_output_reason("summary_fork", text).is_none(),
    )
    .await?;
    let reasoning = ProviderRegistry::reply_reasoning(&response);
    let response = ChatResult {
        text: response.text,
        model,
        usage,
        reasoning,
    };
    models.validate_summary_output_at(
        "summary_fork",
        session_id,
        &response,
        &response.text,
        attempt,
    )?;
    let (title, _) = summary_parts(&response.text, None);
    Ok(SummaryResult {
        title,
        summary: response.text,
        model: response.model,
        usage: response.usage,
        reasoning: response.reasoning,
    })
}

/// The tool result a fork's model gets when it calls a tool anyway.
pub(super) const TOOL_REFUSAL: &str =
    "No tools in this task, and nothing was saved. Answer with the complete text.";

pub(super) struct ForkCall<'a> {
    pub delivery: ForkDelivery,
    /// The parent's request cut or extended to `fork_point`, plus any side
    /// messages after it.
    pub request: ModelRequest,
    pub fork_point: usize,
    pub cold: &'a [usize],
    /// Appended as a tail reminder before the first dispatch.
    pub task: Option<Reminder>,
    /// The context lineage the fork is recorded under.
    pub lineage: &'a str,
    /// The call kind for traces and output failures.
    pub kind: &'a str,
    pub model: &'a str,
    pub attempt: usize,
    /// Whether the span contains typed user text, so the reply needs the list.
    pub require_list: bool,
}

/// Send a fork of the parent prefix. The fork keeps the parent's tools so the
/// prefix stays byte-identical; a tool call is answered with an error result that
/// asks for plain text and retried once, and a second tool call fails as
/// `tool_call_returned`. A missing text answer, or a summary missing the list
/// when the user typed in the span, has one recovery retry.
/// Usage covers every attempt; each attempt is measured against the prompt cache.
pub(super) async fn dispatch_fork(
    models: &HttpEpisodeModels,
    fork: &EpisodeFork,
    session: &str,
    call: ForkCall<'_>,
    valid: &(dyn Fn(&str) -> bool + Sync),
) -> Result<(ModelResponse, Usage)> {
    let ForkCall {
        delivery,
        mut request,
        fork_point,
        cold,
        mut task,
        lineage,
        kind,
        model,
        attempt,
        require_list,
    } = call;
    let mut usage = Usage::default();
    let mut tool_retry_used = false;
    let mut empty_retry_used = false;
    let mut missing_list_first: Option<ModelResponse> = None;
    loop {
        let sent =
            models
                .context_route
                .fork(request, session, fork_point, lineage, cold, task.take());
        // Summary forks use RequestKind::SummaryFork, so they never declare or
        // cause a main-loop break.
        let cache_pending = models.trace.as_ref().and_then(|_| {
            let shape = fork.provider.wire_shape(&sent)?;
            let id = uuid::Uuid::new_v4().to_string();
            let cache = models.context_route.cache();
            cache.start(
                &id,
                session,
                RequestKind::SummaryFork,
                shape,
                request_components(&sent),
            );
            Some((cache, id))
        });
        request = sent.clone();
        let started = Instant::now();
        let response = match fork.provider.branch(&sent.model) {
            Some(branch) => branch.generate_branch(sent, CancellationToken::new()).await,
            None => Err(anyhow!("Provider does not support isolated summary forks")),
        };
        let observed_usage = response
            .as_ref()
            .ok()
            .and_then(|response| response.usage.clone())
            .or_else(|| {
                response
                    .as_ref()
                    .err()
                    .and_then(bubblepaw_core::ProviderError::of)
                    .and_then(|error| error.usage.clone())
            });
        let this = observed_usage.clone().unwrap_or_default();
        usage.add(&this);
        let selected_route = response
            .as_ref()
            .ok()
            .and_then(ModelResponse::selected_route);
        // Without usage there is nothing to attribute, so the pending entry is dropped.
        let cache_outcome = cache_pending.and_then(|(cache, id)| match &observed_usage {
            Some(usage) => cache.finish(&id, Some(usage), selected_route, true),
            None => {
                cache.abandon(&id);
                None
            }
        });
        models.context_route.finish(
            session,
            lineage,
            selected_route
                .and_then(|route| route.split_once('/'))
                .map_or("", |(provider, _)| provider),
            &request.model,
            observed_usage.as_ref(),
            response
                .as_ref()
                .ok()
                .and_then(bubblepaw_core::RequestLogRow::reported_breakpoints),
        );
        let mut response = response;
        let delivered = response
            .as_mut()
            .is_ok_and(|response| delivery.extract(response));
        let accepted = delivered
            && response.as_ref().is_ok_and(|response| {
                response.tool_calls.is_empty()
                    && valid(&response.text)
                    && (empty_retry_used
                        || !require_list
                        || response.text.contains("=== STILL APPLIES ==="))
            });
        trace_call(
            models.trace.as_ref(),
            kind,
            model,
            &this,
            started,
            if accepted { "ok" } else { "error" },
            cache_outcome.as_ref().map(|outcome| outcome.metrics()),
        );
        let response = response.map_err(|error| with_episode_usage(error, usage.clone()))?;
        if delivered && let Some(first) = missing_list_first.take() {
            if response.text.trim().is_empty() {
                return Ok((first, usage));
            }
            return Ok((response, usage));
        } else if delivered {
            if response.text.trim().is_empty() {
                if empty_retry_used {
                    return Ok((response, usage));
                }
                empty_retry_used = true;
                request
                    .messages
                    .push(super::chat_requests::empty_summary_retry(session));
            } else if require_list
                && !response.text.contains("=== STILL APPLIES ===")
                && !empty_retry_used
            {
                empty_retry_used = true;
                request.messages.push(assistant_reply(session, &response));
                request
                    .messages
                    .push(super::chat_requests::missing_list_retry(session));
                missing_list_first = Some(response);
            } else {
                return Ok((response, usage));
            }
        } else if tool_retry_used {
            return Err(models.output_failure(
                kind,
                session,
                model,
                ("tool_call_returned", None),
                attempt,
                usage,
            ));
        } else {
            tool_retry_used = true;
            refuse_tool_calls(&mut request, session, response);
        }
        admission::admit_fork(models, fork, session, &request)
            .map_err(|error| with_episode_usage(error, usage.clone()))?;
    }
}

fn assistant_reply(session: &str, response: &ModelResponse) -> Message {
    Message {
        id: String::new(),
        session_id: session.to_owned(),
        role: Role::Assistant,
        origin: None,
        content: bubblepaw_core::reply_blocks(&response.thinking, &response.text),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: response.provider_state.clone(),
        is_error: false,
        created_at: String::new(),
        ..Default::default()
    }
}

/// Answer every tool call with an error result, keeping the side transcript
/// valid for the retry.
fn refuse_tool_calls(request: &mut ModelRequest, session: &str, response: ModelResponse) {
    let message = |role, content: String| Message {
        id: String::new(),
        session_id: session.to_owned(),
        role,
        origin: None,
        content: bubblepaw_core::text_blocks(content),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: String::new(),
        ..Default::default()
    };
    request.messages.push(Message {
        content: bubblepaw_core::reply_blocks(&response.thinking, &response.text),
        tool_calls: response.tool_calls.clone(),
        provider_state: response.provider_state,
        ..message(Role::Assistant, String::new())
    });
    for call in response.tool_calls {
        request.messages.push(Message {
            tool_call_id: Some(call.id),
            is_error: true,
            details: None,
            ..message(Role::Tool, TOOL_REFUSAL.into())
        });
    }
}
pub(super) fn summary_instructions(input: &SummaryInput) -> String {
    crate::lcm::render_summary_prompt(input)
}
