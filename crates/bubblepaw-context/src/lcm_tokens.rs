//! Canonical token counting, bounded excerpt projection, and message memoization.
use bubblepaw_core::{ContextBlock, Message, Role};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use tiktoken_rs::CoreBPE;

/// Fixed token figure for one image attachment sent to an image-capable model
/// when the provider has no estimate of its own.
pub const IMAGE_ATTACHMENT_TOKENS: usize = 6_000;

pub fn token_encoder() -> &'static CoreBPE {
    tiktoken_rs::bpe_for_tokenizer(tiktoken_rs::tokenizer::Tokenizer::O200kBase)
        .expect("Bundled O200k tokenizer")
}

/// Deterministic projection budget; original messages and provider reasoning are untouched.
pub fn text_tokens(text: &str) -> usize {
    token_encoder().encode_ordinary(text).len()
}

pub fn token_excerpt(text: &str, budget: usize) -> String {
    let encoder = token_encoder();
    let tokens = encoder.encode_ordinary(text);
    if tokens.len() <= budget {
        return text.into();
    }
    if budget == 0 {
        return String::new();
    }
    let marker = "\n[excerpt clipped; retrieve original by message/call ID]\n";
    let marker_tokens = text_tokens(marker);
    let available = budget.saturating_sub(marker_tokens);
    let mut head = tokens[..if budget <= marker_tokens {
        budget
    } else {
        available.div_ceil(2)
    }]
        .to_vec();
    let head = loop {
        if let Ok(text) = encoder.decode(&head) {
            break text;
        }
        head.pop();
    };
    if budget <= marker_tokens {
        return head;
    }
    let mut tail = tokens[tokens.len() - available / 2..].to_vec();
    let tail = loop {
        if let Ok(text) = encoder.decode(&tail) {
            break text;
        }
        tail.remove(0);
    };
    let mut projected = format!("{head}{marker}{tail}");
    // Token joins can change segmentation. Preserve the strict configured content budget.
    while text_tokens(&projected) > budget {
        projected.pop();
    }
    projected
}

/// Estimate one canonical message using the runner's ordinary serving estimator.
pub fn canonical_message_tokens(message: &Message) -> usize {
    if message.role == Role::System {
        return canonical_message_tokens(&bubblepaw_core::ContextState::harness_user_message(
            message,
        ));
    }
    let body = if let Some(state) = &message.provider_state
        && state["adapter"] == "responses"
        && state["items"].is_array()
    {
        let mut items = json!(
            bubblepaw_ai::adapter::replay_state::hydrate(
                state,
                &message.text(),
                &message.tool_calls
            )
            .unwrap_or_else(|_| state["items"].as_array().unwrap().clone())
        );
        for item in items.as_array_mut().unwrap() {
            if let Some(object) = item.as_object_mut() {
                object.remove("encrypted_content");
            }
        }
        items.to_string()
    } else {
        json!({"role":message.role,"content":message.text(),"tool_calls":message.tool_calls,"tool_call_id":message.tool_call_id}).to_string()
    };
    text_tokens(&body) + 4
}

#[derive(Default)]
pub(crate) struct TokenCache {
    pub(crate) counts: HashMap<[u8; 32], usize>,
    order: VecDeque<[u8; 32]>,
    pub(crate) computations: usize,
}

impl TokenCache {
    pub(crate) fn insert(&mut self, key: [u8; 32], count: usize) {
        const CAPACITY: usize = 65_536;
        if self.counts.insert(key, count).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.counts.remove(&oldest);
            }
        }
    }
}

fn hash_text(hasher: &mut Sha256, text: &str) {
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
}

fn hash_value(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update([0]),
        Value::Bool(value) => hasher.update([1, u8::from(*value)]),
        Value::Number(value) => {
            hasher.update([2]);
            hash_text(hasher, &value.to_string());
        }
        Value::String(value) => {
            hasher.update([3]);
            hash_text(hasher, value);
        }
        Value::Array(values) => {
            hasher.update([4]);
            hasher.update((values.len() as u64).to_le_bytes());
            for value in values {
                hash_value(hasher, value);
            }
        }
        Value::Object(values) => {
            hasher.update([5]);
            hasher.update((values.len() as u64).to_le_bytes());
            for (name, value) in values {
                hash_text(hasher, name);
                hash_value(hasher, value);
            }
        }
    }
}

pub(crate) fn message_fingerprint(message: &Message) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([match message.role {
        Role::System => 0,
        Role::User => 1,
        Role::Assistant => 2,
        Role::Tool => 3,
    }]);
    hash_text(&mut hasher, &message.text());
    hasher.update((message.tool_calls.len() as u64).to_le_bytes());
    for call in &message.tool_calls {
        hash_text(&mut hasher, &call.id);
        hash_text(&mut hasher, &call.name);
        hash_value(&mut hasher, &call.arguments);
    }
    hasher.update([u8::from(message.tool_call_id.is_some())]);
    if let Some(id) = &message.tool_call_id {
        hash_text(&mut hasher, id);
    }
    hasher.update([u8::from(message.provider_state.is_some())]);
    if let Some(state) = &message.provider_state {
        hash_value(&mut hasher, state);
    }
    hasher.finalize().into()
}

/// Source cadence includes readable reasoning produced by native models,
/// even when a later serving policy no longer replays that older state.
pub(crate) fn source_reasoning_tokens(tokenizer: &CoreBPE, message: &Message) -> usize {
    let Some(state) = &message.provider_state else {
        return 0;
    };
    let count_text = |text: &str| tokenizer.encode_ordinary(text).len();
    let or_thinking = |blob: usize, thinking: &str| {
        if blob == 0 && !thinking.is_empty() {
            count_text(thinking)
        } else {
            blob
        }
    };
    let thinking = message.thinking();
    if state["adapter"] == "anthropic-messages" {
        let blob = readable_thinking_tokens(tokenizer, &state["content"], true);
        return or_thinking(blob, &thinking);
    }
    if state["adapter"] != "chat-completions"
        && !(state.get("adapter").is_none()
            && state.as_object().is_some_and(|fields| {
                fields.len() == 1 && fields.contains_key("reasoning_content")
            }))
    {
        return 0;
    }
    let add_fields = |fields: &Value| {
        let plain = ["reasoning_content", "reasoning"]
            .iter()
            .filter_map(|key| fields[*key].as_str())
            .map(&count_text)
            .sum::<usize>();
        let details = fields["reasoning_details"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|detail| [detail["text"].as_str(), detail["summary"].as_str()])
            .flatten()
            .map(&count_text)
            .sum::<usize>();
        plain.saturating_add(details)
    };
    let blob = if let Some(rounds) = state["rounds"]
        .as_array()
        .filter(|rounds| !rounds.is_empty())
    {
        rounds
            .iter()
            .map(|round| add_fields(&round["message_fields"]))
            .sum()
    } else {
        add_fields(state.get("message_fields").unwrap_or(state))
    };
    or_thinking(blob, &thinking)
}

pub(crate) fn readable_thinking_tokens(
    tokenizer: &CoreBPE,
    blocks: &Value,
    include_withheld: bool,
) -> usize {
    blocks
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "thinking")
        .filter(|block| include_withheld || block["unsigned_cut"] != true)
        .filter_map(|block| block["thinking"].as_str())
        .map(|text| tokenizer.encode_ordinary(text).len())
        .sum()
}

/// Partition one shared summary message at its original content boundaries.
pub(crate) fn partition_span_blocks(
    tokenizer: &CoreBPE,
    message: &Message,
    heading_bytes: usize,
    spans: Vec<(usize, ContextBlock)>,
) -> Vec<ContextBlock> {
    let sent = (message.role == Role::System)
        .then(|| bubblepaw_core::ContextState::harness_user_message(message));
    let wrapper_bytes = sent.as_ref().map_or(0, |sent| {
        json!(&sent.text()[..sent.text().len() - message.text().len() - "\n</harness>".len()])
            .to_string()
            .len()
            - 2
    });
    let wire = sent.as_ref().unwrap_or(message);
    let text = message.text();
    let body = json!({
        "role": wire.role,
        "content": wire.text(),
        "tool_calls": wire.tool_calls,
        "tool_call_id": wire.tool_call_id
    })
    .to_string();
    let content_start =
        body.find("\"content\":").expect("canonical content field") + "\"content\":".len() + 1;
    let encoded = tokenizer.encode_ordinary(&body);
    let total = encoded.len();
    let mut byte_offset = 0;
    let starts = tokenizer
        ._decode_native_and_split(encoded)
        .map(|token| {
            let start = byte_offset;
            byte_offset += token.len();
            start
        })
        .collect::<Vec<_>>();
    let mut previous = 0;
    let mut previous_content = 0;
    let mut escaped_bytes = wrapper_bytes;
    let span_count = spans.len();
    spans
        .into_iter()
        .enumerate()
        .map(|(index, (end, mut block))| {
            let end = heading_bytes + end;
            let escaped = json!(&text[previous_content..end]).to_string();
            escaped_bytes += escaped.len() - 2;
            previous_content = end;
            let through = if index + 1 == span_count {
                total
            } else {
                starts.partition_point(|start| *start < content_start + escaped_bytes)
            };
            block.tokens = (through - previous + usize::from(index == 0) * 4) as u64;
            previous = through;
            block
        })
        .collect()
}

#[cfg(test)]
#[path = "lcm_token_tests.rs"]
mod tests;
