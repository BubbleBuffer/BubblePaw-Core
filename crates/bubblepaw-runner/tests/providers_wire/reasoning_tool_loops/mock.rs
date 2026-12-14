use anyhow::{Result, ensure};
use bubblepaw_core::{Message, Role};
use serde_json::{Value, json};

pub(super) const TOOL_ROUNDS: usize = 3;

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    Messages,
    Responses,
    Chat,
}

impl Kind {
    pub(super) fn model(self) -> &'static str {
        match self {
            Self::Messages => "claude-haiku-5-5",
            Self::Responses => "gpt-6-luna",
            Self::Chat => "synthetic-chat-reasoner",
        }
    }

    pub(super) fn field(self) -> &'static str {
        match self {
            Self::Messages => "content",
            Self::Responses => "items",
            Self::Chat => "message_fields",
        }
    }

    pub(super) fn opaque(self, round: usize) -> Value {
        let signed = format!("round-{round} +/== 猫🐾\n\t\\\" ").repeat(320);
        match self {
            Self::Messages => json!([
                {"type":"thinking","thinking":format!("Plan {round}: π\n雪"),
                 "signature":signed,"future":{"keep":true,"signed_zero":-0.0}},
                {"type":"redacted_thinking","data":format!("redacted-{signed}"),
                 "future":[null,true,{"猫":"🐾"}]}
            ]),
            Self::Responses => json!([
                {"type":"reasoning","id":format!("rs-{round}"),"encrypted_content":signed,
                 "summary":[],"future":{"keep":true,"signed_zero":-0.0}}
            ]),
            Self::Chat => json!({"reasoning_content":signed}),
        }
    }

    pub(super) fn blocks(self, round: usize) -> Vec<Value> {
        let mut blocks = self.opaque(round).as_array().unwrap().clone();
        let text = visible(round);
        match self {
            Self::Messages => {
                blocks.push(json!({"type":"text","text":text}));
                if round < TOOL_ROUNDS {
                    blocks.push(json!({"type":"tool_use","id":call_id(round),"name":"echo","input":{"round":round}}));
                }
            }
            Self::Responses => {
                blocks.push(json!({"type":"message","id":format!("msg-{round}"),"role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":text,"annotations":[]}]}));
                if round < TOOL_ROUNDS {
                    blocks.push(json!({"type":"function_call","id":format!("fc-{round}"),"call_id":call_id(round),
                        "name":"echo","arguments":format!("{{ \"round\" : {round} }}")}));
                }
            }
            Self::Chat => unreachable!(),
        }
        blocks
    }

    pub(super) fn reply(self, round: usize) -> String {
        let mut events = match self {
            Self::Messages => {
                let mut ev = vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":8,"output_tokens":1}}}),
                ];
                for (i, b) in self.blocks(round).into_iter().enumerate() {
                    let mut start = b.clone();
                    let delta = match b["type"].as_str().unwrap() {
                        "thinking" => {
                            start["thinking"] = json!("");
                            start["signature"] = json!("");
                            let raw = b["signature"].as_str().unwrap();
                            let mid = raw.char_indices().nth(raw.chars().count() / 2).unwrap().0;
                            vec![
                                json!({"type":"thinking_delta","thinking":b["thinking"]}),
                                json!({"type":"signature_delta","signature":&raw[..mid]}),
                                json!({"type":"signature_delta","signature":&raw[mid..]}),
                            ]
                        }
                        "text" => {
                            start["text"] = json!("");
                            vec![json!({"type":"text_delta","text":b["text"]})]
                        }
                        "tool_use" => {
                            start["input"] = json!({});
                            vec![
                                json!({"type":"input_json_delta","partial_json":b["input"].to_string()}),
                            ]
                        }
                        _ => vec![],
                    };
                    ev.push(json!({"type":"content_block_start","index":i,"content_block":start}));
                    for d in delta {
                        ev.push(json!({"type":"content_block_delta","index":i,"delta":d}));
                    }
                    ev.push(json!({"type":"content_block_stop","index":i}));
                }
                let stop = if round < TOOL_ROUNDS {
                    "tool_use"
                } else {
                    "end_turn"
                };
                ev.push(json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":5}}));
                ev.push(json!({"type":"message_stop"}));
                ev
            }
            Self::Responses => vec![json!({"type":"response.completed","response":{
                "status":"completed","output":self.blocks(round),"usage":{"input_tokens":8,"output_tokens":5}}})],
            Self::Chat => {
                let raw = self.opaque(round)["reasoning_content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let mid = raw.char_indices().nth(raw.chars().count() / 2).unwrap().0;
                let mut ev = vec![
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":&raw[..mid]}}]}),
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":&raw[mid..],"content":visible(round)}}]}),
                ];
                if round < TOOL_ROUNDS {
                    ev.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":call_id(round),"type":"function","function":{"name":"echo","arguments":format!("{{\"round\":{round}}}")}}]}}]}));
                }
                let stop = if round < TOOL_ROUNDS {
                    "tool_calls"
                } else {
                    "stop"
                };
                ev.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":stop}]}));
                ev.push(json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}));
                ev
            }
        };
        let mut stream: String = events.drain(..).map(|e| format!("data: {e}\n\n")).collect();
        if matches!(self, Self::Chat) {
            stream.push_str("data: [DONE]\n\n");
        }
        stream
    }
}

pub(super) fn call_id(round: usize) -> String {
    format!("call-{round}")
}
pub(super) fn visible(round: usize) -> String {
    if round == TOOL_ROUNDS {
        "done".into()
    } else {
        format!("Calling round {round}: 猫\n")
    }
}
pub(super) fn tool_output(round: usize) -> String {
    format!("echo result {round}: π🐾")
}
pub(super) fn byte_equal(actual: &Value, expected: &Value, boundary: &str) -> Result<()> {
    ensure!(
        serde_json::to_vec(actual)? == serde_json::to_vec(expected)?,
        "opaque reasoning changed at {boundary}"
    );
    Ok(())
}
pub(super) fn check_stored(kind: Kind, message: &Message, round: usize) -> Result<()> {
    ensure!(
        message.role == Role::Assistant && message.text() == visible(round),
        "assistant changed"
    );
    let state = message
        .provider_state
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing durable state"))?;
    ensure!(
        state["_bubblepaw_origin"]["model"] == kind.model(),
        "model origin changed"
    );
    let opaque = match kind {
        Kind::Chat => state[kind.field()].clone(),
        _ => json!(
            state[kind.field()]
                .as_array()
                .unwrap()
                .iter()
                .filter(|block| matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking" | "reasoning")
                ))
                .cloned()
                .collect::<Vec<_>>()
        ),
    };
    byte_equal(&opaque, &kind.opaque(round), "SQLite read")?;
    if round < TOOL_ROUNDS {
        ensure!(
            message.tool_calls.len() == 1
                && message.tool_calls[0].id == call_id(round)
                && message.tool_calls[0].arguments == json!({"round":round}),
            "durable call changed"
        );
    } else {
        ensure!(message.tool_calls.is_empty(), "final turn has calls");
    }
    Ok(())
}
