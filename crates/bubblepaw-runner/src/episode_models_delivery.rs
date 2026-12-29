//! Fork-local return envelopes. These targets never enter the tool registry.
use super::*;
use bubblepaw_core::ModelResponse;

#[derive(Clone, Copy)]
pub(crate) struct ForkDelivery {
    target: &'static str,
    native: bool,
}

impl ForkDelivery {
    pub fn new(request: &ModelRequest, target: &'static str) -> Self {
        Self {
            target,
            native: request.tools.iter().any(|tool| tool.name == "call_tool"),
        }
    }

    pub fn instruction(self) -> String {
        "No tools run in this branch. Do not call any tool, not even submit_result, call_tool or js: answer with the summary itself, as plain text."
            .into()
    }

    /// Consume exactly one branch-local delivery call. Everything else stays a
    /// tool call and follows the ordinary refusal/retry path, without execution.
    pub fn extract(self, response: &mut ModelResponse) -> bool {
        if response.tool_calls.is_empty() {
            return true;
        }
        if !self.native || response.tool_calls.len() != 1 {
            return false;
        }
        let call = &response.tool_calls[0];
        let Some(envelope) = call.arguments.as_object() else {
            return false;
        };
        let Some(arguments) = envelope.get("arguments").and_then(Value::as_object) else {
            return false;
        };
        if call.name != "call_tool"
            || envelope.get("name").and_then(Value::as_str) != Some(self.target)
        {
            return false;
        }
        let Some(summary) = arguments.get("summary").and_then(Value::as_str) else {
            return false;
        };
        let mut text = summary.to_owned();
        let mut extra_parts = Vec::new();
        let has_marker =
            |value: &str| value.contains("=== STILL APPLIES ===") || value.contains("=== ARCHIVE");
        for (name, value) in arguments {
            if name != "summary"
                && let Some(value) = value.as_str()
                && has_marker(value)
            {
                extra_parts.push(value);
            }
        }
        for (name, value) in envelope {
            if !matches!(name.as_str(), "name" | "arguments")
                && let Some(value) = value.as_str()
                && has_marker(value)
            {
                extra_parts.push(value);
            }
        }
        extra_parts.sort_by_key(|part| !part.contains("=== ARCHIVE"));
        for part in extra_parts {
            text.push_str("\n\n");
            text.push_str(part);
        }
        response.text = text;
        response.tool_calls.clear();
        true
    }
}

/// Short numbered overview of the selected messages, for citations by number.
pub(crate) fn message_numbers(messages: &[Message], first: usize) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let mut lines = vec!["Numbers of these messages:".to_owned()];
    let mut index = 0;
    let mut number = first;
    while index < messages.len() {
        let message = &messages[index];
        if message.role == Role::Tool {
            let start = number;
            let mut end = number;
            let mut count = 1;
            while index + count < messages.len() && messages[index + count].role == Role::Tool {
                end += 1;
                count += 1;
            }
            lines.push(if count == 1 {
                format!("{start} result")
            } else {
                format!("{start}-{end} results")
            });
            index += count;
            number += count;
            continue;
        }
        let label = match message.role {
            Role::User if bubblepaw_core::is_typed_user(message) => "user".to_owned(),
            Role::User if message.origin == Some(MessageOrigin::ChildTask) => {
                "delegated task".to_owned()
            }
            Role::User | Role::System => "host note".to_owned(),
            Role::Assistant if message.tool_calls.is_empty() => "assistant".to_owned(),
            Role::Assistant => format!(
                "assistant: {}",
                message
                    .tool_calls
                    .iter()
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Role::Tool => unreachable!(),
        };
        lines.push(format!("{number} {label}"));
        index += 1;
        number += 1;
    }
    lines.join("\n")
}
