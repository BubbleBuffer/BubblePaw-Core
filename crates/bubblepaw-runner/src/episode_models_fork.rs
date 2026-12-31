//! Forks of the running chat: the report on a span and the note on the open
//! work. Provider decorators do not rebuild the request.
use super::*;
use bubblepaw_context::lcm_archive::strip_fence;
use bubblepaw_core::{ModelResponse, request_components};
#[path = "episode_models_admission.rs"]
mod admission;

/// What one fork request asks.
struct Task<'a> {
    /// The call kind for traces and output failures.
    kind: &'a str,
    text: String,
    /// As for `admission::admit_fork`.
    room_needed: Option<usize>,
    /// A reply that calls a tool is refused and the model asked once more.
    retry_tool_call: bool,
}

/// The tool result a fork's model gets when it calls a tool anyway.
const TOOL_REFUSAL: &str =
    "No tools in this task, and nothing was saved. Answer with the complete text.";

/// One attempt at the report, from a fork cut at the span end.
pub(super) async fn summarize_fork_attempt(
    models: &HttpEpisodeModels,
    prompt: &SummaryInput,
    fork: &EpisodeFork,
    route: &str,
    attempt: usize,
) -> Result<SummaryResult> {
    let kind = "summary_fork";
    let task = Task {
        kind,
        text: crate::lcm::render_report_prompt(prompt),
        room_needed: None,
        retry_tool_call: true,
    };
    let (response, model, usage) = send_fork(models, &prompt.session_id, fork, route, task).await?;
    let reasoning = ProviderRegistry::reply_reasoning(&response);
    let text = fork_report(&response.text).to_owned();
    let reason = if !response.tool_calls.is_empty() {
        Some("tool_call_returned")
    } else if !text.is_empty() && !text.starts_with("# ") {
        Some("no_report")
    } else {
        summary_output_reason(kind, &text)
    };
    if let Some(reason) = reason {
        return Err(models.output_failure(
            kind,
            &prompt.session_id,
            &model,
            (reason, reasoning.as_deref()),
            attempt,
            usage,
        ));
    }
    let (title, _) = summary_parts(&text, None);
    Ok(SummaryResult {
        title,
        summary: text,
        model,
        usage,
        reasoning,
    })
}

/// The note on the open work, from a fork at the end of the chat. One request on
/// the first route: the summary stands without it.
pub(super) async fn note_fork_attempt(
    models: &HttpEpisodeModels,
    prompt: &SummaryInput,
    fork: &EpisodeFork,
) -> Result<(String, Usage)> {
    let kind = "summary_note";
    let route = fork
        .provider
        .branch(&fork.request.model)
        .and_then(|branch| branch.routes(&fork.request.model).into_iter().next())
        .unwrap_or_else(|| fork.request.model.clone());
    let task = Task {
        kind,
        text: crate::lcm::render_note_prompt(prompt),
        // Twice the target the request states, because reasoning comes on top.
        room_needed: Some(2 * prompt.list_tokens),
        retry_tool_call: false,
    };
    let (response, model, usage) =
        send_fork(models, &prompt.session_id, fork, &route, task).await?;
    let reasoning = ProviderRegistry::reply_reasoning(&response);
    let reason = if !response.tool_calls.is_empty() {
        Some("tool_call_returned")
    } else {
        summary_output_reason(kind, &response.text)
    };
    if let Some(reason) = reason {
        return Err(models.output_failure(
            kind,
            &prompt.session_id,
            &model,
            (reason, reasoning.as_deref()),
            1,
            usage,
        ));
    }
    Ok((response.text.trim().to_owned(), usage))
}

/// Send the parent prefix up to the fork's end message with the task after it.
/// The fork keeps the parent's tools so the prefix stays byte-identical. Where the
/// task allows it, a tool call gets an error result and one more request. Each
/// request is measured against the prompt cache. Returns the last reply, its model
/// and the usage of every request.
async fn send_fork(
    models: &HttpEpisodeModels,
    session_id: &str,
    fork: &EpisodeFork,
    route: &str,
    task: Task<'_>,
) -> Result<(ModelResponse, String, Usage)> {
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
    // One host-generated user message: not a typed request, so it keeps the
    // captured open tool loop open (providers that replay reasoning per loop send
    // the same prefix as the main request), and it goes out unwrapped.
    request.messages.push(Message {
        id: String::new(),
        session_id: session_id.to_owned(),
        role: Role::User,
        origin: Some(MessageOrigin::Generated),
        content: bubblepaw_core::text_blocks(task.text),
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: String::new(),
        ..Default::default()
    });
    // The stated target is prose guidance, not a hard combined thinking/text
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
    } = admission::admit_fork(models, fork, session_id, &mut request, task.room_needed)?;
    if let Some(trace) = &models.trace {
        trace.runtime_info(json!({
                "event":"episode_summary_input", "mode":"fork", "kind":task.kind, "session_id":session_id,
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
    // The request follows the parent prefix, with the parent's cold and
    // previous-tail breakpoints.
    let mut sent =
        models
            .context_route
            .fork(request, session_id, fork_point, "summary_fork", &cold, None);
    let mut usage = Usage::default();
    let mut retry = task.retry_tool_call;
    loop {
        // Summary forks use RequestKind::SummaryFork, so they never declare or
        // cause a main-loop break.
        let cache_pending = models.trace.as_ref().and_then(|_| {
            let shape = fork.provider.wire_shape(&sent)?;
            let id = uuid::Uuid::new_v4().to_string();
            let cache = models.context_route.cache();
            cache.start(
                &id,
                session_id,
                RequestKind::SummaryFork,
                shape,
                request_components(&sent),
            );
            Some((cache, id))
        });
        let sent_model = sent.model.clone();
        let again = retry.then(|| sent.clone());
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
            session_id,
            "summary_fork",
            selected_route
                .and_then(|route| route.split_once('/'))
                .map_or("", |(provider, _)| provider),
            &sent_model,
            observed_usage.as_ref(),
            response
                .as_ref()
                .ok()
                .and_then(bubblepaw_core::RequestLogRow::reported_breakpoints),
        );
        let answered = response
            .as_ref()
            .is_ok_and(|response| response.tool_calls.is_empty());
        trace_call(
            models.trace.as_ref(),
            task.kind,
            &model,
            &this,
            started,
            if answered { "ok" } else { "error" },
            cache_outcome.as_ref().map(|outcome| outcome.metrics()),
        );
        let response = response.map_err(|error| with_episode_usage(error, usage.clone()))?;
        let Some(mut next) = again.filter(|_| !response.tool_calls.is_empty()) else {
            return Ok((response, model, usage));
        };
        retry = false;
        refuse_tool_calls(&mut next, session_id, response);
        admission::admit_fork(models, fork, session_id, &mut next, task.room_needed)
            .map_err(|error| with_episode_usage(error, usage.clone()))?;
        sent = models
            .context_route
            .fork(next, session_id, fork_point, "summary_fork", &cold, None);
    }
}

/// Answer every tool call with an error result, so the side transcript stays valid
/// for the next request. Nothing is run.
fn refuse_tool_calls(request: &mut ModelRequest, session: &str, response: ModelResponse) {
    let message = |role, content: Vec<_>| Message {
        id: String::new(),
        session_id: session.to_owned(),
        role,
        origin: None,
        content,
        tool_calls: Vec::new(),
        tool_call_id: None,
        provider_state: None,
        is_error: false,
        created_at: String::new(),
        ..Default::default()
    };
    request.messages.push(Message {
        tool_calls: response.tool_calls.clone(),
        provider_state: response.provider_state,
        ..message(
            Role::Assistant,
            bubblepaw_core::reply_blocks(&response.thinking, &response.text),
        )
    });
    for call in response.tool_calls {
        request.messages.push(Message {
            tool_call_id: Some(call.id),
            is_error: true,
            ..message(
                Role::Tool,
                bubblepaw_core::text_blocks(TOOL_REFUSAL.to_owned()),
            )
        });
    }
}

/// The report in a report fork's reply: from its first `# ` line, so a short
/// lead-in is never stored, and without a code fence around it. A reply with no
/// such line is returned whole.
fn fork_report(reply: &str) -> &str {
    let whole = strip_fence(reply);
    let Some(at) = report_start(whole) else {
        return whole;
    };
    // A fence opened on the line above the heading goes with the lead-in.
    let above = whole[..at].trim_end().rfind('\n').map_or(0, |end| end + 1);
    let unfenced = strip_fence(&whole[above..]);
    if unfenced.starts_with("# ") {
        unfenced
    } else {
        &whole[at..]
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
