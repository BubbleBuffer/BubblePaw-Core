use anyhow::{Result, ensure};
use bubblepaw_core::Message;
use serde_json::{Value, json};

const MAX_BYTES: usize = 60 * 1024;
// Leave room for the JS execution receipt inside its default 10,000-token reply.
const MAX_TOKENS: usize = 9_000;

pub(super) fn fits(value: &Value) -> Result<bool> {
    let encoded = serde_json::to_string(value)?;
    Ok(encoded.len() <= MAX_BYTES
        && tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&encoded)
            .len()
            <= MAX_TOKENS)
}

fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// One message as `history_read` returns it: the text from character `offset`, at
/// most `preview` characters and as much as the output limit leaves room for.
pub(super) fn bounded_record(
    message: &Message,
    index: usize,
    next: Option<usize>,
    offset: usize,
    preview: Option<usize>,
) -> Result<Value> {
    let full = message.text();
    let total = full.chars().count();
    ensure!(
        offset <= total,
        "offset {offset} is beyond message length {total}"
    );
    let start = full
        .char_indices()
        .nth(offset)
        .map_or(full.len(), |(byte, _)| byte);
    let tail = &full[start..];
    let remaining = total - offset;
    let preview = preview.unwrap_or(usize::MAX).min(remaining).min(MAX_BYTES);
    let text = clip_chars(tail, preview);
    let cut = remaining > preview;
    let mut record = json!({"index":index,"message_id":message.id,"role":message.role,"text":text,"truncated":cut,"tool_calls":message.tool_calls,"tool_call_id":message.tool_call_id});
    if cut {
        record["next_offset"] = json!(offset + preview);
    }
    if fits(&json!({"messages":[record],"next":next}))? {
        return Ok(record);
    }
    // Text is a documented preview; tool calls and their result links remain exact.
    record["text"] = json!("");
    record["truncated"] = json!(true);
    // Counts towards the limit; the real value below is never longer.
    record["next_offset"] = json!(total);
    ensure!(
        fits(&json!({"messages":[record],"next":next}))?,
        "message {index} tool calls or result link exceed the history output limit (60 KiB / 9,000 tokens)"
    );
    let mut low = 0;
    let mut high = preview;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        record["text"] = json!(clip_chars(tail, mid));
        if fits(&json!({"messages":[record],"next":next}))? {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    record["text"] = json!(clip_chars(tail, low));
    record["next_offset"] = json!(offset + low);
    Ok(record)
}
