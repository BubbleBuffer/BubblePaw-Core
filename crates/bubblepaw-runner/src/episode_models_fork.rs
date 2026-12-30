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
    let end = request
        .messages
        .iter()
        .position(|message| message.id == fork.end_message_id);
    let (Some(first), Some(last), Some(end)) = (first, last, end) else {
        return Err(unavailable("source_range_missing"));
    };
    if first > last || last > end {
        return Err(unavailable("source_range_invalid"));
    }
    // Never let a concurrent main continuation leak into the fork past its end,
    // even when a caller supplies a later capture.
    request.messages.truncate(end + 1);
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
    // One host-generated user message: not a typed request, so it keeps the
    // captured open tool loop open (providers that replay reasoning per loop send
    // the same prefix as the main request), and it goes out unwrapped.
    request.messages.push(Message {
        id: String::new(),
        session_id: session_id.to_owned(),
        role: Role::User,
        origin: Some(MessageOrigin::Generated),
        content: bubblepaw_core::text_blocks(summary_instructions(prompt, Some(&numbers))),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: String::new(),
        ..Default::default()
    });
    // The summary target is prose guidance, not a hard combined thinking/text
    // ceiling. Preserve the main allowance unless the summary role sets one.
    let (roles, _) = models.current_models();
    request.max_output_tokens = roles
        .summary
        .max_output_tokens
        .or(request.max_output_tokens);
    request.session_id.clear();
    request.history = Default::default();
    // Twice the targets the request states, because reasoning comes on top.
    let room_needed = (end > last || prompt.notes).then(|| {
        let archive = if prompt.leaving.trim().is_empty() {
            0
        } else {
            prompt.archive_tokens
        };
        let notes = if prompt.notes { prompt.list_tokens } else { 0 };
        2 * (prompt.episode_tokens + prompt.list_tokens + archive + notes)
    });
    let admission::ForkSize {
        input_bytes,
        tokens,
        output_reserve,
        window,
    } = admission::admit_fork(models, fork, session_id, &mut request, room_needed)?;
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
    // The summary request follows the parent prefix, with the parent's cold and
    // previous-tail breakpoints.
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
            room_needed,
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
    /// As for `admission::admit_fork`, which checks every retry again.
    pub room_needed: Option<usize>,
}

/// Send a fork of the parent prefix. The fork keeps the parent's tools so the
/// prefix stays byte-identical; a tool call is answered with an error result that
/// asks for plain text and retried once, and a second tool call fails as
/// `tool_call_returned`. A missing text answer has one recovery retry. Text
/// without a report (`report_start`, and the list after it when the user typed in the
/// span) fails as `no_report`; text before the report is dropped.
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
        room_needed,
    } = call;
    let mut usage = Usage::default();
    let mut tool_retry_used = false;
    let mut empty_retry_used = false;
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
        // An empty answer is left to the retry and the `empty_output` check.
        let reported = response.as_mut().is_ok_and(|response| {
            if !delivered || response.text.trim().is_empty() {
                return true;
            }
            let Some(at) = report_start(&response.text) else {
                return false;
            };
            response.text.drain(..at);
            !require_list || response.text.contains("=== STILL APPLIES ===")
        });
        let accepted = delivered
            && reported
            && response
                .as_ref()
                .is_ok_and(|response| response.tool_calls.is_empty() && valid(&response.text));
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
        if delivered {
            if !reported {
                return Err(models.output_failure(
                    kind,
                    session,
                    model,
                    ("no_report", None),
                    attempt,
                    usage,
                ));
            }
            if !response.text.trim().is_empty() || empty_retry_used {
                return Ok((response, usage));
            }
            empty_retry_used = true;
            request
                .messages
                .push(super::chat_requests::empty_summary_retry(session));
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
        admission::admit_fork(models, fork, session, &mut request, room_needed)
            .map_err(|error| with_episode_usage(error, usage.clone()))?;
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
/// Where the report begins: at the first line that starts with `# `.
pub(super) fn report_start(text: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("# ") {
            return Some(at);
        }
        at += line.len();
    }
    None
}

pub(super) fn summary_instructions(input: &SummaryInput, chat_numbers: Option<&str>) -> String {
    crate::lcm::render_summary_prompt(input, chat_numbers)
}
