//! Span source rendering and bounded tool-evidence formatting.
#[cfg(test)]
use crate::lcm::LcmConfig;
use crate::{
    history_snapshot::HistorySnapshot,
    lcm_tokens::{text_tokens, token_excerpt},
};
use anyhow::Result;
use bubblepaw_core::{Message, MessageOrigin, Role, is_typed_user};

pub(crate) fn render_task_anchor(message: &Message) -> String {
    let label = if is_typed_user(message) {
        "Typed request"
    } else if message.origin == Some(MessageOrigin::ChildTask) {
        "ChildTask instruction (not a human statement)"
    } else {
        "Generated context (not a typed request)"
    };
    format!("[source {}: {label}]\n{}", message.id, message.text())
}

pub(crate) fn render_span_range(
    snapshot: &HistorySnapshot,
    start: usize,
    end: usize,
    budget: usize,
) -> Result<String> {
    let mut messages = Vec::new();
    snapshot.walk(start, end, |_, message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(render_span_with_budget(&messages, budget))
}

#[cfg(test)]
pub(super) fn render_span(messages: &[Message]) -> String {
    render_span_with_budget(messages, LcmConfig::default().tool_evidence_tokens)
}

pub(super) fn render_span_with_budget(messages: &[Message], budget: usize) -> String {
    let payloads: usize = messages
        .iter()
        .map(|m| usize::from(m.role == Role::Tool) + m.tool_calls.len())
        .sum();
    let mut left = budget;
    let mut remaining = payloads;
    let mut allocation = || {
        if remaining == 0 {
            return 0;
        }
        let share = left / remaining;
        left -= share;
        remaining -= 1;
        share
    };
    messages
        .iter()
        .map(|m| {
            let content = if m.role == Role::Tool {
                let status = if tool_result_failed(m) { "error" } else { "ok" };
                let evidence = if budget == 0 {
                    m.text().into_owned()
                } else {
                    tool_evidence(m, allocation())
                };
                format!(
                    "[tool output {}, {} chars, {status}]\n{evidence}",
                    m.tool_call_id.as_deref().unwrap_or(&m.id),
                    m.text().chars().count()
                )
            } else if m.role == Role::User {
                render_task_anchor(m)
            } else {
                m.text().into_owned()
            };
            let mut text = format!("[{} {:?}]\n{content}", m.id, m.role);
            for call in &m.tool_calls {
                let arguments = call.arguments.to_string();
                let excerpt = if budget == 0 {
                    arguments.clone()
                } else {
                    token_excerpt(&arguments, allocation())
                };
                text.push_str(&format!(
                    "\nTool call {} ({}) arguments ({} tokens):\n{}",
                    call.id,
                    call.name,
                    text_tokens(&arguments),
                    excerpt
                ));
            }
            if let Some(call) = &m.tool_call_id {
                text.push_str(&format!("\nTool call ID: {call}"));
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn tool_evidence(message: &Message, budget: usize) -> String {
    if text_tokens(&message.text()) <= budget {
        return message.text().into_owned();
    }
    let text = message.text();
    let result = text.split("\n[---]\n").next().unwrap_or_default();
    let mut facts = Vec::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(result) {
        structured_tool_facts(&value, "$", &mut facts);
    }
    let facts = facts.join("\n");
    let structured = token_excerpt(&facts, text_tokens(&facts).min(budget / 2));
    let excerpt = token_excerpt(
        &message.text(),
        budget.saturating_sub(text_tokens(&structured) + usize::from(!structured.is_empty())),
    );
    let evidence = if structured.is_empty() {
        excerpt
    } else {
        format!("{structured}\n{excerpt}")
    };
    token_excerpt(&evidence, budget)
}

fn structured_tool_facts(value: &serde_json::Value, path: &str, facts: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                let path = format!("{path}.{key}");
                if matches!(
                    key.as_str(),
                    "status"
                        | "exitCode"
                        | "exit_code"
                        | "is_error"
                        | "error"
                        | "last_error"
                        | "path"
                        | "handle"
                        | "truncated"
                        | "source"
                        | "call_id"
                        | "stderr"
                        | "diagnostics"
                        | "failures"
                ) && !value.is_null()
                {
                    facts.push(format!("{path}={value}"));
                } else if value.is_object() || value.is_array() {
                    structured_tool_facts(value, &path, facts);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                structured_tool_facts(value, &format!("{path}[{index}]"), facts);
            }
        }
        _ => {}
    }
}

pub(super) fn tool_result_failed(message: &Message) -> bool {
    if message.is_error {
        return true;
    }
    let text = message.text();
    let result = text.split("\n[---]\n").next().unwrap();
    serde_json::from_str(result)
        .map(|value| result_record_failed(&value))
        .unwrap_or(false)
}

fn result_record_failed(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(records) => records.iter().any(result_record_failed),
        serde_json::Value::Object(record) => {
            record.get("is_error").is_some_and(|flag| flag == true)
                || ["exitCode", "exit_code"].iter().any(|key| {
                    record
                        .get(*key)
                        .and_then(serde_json::Value::as_f64)
                        .is_some_and(|code| code != 0.0)
                })
                || ["error", "last_error"].iter().any(|key| {
                    record.get(*key).is_some_and(|error| match error {
                        serde_json::Value::Null => false,
                        serde_json::Value::Bool(flag) => *flag,
                        serde_json::Value::String(text) => !text.is_empty(),
                        _ => true,
                    })
                })
                || record
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|status| matches!(status, "failed" | "timed_out" | "cancelled"))
                || record.values().any(result_record_failed)
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "lcm_render_tests.rs"]
mod tests;
