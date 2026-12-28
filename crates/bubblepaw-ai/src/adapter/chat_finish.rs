//! What the end marker (`finish_reason`) of a chat completion says about the
//! reply: whether it may be used, and which failure it is when it may not.
use crate::ProviderErrorKind;
use serde_json::Value;

/// The failure of a reply that its end marker makes unusable; none of its tool
/// calls may run. `None` when the reply can be read.
///
/// An unknown marker is accepted on a text reply, because some providers send
/// their own word for `stop`. With tool calls, or without any text, the reply
/// counts as broken off.
///
/// `repetition` with tool calls is a reply the provider stopped because it kept
/// repeating itself. The same request ends the same way again, so the calls go to
/// the model: one cut off in its arguments does not run and says so.
pub(super) fn rejected(payload: &Value) -> Option<(ProviderErrorKind, String)> {
    if !payload["error"].is_null() {
        return None;
    }
    let choice = &payload["choices"][0];
    let message = &choice["message"];
    let has_calls = message["tool_calls"]
        .as_array()
        .is_some_and(|calls| !calls.is_empty());
    let has_text = message["content"]
        .as_str()
        .is_some_and(|text| !text.is_empty());
    let marker = choice["finish_reason"].as_str();
    let broken_off = match marker {
        Some("error") => {
            let native = code(&choice["native_finish_reason"])
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            return Some((
                ProviderErrorKind::Fatal,
                format!("Chat completions response ended with error{native}"),
            ));
        }
        Some("content_filter") if has_calls => {
            return Some((
                ProviderErrorKind::Fatal,
                "Chat completions tool calls ended with finish_reason content_filter".into(),
            ));
        }
        Some("stop" | "tool_calls" | "function_call" | "length" | "content_filter") => false,
        Some("repetition") if has_calls => false,
        Some("insufficient_system_resource" | "aborted") => true,
        Some(_) => has_calls || !has_text,
        None => has_calls,
    };
    broken_off.then(|| {
        let name = match marker {
            Some(_) => code(&choice["finish_reason"]).unwrap_or("unrecognized"),
            None => "missing",
        };
        (
            ProviderErrorKind::Transient,
            format!("Chat completions response was broken off (finish_reason {name})"),
        )
    })
}

/// Markers are protocol codes; arbitrary provider diagnostics or user content
/// must not reach the failure.
fn code(value: &Value) -> Option<&str> {
    value.as_str().filter(|reason| {
        !reason.is_empty()
            && reason.len() <= 128
            && reason
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    })
}
