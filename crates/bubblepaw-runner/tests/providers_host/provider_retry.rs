use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use bubblepaw_core::{
    CancellationToken, Message, ModelRequest, Provider, ProviderError, ProviderErrorKind, Role,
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

fn request() -> ModelRequest {
    let msg = Message {
        id: "u".into(),
        session_id: "fixture".into(),
        role: Role::User,
        content: bubblepaw_core::text_blocks("Hello"),
        ..Default::default()
    };
    ModelRequest {
        model: "fixture".into(),
        messages: vec![msg],
        ..Default::default()
    }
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

#[test]
fn retry_after_supports_seconds_and_http_dates() {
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
}

#[tokio::test]
async fn retryable_server_errors_max_delay_and_precancel() {
    let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
    for (is_msg, path, hdr) in [
        (true, "/messages", "120".into()),
        (false, "/responses", date),
    ] {
        let (base, _, srv) = spawn_503(path, hdr).await;
        let prov: Box<dyn Provider> = if is_msg {
            Box::new(MessagesProvider::api_key("s", base).unwrap())
        } else {
            Box::new(ResponsesProvider::api_key("s", base).unwrap())
        };
        let err = prov
            .generate(request(), Arc::new(|_| {}), CancellationToken::new())
            .await
            .unwrap_err()
            .context("host");
        srv.abort();
        assert_eq!(
            ProviderError::of(&err).unwrap().kind,
            ProviderErrorKind::Transient
        );
        let d = provider_retry_after(&err).unwrap();
        assert!(d > Duration::from_secs(110) && d <= Duration::from_secs(120));
    }

    let pol = RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        yield_rate_limits: false,
    };
    let (base, calls, srv) = spawn_503("/responses", "120".into()).await;
    let resp_prov = Arc::new(ResponsesProvider::api_key("s", base).unwrap());
    let reg = ProviderRegistry::new("r", resp_prov).with_retry_policy(pol);
    let err = reg
        .generate(request(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap_err();
    srv.abort();
    assert!(
        ProviderError::of(&err).unwrap().kind == ProviderErrorKind::Transient
            && calls.load(Ordering::SeqCst) == 1
    );
    assert!(provider_retry_after(&err).unwrap() > Duration::from_secs(110));

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", l.local_addr().unwrap());
    let prov = ChatCompletionsProvider::api_key("s", base_url).unwrap();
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
                let bdy = format!("data: {d1}\n\ndata: {d2}\n\n");
                axum::response::IntoResponse::into_response((
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    bdy,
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
    let res = reg
        .generate(req.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        ProviderRegistry::selected_model(&res),
        Some("opencode/deepseek-v4.1-flash")
    );
    assert!(
        res.text == "done"
            && res.usage.unwrap().input_tokens == 14
            && res.last_request_usage.unwrap().input_tokens == Some(11)
    );
    reg.generate(req.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "deepseek-v4.1-flash-free",
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash"
        ]
    );

    publish_partial.store(true, Ordering::SeqCst);
    let err = mk_reg(base)
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await
        .unwrap_err();
    srv.abort();
    assert!(ProviderError::of(&err).unwrap().published && seen.lock().unwrap().len() == 4);
}
