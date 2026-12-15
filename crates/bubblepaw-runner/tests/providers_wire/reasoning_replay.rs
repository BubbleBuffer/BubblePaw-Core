use crate::{chat_messages::fixture_message, http_server};
use axum::{
    Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, EventKind, Harness, HarnessConfig, IncompleteReason, Message, MessageOrigin,
    ModelRequest, ModelResponse, PROVIDER_STATE_ORIGIN_FIELD, Provider, ProviderError,
    ProviderErrorKind, ReasoningReplay, Role, RunOptions, Store, StreamCallback, StreamEvent,
    ToolDefinition, ToolRegistry,
};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions},
    provider::{
        ChatCompletionsProvider, LiveProviderConfig, MessagesProvider, ProviderRegistry,
        ResponsesProvider, RetryPolicy,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Default)]
struct Mock {
    replies: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    raw: Arc<Mutex<Vec<Vec<u8>>>>,
}

async fn handle(State(m): State<Mock>, body: String) -> Response {
    m.raw.lock().unwrap().push(body.as_bytes().to_vec());
    m.requests
        .lock()
        .unwrap()
        .push(serde_json::from_str(&body).unwrap());
    let reply = m.replies.lock().unwrap().pop_front().unwrap_or_default();
    ([(header::CONTENT_TYPE, "text/event-stream")], reply).into_response()
}

async fn start(replies: Vec<String>) -> (String, Mock, tokio::task::JoinHandle<()>) {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::default(),
        raw: Arc::default(),
    };
    let app = Router::new()
        .route("/messages", post(handle))
        .route("/chat/completions", post(handle))
        .route("/responses", post(handle))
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

fn noop() -> StreamCallback {
    Arc::new(|_: StreamEvent| {})
}

fn msg(role: Role, content: &str) -> Message {
    let mut m = fixture_message(role, content);
    m.id = format!("m-{content}");
    m
}

fn reply_msg(r: ModelResponse) -> Message {
    let mut m = msg(Role::Assistant, "");
    m.provider_state = r.provider_state;
    m.content = bubblepaw_core::reply_blocks(&r.thinking, &r.text);
    m.tool_calls = r.tool_calls;
    m
}

fn req(model: &str, messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system_prompt: "test".into(),
        messages,
        ..Default::default()
    }
}

fn chat_reply(reasoning: &str, text: &str, tool: bool) -> String {
    let mut d = json!({"reasoning_content": reasoning, "content": text});
    if tool {
        d["tool_calls"] = json!([{"index":0,"id":"call-1","type":"function","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]);
    }
    sse(
        &[
            json!({"choices":[{"index":0,"delta":d,"finish_reason":if tool {"tool_calls"} else {"stop"}}]}),
            json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":5}}),
        ],
        true,
    )
}

fn resp_reply(reasoning: &Value, text: &str) -> String {
    let m = json!({"type":"message","id":"msg-r","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]});
    sse(
        &[
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,m],"usage":{"input_tokens":6,"output_tokens":4}}}),
        ],
        false,
    )
}

fn msg_reply(thinking: &Value, text: &str, tool: bool) -> String {
    let mut start = thinking.clone();
    start["thinking"] = json!("");
    start["signature"] = json!("");
    let mut ev = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":start}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":thinking["thinking"]}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":thinking["signature"]}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":if tool {json!({"type":"tool_use","id":"call-1","name":"echo","input":{}})} else {json!({"type":"text","text":""})}}),
    ];
    if !tool {
        ev.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":text}}));
    }
    ev.extend([
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":if tool {"tool_use"} else {"end_turn"}},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]);
    sse(&ev, false)
}

#[tokio::test]
async fn chat_policies_openrouter_details_and_host_notice() {
    let (base, mock, srv) = start(vec![
        chat_reply("R-closed", "Answer one", false),
        chat_reply("R-loop", "Calling", true),
        chat_reply("R-next", "done", false),
        chat_reply("R-next", "done", false),
        chat_reply("R-next", "done", false),
    ])
    .await;
    let p_default = ChatCompletionsProvider::api_key("synthetic-key", &base).unwrap();
    let r1 = p_default
        .generate(
            req("m", vec![msg(Role::User, "q")]),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut req2 = req("m", vec![msg(Role::User, "q")]);
    req2.tools = vec![ToolDefinition {
        approval: Default::default(),
        name: "read".into(),
        description: "read".into(),
        read_only: true,
        input_schema: json!({"type":"object"}),
    }];
    let r2 = p_default
        .generate(req2, noop(), CancellationToken::new())
        .await
        .unwrap();
    let mut tc = msg(Role::Tool, "file a");
    tc.tool_call_id = Some("call-1".into());
    let mut notice = msg(Role::User, "[host notice]");
    notice.origin = Some(MessageOrigin::Generated);
    let history = vec![
        msg(Role::User, "1"),
        reply_msg(r1),
        msg(Role::User, "2"),
        reply_msg(r2),
        tc,
        notice,
    ];

    for policy in [
        Some(ReasoningReplay::None),
        Some(ReasoningReplay::ToolLoop),
        Some(ReasoningReplay::All),
    ] {
        let p = ChatCompletionsProvider::api_key("synthetic-key", &base)
            .unwrap()
            .with_reasoning_replay(BTreeMap::from([("m".into(), policy.unwrap())]))
            .unwrap();
        p.generate(req("m", history.clone()), noop(), CancellationToken::new())
            .await
            .unwrap();
    }
    {
        let reqs = mock.requests.lock().unwrap();
        assert!(reqs[2]["messages"][2].get("reasoning_content").is_none());
        assert!(reqs[2]["messages"][4].get("reasoning_content").is_none());
        assert!(reqs[3]["messages"][2].get("reasoning_content").is_none());
        assert_eq!(reqs[3]["messages"][4]["reasoning_content"], "R-loop");
        assert_eq!(reqs[4]["messages"][2]["reasoning_content"], "R-closed");
        assert_eq!(reqs[4]["messages"][4]["reasoning_content"], "R-loop");
    }
    srv.abort();

    let details = vec![
        json!({"type":"reasoning.text","text":"Think ","signature":null,"id":"rt-1","format":"anthropic-claude-v1","index":0}),
        json!({"type":"reasoning.encrypted","data":"cipher+/==猫","id":"enc-1","format":"openai-responses-v1","index":1}),
    ];
    let or_sse = sse(
        &[
            json!({"choices":[{"delta":{"reasoning":"Think ","reasoning_details":[details[0].clone()]}}]}),
            json!({"choices":[{"delta":{"reasoning_details":[details[1].clone()],"content":"A"},"finish_reason":"stop"}]}),
        ],
        true,
    );
    let (base, mock, srv) = start(vec![
        or_sse,
        chat_reply("", "next", false),
        chat_reply("", "foreign", false),
    ])
    .await;
    let p = ChatCompletionsProvider::api_key("synthetic-key", base)
        .unwrap()
        .with_reasoning_replay(BTreeMap::from([("m".into(), ReasoningReplay::All)]))
        .unwrap();
    let res = p
        .generate(
            req("m", vec![msg(Role::User, "q")]),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut next = req(
        "m",
        vec![
            msg(Role::User, "q"),
            reply_msg(res),
            msg(Role::User, "next"),
        ],
    );
    p.generate(next.clone(), noop(), CancellationToken::new())
        .await
        .unwrap();
    next.model = "other".into();
    p.generate(next, noop(), CancellationToken::new())
        .await
        .unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs[1]["messages"][2]["reasoning_details"], json!(details));
        assert!(reqs[2]["messages"][2].get("reasoning_details").is_none());
    }
    srv.abort();
}

#[tokio::test]
async fn cross_adapter_origin_scoping_incomplete_replies_and_thinking_events() {
    let r_item = json!({"type":"reasoning","id":"rs-origin","encrypted_content":"enc-origin+/==猫","summary":[]});
    let m_think = json!({"type":"thinking","thinking":"Plan","signature":"sig-origin+/==猫"});
    let (base, mock, srv) = start(vec![
        resp_reply(&r_item, "R1"),
        msg_reply(&m_think, "M2", false),
        chat_reply("C3", "t3", false),
        resp_reply(&r_item, "R4"),
        msg_reply(&m_think, "M5", false),
        chat_reply("C6", "C6", false),
    ])
    .await;
    let resp = ResponsesProvider::api_key("synthetic-key", &base).unwrap();
    let msgs = MessagesProvider::api_key("synthetic-key", &base).unwrap();
    let chat = ChatCompletionsProvider::api_key("synthetic-key", &base)
        .unwrap()
        .with_reasoning_replay(BTreeMap::from([("chat-m".into(), ReasoningReplay::All)]))
        .unwrap();

    let mut history = vec![msg(Role::User, "1")];
    history.push(reply_msg(
        resp.generate(
            req("resp-m", history.clone()),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    ));
    history.push(msg(Role::User, "2"));
    history.push(reply_msg(
        msgs.generate(
            req("msg-m", history.clone()),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    ));
    history.push(msg(Role::User, "3"));
    history.push(reply_msg(
        chat.generate(
            req("chat-m", history.clone()),
            noop(),
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    ));
    history.push(msg(Role::User, "4"));
    let snapshot = serde_json::to_vec(&history).unwrap();
    resp.generate(
        req("resp-m", history.clone()),
        noop(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    msgs.generate(
        req("msg-m", history.clone()),
        noop(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    chat.generate(
        req("chat-m", history.clone()),
        noop(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(serde_json::to_vec(&history).unwrap(), snapshot);
    {
        let reqs = mock.requests.lock().unwrap();
        assert!(!reqs[1].to_string().contains("enc-origin"));
        assert_eq!(reqs[3]["input"][1], r_item);
        assert!(!reqs[3].to_string().contains("sig-origin") && !reqs[3].to_string().contains("C3"));
        assert_eq!(reqs[4]["messages"][3]["content"][0], m_think);
        assert!(!reqs[4].to_string().contains("enc-origin"));
        assert_eq!(reqs[5]["messages"][6]["reasoning_content"], "C3");
        assert!(
            !reqs[5].to_string().contains("enc-origin")
                && !reqs[5].to_string().contains("sig-origin")
        );
    }
    srv.abort();

    // Incomplete assistant reply re-sent as plain assistant text across all 3 adapters.
    let (base, mock, srv) = start(vec![
        chat_reply("", "ok", false),
        msg_reply(&m_think, "ok", false),
        resp_reply(&r_item, "ok"),
    ])
    .await;
    let mut cut = msg(Role::Assistant, "");
    cut.content = bubblepaw_core::reply_blocks("why", "Hel");
    cut.incomplete = Some(IncompleteReason::Error);
    let h = vec![msg(Role::User, "q"), cut, msg(Role::User, "next")];
    ChatCompletionsProvider::api_key("k", &base)
        .unwrap()
        .generate(req("c", h.clone()), noop(), CancellationToken::new())
        .await
        .unwrap();
    MessagesProvider::api_key("k", &base)
        .unwrap()
        .generate(req("m", h.clone()), noop(), CancellationToken::new())
        .await
        .unwrap();
    ResponsesProvider::api_key("k", &base)
        .unwrap()
        .generate(req("r", h), noop(), CancellationToken::new())
        .await
        .unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(
            reqs[0]["messages"][2],
            json!({"role":"assistant","content":"Hel"})
        );
        assert_eq!(reqs[1]["messages"][1]["content"][0]["text"], "Hel");
        assert_eq!(reqs[2]["input"][1]["content"][0]["text"], "Hel");
        assert!(reqs.iter().all(|b| !b.to_string().contains("incomplete")));
    }
    srv.abort();

    // ThinkingDelta ordering before TextDelta + ThinkingDiscarded on abandoned retry.
    let (base, _, srv) = start(vec![msg_reply(&m_think, "Answer", false)]).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    MessagesProvider::api_key("k", base)
        .unwrap()
        .generate(
            req("m", vec![msg(Role::User, "q")]),
            Arc::new(move |e| match e {
                StreamEvent::ThinkingDelta(t) => s2.lock().unwrap().push(format!("thinking:{t}")),
                StreamEvent::TextDelta(t) => s2.lock().unwrap().push(format!("text:{t}")),
                _ => {}
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["thinking:Plan", "text:Answer"]
    );
    srv.abort();

    struct Flaky(AtomicUsize);
    #[async_trait::async_trait]
    impl Provider for Flaky {
        async fn generate(
            &self,
            _: ModelRequest,
            ev: StreamCallback,
            _: CancellationToken,
        ) -> anyhow::Result<ModelResponse> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                ev(StreamEvent::ThinkingDelta("failed"));
                return Err(ProviderError::new(ProviderErrorKind::Transient, "drop").into());
            }
            ev(StreamEvent::ThinkingDelta("good"));
            ev(StreamEvent::TextDelta("Answer"));
            Ok(ModelResponse {
                text: "Answer".into(),
                thinking: "good".into(),
                ..Default::default()
            })
        }
    }
    let reg = ProviderRegistry::new("p", Arc::new(Flaky(AtomicUsize::new(0)))).with_retry_policy(
        RetryPolicy {
            max_attempts: 2,
            initial_delay: std::time::Duration::ZERO,
            max_delay: std::time::Duration::ZERO,
            yield_rate_limits: false,
        },
    );
    let store = Store::in_memory().unwrap();
    let sess = store.create_session("retry").unwrap();
    let harness = Harness::new(
        store.clone(),
        Arc::new(reg),
        ToolRegistry::new(),
        HarnessConfig {
            model: "p/m".into(),
            ..Default::default()
        },
    );
    let mut rx = harness.subscribe();
    harness
        .prompt(&sess.id, "q", RunOptions::default())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev.kind {
            EventKind::ThinkingDelta { text } => events.push(format!("t:{text}")),
            EventKind::ThinkingDiscarded {} => events.push("discarded".into()),
            EventKind::TextDelta { text } => events.push(format!("x:{text}")),
            _ => {}
        }
    }
    assert_eq!(events, ["t:failed", "discarded", "t:good", "x:Answer"]);
    assert_eq!(
        store.messages(&sess.id).unwrap().last().unwrap().thinking(),
        "good"
    );
}

#[path = "reasoning_replay/signed_guard.rs"]
mod signed_guard;
