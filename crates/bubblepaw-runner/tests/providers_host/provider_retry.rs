use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, ModelResponse, Provider, ProviderError,
    ProviderErrorKind, Role,
};
use bubblepaw_runner::provider::{
    ChatCompletionsProvider, MessagesProvider, ProviderRegistry, ResponsesProvider, RetryPolicy,
    parse_retry_after, provider_retry_after,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[derive(Clone, Copy, Debug)]
enum Adapter {
    Chat,
    Messages,
    Responses,
}
impl Adapter {
    fn provider(self, base: String) -> Arc<dyn Provider> {
        match self {
            Adapter::Chat => Arc::new(ChatCompletionsProvider::api_key("synthetic", base).unwrap()),
            Adapter::Messages => Arc::new(MessagesProvider::api_key("synthetic", base).unwrap()),
            Adapter::Responses => Arc::new(ResponsesProvider::api_key("synthetic", base).unwrap()),
        }
    }
    fn complete_reply(self) -> Value {
        match self {
            Adapter::Chat => {
                json!({"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}})
            }
            Adapter::Messages => {
                json!({"type":"message","role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}})
            }
            Adapter::Responses => {
                json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":3,"output_tokens":1}}})
            }
        }
    }
    fn partial_events(self) -> Vec<Value> {
        match self {
            Adapter::Chat => vec![json!({"choices":[{"index":0,"delta":{"content":"Partial"}}]})],
            Adapter::Messages => vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Partial"}}),
            ],
            Adapter::Responses => {
                vec![json!({"type":"response.output_text.delta","delta":"Partial"})]
            }
        }
    }
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "fixture".into(),
        messages: vec![Message {
            id: "u".into(),
            session_id: "fixture".into(),
            role: Role::User,
            content: bubblepaw_core::text_blocks("Hello"),
            ..Default::default()
        }],
        ..Default::default()
    }
}
fn http_reply(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}
fn ok_reply(adapter: Adapter) -> String {
    if matches!(adapter, Adapter::Responses) {
        http_reply(
            "200 OK",
            "content-type: text/event-stream\r\n",
            &format!("data: {}\n\n", adapter.complete_reply()),
        )
    } else {
        http_reply(
            "200 OK",
            "content-type: application/json\r\n",
            &adapter.complete_reply().to_string(),
        )
    }
}
fn cut_reply(adapter: Adapter) -> String {
    let body: String = adapter
        .partial_events()
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect();
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}
async fn read_request(socket: &mut TcpStream) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match socket.read_u8().await {
            Ok(b) => head.push(b),
            Err(_) => return,
        }
    }
    let len = String::from_utf8_lossy(&head)
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    let _ = socket.read_exact(&mut body).await;
}
async fn raw_server(
    first: String,
    later: String,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let reply = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                first.clone()
            } else {
                later.clone()
            };
            tokio::spawn(async move {
                read_request(&mut socket).await;
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    (base, calls, task)
}
fn quick_registry(adapter: Adapter, base: String) -> ProviderRegistry {
    ProviderRegistry::new("synthetic", adapter.provider(base)).with_retry_policy(RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        yield_rate_limits: false,
    })
}
async fn generate(p: &(impl Provider + ?Sized), r: ModelRequest) -> anyhow::Result<ModelResponse> {
    p.generate(r, Arc::new(|_| {}), CancellationToken::new())
        .await
}
async fn spawn_503(
    path: &'static str,
    hdr: String,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route(
        path,
        post(move || {
            let (c, h) = (c.clone(), hdr.clone());
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", h)])
            }
        }),
    );
    let (base, srv) = crate::serve(app).await;
    (base, calls, srv)
}

#[tokio::test]
async fn transient_and_unstructured_400_retry_while_structured_400_and_messages_do_not() {
    for adapter in [Adapter::Chat, Adapter::Messages] {
        for first in [
            http_reply(
                "503 Service Unavailable",
                "content-type: text/plain\r\n",
                "busy",
            ),
            http_reply(
                "429 Too Many Requests",
                "retry-after: 0\r\ncontent-type: text/plain\r\n",
                "slow down",
            ),
        ] {
            let (base, calls, srv) = raw_server(first, ok_reply(adapter)).await;
            let resp = generate(&quick_registry(adapter, base), request())
                .await
                .unwrap();
            assert_eq!(
                (resp.text.as_str(), calls.load(Ordering::SeqCst)),
                ("done", 2)
            );
            srv.abort();
        }
    }

    for adapter in [Adapter::Chat, Adapter::Responses] {
        for body in [
            "",
            " \r\n\t",
            "upstream request failed",
            "<html><body>Bad Request</body></html>",
            r#"{"model":"deepseek-v4.1-flash"}"#,
        ] {
            let (base, calls, srv) =
                raw_server(http_reply("400 Bad Request", "", body), ok_reply(adapter)).await;
            let resp = generate(&quick_registry(adapter, base), request())
                .await
                .unwrap();
            assert_eq!(
                (resp.text.as_str(), calls.load(Ordering::SeqCst)),
                ("done", 2)
            );
            srv.abort();
        }

        let exhaust_body = r#"{"model":"deepseek-v4.1-flash","usage":{"prompt_tokens":2,"completion_tokens":1,"input_tokens":2,"output_tokens":1}}"#;
        let reply = http_reply(
            "400 Bad Request",
            "content-type: application/json\r\n",
            exhaust_body,
        );
        let (base, calls, srv) = raw_server(reply.clone(), reply).await;
        let err = generate(&quick_registry(adapter, base), request())
            .await
            .unwrap_err()
            .context("host context");
        let typed = ProviderError::of(&err).unwrap();
        assert!(
            typed.kind == ProviderErrorKind::Transient
                && !typed.published
                && typed.message.contains("HTTP 400")
                && typed.message.contains("deepseek-v4.1-flash")
                && typed.message.contains("retried 2 times")
                && calls.load(Ordering::SeqCst) == 3
        );
        srv.abort();

        for (body, expected) in [
            (
                r#"{"error":{"type":"invalid_request_error","code":"invalid_model","message":"invalid model; Bearer echoed-secret","api_key":"nested-secret"}}"#,
                ProviderErrorKind::Fatal,
            ),
            (
                r#"{"error":{"code":"context_length_exceeded","message":"too much context; api_key=echoed-secret"}}"#,
                ProviderErrorKind::Context,
            ),
        ] {
            let (base, calls, srv) = raw_server(
                http_reply(
                    "400 Bad Request",
                    "content-type: application/json\r\n",
                    body,
                ),
                ok_reply(adapter),
            )
            .await;
            let err = generate(&quick_registry(adapter, base), request())
                .await
                .unwrap_err();
            let typed = ProviderError::of(&err).unwrap();
            assert!(
                typed.kind == expected
                    && typed.message.contains("HTTP 400")
                    && typed.message.contains("code=")
                    && typed.message.contains("[redacted]")
                    && calls.load(Ordering::SeqCst) == 1
            );
            for secret in ["echoed-secret", "nested-secret"] {
                assert!(!format!("{err:#}").contains(secret));
            }
            srv.abort();
        }
    }

    let (base, calls, srv) = raw_server(
        http_reply("400 Bad Request", "", r#"{"model":"fixture"}"#),
        ok_reply(Adapter::Messages),
    )
    .await;
    let err = generate(&quick_registry(Adapter::Messages, base), request())
        .await
        .unwrap_err();
    assert_eq!(
        (
            &ProviderError::of(&err).unwrap().kind,
            calls.load(Ordering::SeqCst)
        ),
        (&ProviderErrorKind::Fatal, 1)
    );
    srv.abort();
}

#[tokio::test]
async fn never_retries_after_text_reached_the_listener() {
    for adapter in [Adapter::Chat, Adapter::Messages, Adapter::Responses] {
        let (base, calls, srv) = raw_server(cut_reply(adapter), ok_reply(adapter)).await;
        let err = generate(&quick_registry(adapter, base), request())
            .await
            .unwrap_err();
        assert!(ProviderError::of(&err).is_some_and(|t| t.published));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        srv.abort();
    }

    for adapter in [Adapter::Chat, Adapter::Responses] {
        let first = match adapter {
            Adapter::Chat => http_reply(
                "200 OK",
                "content-type: application/json\r\n",
                &json!({"choices":[{"message":{"content":"Partial"},"finish_reason":"length"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}).to_string(),
            ),
            Adapter::Responses => http_reply(
                "200 OK",
                "content-type: text/event-stream\r\n",
                &format!("data: {}\n\n", json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"Partial"}]}],"usage":{"input_tokens":3,"output_tokens":1}}})),
            ),
            Adapter::Messages => unreachable!(),
        };
        let (base, calls, srv) = raw_server(
            first,
            http_reply("400 Bad Request", "", r#"{"model":"fixture"}"#),
        )
        .await;
        let text = Arc::new(Mutex::new(String::new()));
        let sink = text.clone();
        let err = quick_registry(adapter, base)
            .generate(
                request(),
                bubblepaw_core::text_callback(move |d| sink.lock().unwrap().push_str(d)),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let typed = ProviderError::of(&err).unwrap();
        assert!(
            typed.kind == ProviderErrorKind::Transient
                && typed.published
                && *text.lock().unwrap() == "Partial"
                && calls.load(Ordering::SeqCst) == 2
        );
        srv.abort();
    }
}

#[tokio::test]
async fn retry_after_max_delay_and_precancel() {
    assert_eq!(parse_retry_after(" 120 "), Some(Duration::from_secs(120)));
    assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    for bad in ["", "-1", "1.5", "tomorrow"] {
        assert_eq!(parse_retry_after(bad), None);
    }
    let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
    let delay = parse_retry_after(&future).unwrap();
    assert!(delay > Duration::from_secs(115) && delay <= Duration::from_secs(120));
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(Duration::ZERO)
    );
    assert_eq!(provider_retry_after(&anyhow::anyhow!("none")), None);

    for (is_msg, path, hdr) in [
        (true, "/messages", "120".into()),
        (false, "/responses", future),
    ] {
        let (base, _, srv) = spawn_503(path, hdr).await;
        let prov: Box<dyn Provider> = if is_msg {
            Box::new(MessagesProvider::api_key("s", base).unwrap())
        } else {
            Box::new(ResponsesProvider::api_key("s", base).unwrap())
        };
        let err = generate(&*prov, request())
            .await
            .unwrap_err()
            .context("host");
        srv.abort();
        let d = provider_retry_after(&err).unwrap();
        assert!(
            ProviderError::of(&err).unwrap().kind == ProviderErrorKind::Transient
                && d > Duration::from_secs(110)
                && d <= Duration::from_secs(120)
        );
    }

    let (base, calls, srv) = spawn_503("/responses", "120".into()).await;
    let err = generate(&quick_registry(Adapter::Responses, base), request())
        .await
        .unwrap_err();
    srv.abort();
    assert!(
        ProviderError::of(&err).unwrap().kind == ProviderErrorKind::Transient
            && calls.load(Ordering::SeqCst) == 1
            && provider_retry_after(&err).unwrap() > Duration::from_secs(110)
    );

    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prov = ChatCompletionsProvider::api_key("s", format!("http://{}", l.local_addr().unwrap()))
        .unwrap();
    let tok = CancellationToken::new();
    tok.cancel();
    let err = prov
        .generate(request(), Arc::new(|_| {}), tok)
        .await
        .unwrap_err();
    assert!(
        err.to_string() == "cancelled"
            && tokio::time::timeout(Duration::from_millis(80), l.accept())
                .await
                .is_err()
    );
}

#[tokio::test]
async fn configured_fallback_is_sticky_metered_and_skips_published_errors() {
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let publish_partial = Arc::new(AtomicBool::new(false));
    let pp = publish_partial.clone();
    let up = move |State(s): State<Arc<Mutex<Vec<String>>>>, _: HeaderMap, Json(b): Json<Value>| {
        let partial = pp.load(Ordering::SeqCst);
        async move {
            let m = b["model"].as_str().unwrap().to_owned();
            s.lock().unwrap().push(m.clone());
            if m.ends_with("-free") && partial {
                let d1 = json!({"choices":[{"index":0,"delta":{"content":"vis"}}]});
                let d2 = json!({"error":{"type":"FreeTierError"}});
                axum::response::IntoResponse::into_response((
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    format!("data: {d1}\n\ndata: {d2}\n\n"),
                ))
            } else if m.ends_with("-free") {
                let err = json!({"error":{"type":"FreeTierError"},"usage":{"prompt_tokens":3,"completion_tokens":1}});
                axum::response::IntoResponse::into_response((StatusCode::FORBIDDEN, Json(err)))
            } else {
                let ok = json!({"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}});
                axum::response::IntoResponse::into_response((StatusCode::OK, Json(ok)))
            }
        }
    };
    let (base, srv) = crate::serve(
        Router::new()
            .route("/chat/completions", post(up))
            .with_state(seen.clone()),
    )
    .await;
    let mk_reg = |base_url: String| {
        let p = Arc::new(
            ChatCompletionsProvider::api_key("s", base_url)
                .unwrap()
                .with_opencode_route(),
        );
        let mut r = ProviderRegistry::new("opencode-free", p.clone()).with_strict_routes();
        r.insert("opencode", p).unwrap();
        r.set_model_fallbacks(
            "opencode-free/deepseek-v4.1-flash-free".into(),
            vec!["opencode/deepseek-v4.1-flash".into()],
        )
        .unwrap();
        r
    };
    let mut req = request();
    req.model = "opencode-free/deepseek-v4.1-flash-free".into();
    let reg = mk_reg(base.clone());
    let res = generate(&reg, req.clone()).await.unwrap();
    assert!(
        ProviderRegistry::selected_model(&res) == Some("opencode/deepseek-v4.1-flash")
            && res.text == "done"
            && res.usage.unwrap().input_tokens == 14
            && res.last_request_usage.unwrap().input_tokens == Some(11)
    );
    generate(&reg, req.clone()).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "deepseek-v4.1-flash-free",
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash"
        ]
    );
    publish_partial.store(true, Ordering::SeqCst);
    let err = generate(&mk_reg(base), req).await.unwrap_err();
    srv.abort();
    assert!(ProviderError::of(&err).unwrap().published && seen.lock().unwrap().len() == 4);
}
