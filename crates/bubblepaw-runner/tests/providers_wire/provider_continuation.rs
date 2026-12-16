use crate::{chat_messages::fixture_message, http_server};
use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use bubblepaw_core::{CancellationToken, Message, ModelRequest, Provider, Role, ToolDefinition};
use bubblepaw_runner::provider::{ChatCompletionsProvider, MessagesProvider, ResponsesProvider};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const PROMPT: &str = "Continue exactly where you stopped.";

#[derive(Clone, Copy)]
enum Api {
    Messages,
    Responses,
    Chat,
}

impl Api {
    fn provider(self, base: String) -> Arc<dyn Provider> {
        match self {
            Api::Messages => Arc::new(MessagesProvider::api_key("synthetic-key", base).unwrap()),
            Api::Responses => Arc::new(ResponsesProvider::api_key("synthetic-key", base).unwrap()),
            Api::Chat => Arc::new(ChatCompletionsProvider::api_key("synthetic-key", base).unwrap()),
        }
    }
}

#[derive(Clone, Default)]
struct Mock {
    replies: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn start(replies: Vec<String>) -> (String, Mock, tokio::task::JoinHandle<()>) {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::default(),
    };
    let h = |State(m): State<Mock>, Json(body): Json<Value>| async move {
        m.requests.lock().unwrap().push(body);
        let reply = m.replies.lock().unwrap().pop_front().unwrap_or_default();
        ([(header::CONTENT_TYPE, "text/event-stream")], reply).into_response()
    };
    let app = Router::new()
        .route("/messages", post(h))
        .route("/chat/completions", post(h))
        .route("/responses", post(h))
        .with_state(mock.clone());
    let (base, task) = http_server::serve(app).await;
    (base, mock, task)
}

fn sse(values: &[Value], chat: bool) -> String {
    let mut s: String = values.iter().map(|v| format!("data: {v}\n\n")).collect();
    if chat {
        s.push_str("data: [DONE]\n\n");
    }
    s
}

fn req(model: &str, with_tool: bool) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system_prompt: "test".into(),
        messages: vec![fixture_message(Role::User, "Write.")],
        tools: if with_tool {
            vec![ToolDefinition {
                approval: Default::default(),
                name: "workspace_read".into(),
                description: "read".into(),
                read_only: true,
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            }]
        } else {
            Vec::new()
        },
        ..Default::default()
    }
}

fn msg_blocks(blocks: &[Value], stop: &str, usage: Option<Value>) -> String {
    let mut start_msg = json!({});
    if usage.is_some() {
        start_msg["usage"] = json!({"input_tokens": 10, "output_tokens": 1});
    }
    let mut ev = vec![json!({"type": "message_start", "message": start_msg})];
    for (i, b) in blocks.iter().enumerate() {
        let mut start = b.clone();
        let deltas = match b["type"].as_str().unwrap() {
            "thinking" => {
                start["thinking"] = json!("");
                start["signature"] = json!("");
                vec![
                    json!({"type":"thinking_delta","thinking":b["thinking"]}),
                    json!({"type":"signature_delta","signature":b["signature"]}),
                ]
            }
            "text" => {
                start["text"] = json!("");
                vec![json!({"type":"text_delta","text":b["text"]})]
            }
            "tool_use" => {
                start["input"] = json!({});
                vec![
                    json!({"type":"input_json_delta","partial_json":b["input"].as_str().map_or_else(|| b["input"].to_string(), str::to_owned)}),
                ]
            }
            _ => vec![],
        };
        ev.push(json!({"type":"content_block_start","index":i,"content_block":start}));
        for d in deltas {
            ev.push(json!({"type":"content_block_delta","index":i,"delta":d}));
        }
        ev.push(json!({"type":"content_block_stop","index":i}));
    }
    let mut md = json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null}});
    if let Some(u) = usage {
        md["usage"] = u;
    }
    ev.push(md);
    ev.push(json!({"type":"message_stop"}));
    sse(&ev, false)
}

fn resp_ev(kind: &str, text: &str, output: Value, usage: Option<Value>) -> String {
    let mut r = json!({"status": if kind == "response.incomplete" {"incomplete"} else {"completed"}, "output": output});
    if kind == "response.incomplete" {
        r["incomplete_details"] = json!({"reason":"max_output_tokens"});
    }
    if let Some(u) = usage {
        r["usage"] = u;
    }
    sse(
        &[
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":kind,"response":r}),
        ],
        false,
    )
}

fn chat_ev(text: &str, finish: &str, tool_frag: bool, usage: Option<Value>) -> String {
    let mut ev = vec![json!({"choices":[{"index":0,"delta":{"content":text}}]})];
    if tool_frag {
        ev.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_cut","type":"function","function":{"name":"workspace_read","arguments":"{\"path\":\"a"}}]}}]}));
    }
    ev.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}));
    if let Some(u) = usage {
        ev.push(json!({"choices":[],"usage":u}));
    }
    sse(&ev, true)
}

#[tokio::test]
async fn length_stop_continues_drops_partial_calls_respects_limit_and_tracks_usage() {
    let noop: bubblepaw_core::StreamCallback = Arc::new(|_| {});
    for (api, model, replies, last_u) in [
        (
            Api::Messages,
            "claude-haiku-5-5",
            vec![
                msg_blocks(
                    &[json!({"type":"text","text":"Part one "})],
                    "max_tokens",
                    Some(json!({"output_tokens":50})),
                ),
                msg_blocks(
                    &[json!({"type":"text","text":"part two."})],
                    "end_turn",
                    Some(json!({"output_tokens":7})),
                ),
            ],
            (Some(10), Some(7)),
        ),
        (
            Api::Responses,
            "gpt-6-luna",
            vec![
                resp_ev(
                    "response.incomplete",
                    "Part one ",
                    json!([]),
                    Some(json!({"input_tokens":5,"output_tokens":30})),
                ),
                resp_ev(
                    "response.completed",
                    "part two.",
                    json!([]),
                    Some(json!({"input_tokens":6,"output_tokens":4})),
                ),
            ],
            (Some(6), Some(4)),
        ),
        (
            Api::Chat,
            "episode-model",
            vec![
                chat_ev(
                    "Part one ",
                    "length",
                    false,
                    Some(json!({"prompt_tokens":8,"completion_tokens":40})),
                ),
                chat_ev(
                    "part two.",
                    "stop",
                    false,
                    Some(json!({"prompt_tokens":8,"completion_tokens":5})),
                ),
            ],
            (Some(8), Some(5)),
        ),
    ] {
        let (base, mock, srv) = start(replies).await;
        let res = api
            .provider(base)
            .generate(req(model, false), noop.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "Part one part two.");
        assert!(res.tool_calls.is_empty());
        let lru = res.last_request_usage.unwrap();
        assert_eq!((lru.input_tokens, lru.output_tokens), last_u);
        assert!(
            mock.requests.lock().unwrap()[1]
                .to_string()
                .contains(PROMPT)
        );
        srv.abort();
    }

    for (api, model, cut_replies, limit_replies, no_usage_replies) in [
        (
            Api::Messages,
            "claude-haiku-5-5",
            vec![
                msg_blocks(
                    &[
                        json!({"type":"text","text":"A "}),
                        json!({"type":"tool_use","id":"toolu_cut","name":"workspace_read","input":"{\"path\": \"a"}),
                    ],
                    "max_tokens",
                    Some(json!({"output_tokens":5})),
                ),
                msg_blocks(
                    &[json!({"type":"text","text":"B"})],
                    "end_turn",
                    Some(json!({"output_tokens":2})),
                ),
            ],
            (0..5)
                .map(|_| {
                    msg_blocks(
                        &[json!({"type":"text","text":"x"})],
                        "max_tokens",
                        Some(json!({"output_tokens":1})),
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                msg_blocks(
                    &[json!({"type":"text","text":"A"})],
                    "max_tokens",
                    Some(json!({"output_tokens":3})),
                ),
                msg_blocks(&[json!({"type":"text","text":"B"})], "end_turn", None),
            ],
        ),
        (
            Api::Responses,
            "gpt-6-luna",
            vec![
                resp_ev(
                    "response.incomplete",
                    "A ",
                    json!([{"type":"function_call","call_id":"call_cut","name":"workspace_read","arguments":"{\"path\":\"a"}]),
                    Some(json!({"input_tokens":5,"output_tokens":5})),
                ),
                resp_ev(
                    "response.completed",
                    "B",
                    json!([]),
                    Some(json!({"input_tokens":5,"output_tokens":2})),
                ),
            ],
            (0..5)
                .map(|_| {
                    resp_ev(
                        "response.incomplete",
                        "x",
                        json!([]),
                        Some(json!({"input_tokens":1,"output_tokens":1})),
                    )
                })
                .collect(),
            vec![
                resp_ev(
                    "response.incomplete",
                    "A",
                    json!([]),
                    Some(json!({"input_tokens":5,"output_tokens":3})),
                ),
                resp_ev("response.completed", "B", json!([]), None),
            ],
        ),
        (
            Api::Chat,
            "episode-model",
            vec![
                chat_ev(
                    "A ",
                    "length",
                    true,
                    Some(json!({"prompt_tokens":8,"completion_tokens":5})),
                ),
                chat_ev(
                    "B",
                    "stop",
                    false,
                    Some(json!({"prompt_tokens":8,"completion_tokens":2})),
                ),
            ],
            (0..5)
                .map(|_| {
                    chat_ev(
                        "x",
                        "length",
                        false,
                        Some(json!({"prompt_tokens":1,"completion_tokens":1})),
                    )
                })
                .collect(),
            vec![
                chat_ev(
                    "A",
                    "length",
                    false,
                    Some(json!({"prompt_tokens":8,"completion_tokens":3})),
                ),
                chat_ev("B", "stop", false, None),
            ],
        ),
    ] {
        let (base, mock, srv) = start(cut_replies).await;
        let res = api
            .provider(base)
            .generate(req(model, true), noop.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "A B");
        assert!(res.tool_calls.is_empty());
        let r2 = mock.requests.lock().unwrap()[1].to_string();
        assert!(!r2.contains("toolu_cut") && !r2.contains("call_cut"));
        srv.abort();

        let (base, mock, srv) = start(limit_replies).await;
        let res = api
            .provider(base)
            .generate(req(model, false), noop.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            (res.text.as_str(), mock.requests.lock().unwrap().len()),
            ("xxxxx", 5)
        );
        srv.abort();

        let (base, _, srv) = start(no_usage_replies).await;
        let res = api
            .provider(base)
            .generate(req(model, false), noop.clone(), CancellationToken::new())
            .await
            .unwrap();
        let lru = res.last_request_usage.unwrap();
        assert_eq!((lru.input_tokens, lru.output_tokens), (None, None));
        assert!(res.usage.unwrap().input_tokens > 0);
        srv.abort();
    }
}

#[tokio::test]
async fn messages_unsigned_cut_thinking_omitted_and_stays_excluded() {
    let signed = json!({"type":"thinking","thinking":"Plan","signature":"sig-kept+/=="});
    let text_one = json!({"type":"text","text":"Part one "});
    let unsigned = json!({"type":"thinking","thinking":"Half thought","signature":""});
    let call = json!({"type":"tool_use","id":"toolu_read","name":"workspace_read","input":{"path":"a.txt"}});
    let (base, mock, srv) = start(vec![
        msg_blocks(
            &[signed.clone(), text_one.clone(), unsigned],
            "max_tokens",
            Some(json!({"output_tokens":5})),
        ),
        msg_blocks(
            std::slice::from_ref(&call),
            "tool_use",
            Some(json!({"output_tokens":5})),
        ),
        msg_blocks(
            &[json!({"type":"text","text":"Read it."})],
            "end_turn",
            Some(json!({"output_tokens":2})),
        ),
    ])
    .await;
    let provider = MessagesProvider::api_key("synthetic-key", base).unwrap();
    let noop: bubblepaw_core::StreamCallback = Arc::new(|_| {});
    let first = req("claude-haiku-5-5", true);
    let round = provider
        .generate(first.clone(), noop.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(round.tool_calls.len(), 1);
    assert_eq!(
        round.provider_state.as_ref().unwrap()["content"][2],
        json!({"type":"thinking","thinking":"Half thought","signature":"","unsigned_cut":true})
    );
    let mut tool_round = first;
    tool_round.messages.push(Message {
        role: Role::Assistant,
        content: bubblepaw_core::text_blocks(round.text.clone()),
        tool_calls: round.tool_calls.clone(),
        provider_state: round.provider_state.clone(),
        ..fixture_message(Role::User, "")
    });
    let mut tool_res = fixture_message(Role::Tool, "alpha");
    tool_res.tool_call_id = Some("toolu_read".into());
    tool_round.messages.push(tool_res);
    provider
        .generate(tool_round, noop, CancellationToken::new())
        .await
        .unwrap();
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(!reqs[1].to_string().contains("Half thought"));
    assert!(!reqs[2].to_string().contains("Half thought"));
    assert_eq!(
        reqs[2]["messages"][1]["content"],
        json!([signed, text_one, call])
    );
    srv.abort();
}
