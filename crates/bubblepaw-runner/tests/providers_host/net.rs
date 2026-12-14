use axum::{
    Router,
    body::Body,
    http::{Response, StatusCode},
    response::Redirect,
    routing::get,
};
use bubblepaw_core::{CancellationToken, ToolContext, ToolRegistry};
use bubblepaw_runner::net::{
    NetClient, SearchBackend, WebConfig, register_fetch_search_tools, register_research_sources,
};
use serde_json::json;

async fn fixture() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/html", get(|| async { Response::builder().header("content-type","text/html").body(Body::from("<html><title>Fixture &amp; title</title><style>badstyle</style><script>badscript</script><nav>badnav</nav><h1>Hello</h1><p>Readable <a href='https://example.com'>link</a>.</p></html>")).unwrap() }))
        .route("/text", get(|| async { Response::builder().header("content-type","text/plain").body(Body::from("a🐾bcé")).unwrap() }))
        .route("/unicode", get(|| async { Response::builder().header("content-type","text/plain").body(Body::from("🐾".repeat(50_000))).unwrap() }))
        .route("/binary", get(|| async { Response::builder().header("content-type","image/png").body(Body::from("fake")).unwrap() }))
        .route("/large", get(|| async { Response::builder().header("content-type","text/plain").body(Body::from(vec![b'a';5_000_001])).unwrap() }))
        .route("/redirect", get(|| async { Redirect::temporary("/html") }))
        .route("/loop", get(|| async { Redirect::temporary("/loop") }))
        .route("/search", get(|| async { axum::Json(json!({"results":[{"title":"One","url":"https://example.com/source","content":"Supporting snippet"}]})) }));
    crate::serve(app).await
}

#[tokio::test]
async fn html_paging_caps_redirects_and_ssrf_policy() {
    let (url, srv) = fixture().await;
    let client = NetClient::new(&WebConfig {
        allow_private: true,
        ..Default::default()
    })
    .unwrap();
    let html = client
        .fetch(&format!("{url}/html"), 0, 20_000)
        .await
        .unwrap();
    assert!(
        html.title == "Fixture & title"
            && html.content.contains("Hello")
            && html.content.contains("https://example.com")
    );
    assert!(
        !html.content.contains("badscript")
            && !html.content.contains("badstyle")
            && !html.content.contains("badnav")
    );
    let p1 = client.fetch(&format!("{url}/text"), 1, 2).await.unwrap();
    let p2 = client
        .fetch(&format!("{url}/text"), 3, 20_000)
        .await
        .unwrap();
    assert!(p1.content == "🐾b" && p1.total_chars == 5 && p1.next_offset == Some(3));
    assert!(p2.content == "cé" && p2.next_offset.is_none());
    let uni = client
        .fetch(&format!("{url}/unicode"), 0, 100_000)
        .await
        .unwrap();
    assert!(serde_json::to_vec(&uni).unwrap().len() <= 60 * 1024 && uni.total_chars == 50_000);
    assert!(
        client
            .fetch(&format!("{url}/redirect"), 0, 20_000)
            .await
            .unwrap()
            .url
            .ends_with("/html")
    );
    for (u, msg) in [
        (format!("{url}/large"), "5 MB"),
        (format!("{url}/binary"), "content type"),
        ("file:///etc/passwd".into(), "http or https"),
        (format!("{url}/loop"), "redirect limit"),
    ] {
        assert!(
            client
                .fetch(&u, 0, 20_000)
                .await
                .unwrap_err()
                .to_string()
                .contains(msg),
            "{u}"
        );
    }

    let safe = NetClient::new(&WebConfig {
        search: vec![SearchBackend::SearxNg { url: url.clone() }],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        safe.search("fixture", 8).await.unwrap()[0].snippet,
        "Supporting snippet"
    );
    for blocked in [
        format!("{url}/html"),
        "http://10.0.0.1/".into(),
        "http://169.254.169.254/latest/meta-data".into(),
        "http://[::1]/".into(),
    ] {
        assert!(
            safe.fetch(&blocked, 0, 20_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("prohibited address")
        );
    }
    let target = format!("{url}/html");
    let (redir_url, redir_srv) = crate::serve(Router::new().route(
        "/search",
        get(move || {
            let t = target.clone();
            async move { (StatusCode::FOUND, [("location", t)]) }
        }),
    ))
    .await;
    let redir_client = NetClient::new(&WebConfig {
        search: vec![SearchBackend::SearxNg { url: redir_url }],
        ..Default::default()
    })
    .unwrap();
    assert!(
        redir_client
            .search("fixture redirect", 8)
            .await
            .unwrap_err()
            .to_string()
            .contains("prohibited address")
    );
    redir_srv.abort();
    srv.abort();
}

#[tokio::test]
async fn registrations_are_read_only_host_tools_and_cancel_requests() {
    let mut reg = ToolRegistry::new();
    register_fetch_search_tools(&mut reg, &WebConfig::default()).unwrap();
    assert!(
        reg.get_host("web_fetch").is_some()
            && reg.get_host("web_search").unwrap().definition().read_only
    );
    assert!(reg.definitions().is_empty() && reg.is_shown_always("web_fetch"));
    let mut child = ToolRegistry::new();
    register_research_sources(&mut child, &WebConfig::default()).unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let ctx = ToolContext {
        session_id: "s".into(),
        run_id: "r".into(),
        invocation_id: "i".into(),
        cancellation,
        extensions: Default::default(),
    };
    assert!(
        child
            .get_host("web_fetch")
            .unwrap()
            .invoke(ctx, json!({"url":"https://example.com"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
}
