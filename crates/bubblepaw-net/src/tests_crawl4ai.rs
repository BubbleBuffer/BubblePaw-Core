use super::*;
use crate::http_guard::{checked_url, non_blank_token};
use axum::Router;
use reqwest::header;
use std::sync::Arc;

/// Per request: (Content-Type, Authorization, JSON body).
type CrawlLog = Arc<std::sync::Mutex<Vec<(Option<String>, Option<String>, Value)>>>;

/// Local stand-in for Crawl4AI's `POST /crawl`. It never fetches the target itself; it
/// reports a redirect's final URL the way the real server does.
async fn crawl4ai_fixture() -> (String, CrawlLog, tokio::task::JoinHandle<()>) {
    use axum::response::IntoResponse;
    let log: CrawlLog = Arc::default();
    let recorded = log.clone();
    let app = Router::new().route(
        "/crawl",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let recorded = recorded.clone();
                async move {
                    let content_type = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let authorization = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let target = body["urls"][0].as_str().unwrap_or_default().to_owned();
                    let authorized = authorization.as_deref() == Some("Bearer synthetic-token");
                    recorded
                        .lock()
                        .unwrap()
                        .push((content_type, authorization, body));
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if target.ends_with("/auth-required") && !authorized {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"detail": "Not authenticated"})),
                        )
                            .into_response();
                    }
                    if target.ends_with("/error") {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"detail": "boom"})),
                        )
                            .into_response();
                    }
                    if target.ends_with("/failed") {
                        return axum::Json(json!({"success": false, "results": []}))
                            .into_response();
                    }
                    if target.ends_with("/blocked") {
                        return axum::Json(json!({"success": true, "results": [{
                            "url": target, "redirected_url": target, "success": false,
                            "error_message": "blocked by anti-bot protection",
                            "markdown": null
                        }]}))
                        .into_response();
                    }
                    if target.ends_with("/redirect-private") {
                        return axum::Json(json!({"success": true, "results": [{
                            "url": target, "redirected_url": "http://192.168.1.1/admin",
                            "success": true,
                            "markdown": {"raw_markdown": "internal secret",
                                         "fit_markdown": "internal secret"}
                        }]}))
                        .into_response();
                    }
                    if target.ends_with("/redirect-private-failed") {
                        return axum::Json(json!({"success": true, "results": [{
                            "url": target, "redirected_url": "http://10.0.0.5/",
                            "success": false, "error_message": "anti-bot",
                            "markdown": {"raw_markdown": "internal secret",
                                         "fit_markdown": "internal secret"}
                        }]}))
                        .into_response();
                    }
                    if target.ends_with("/redirect-public") {
                        return axum::Json(json!({"success": true, "results": [{
                            "url": target, "redirected_url": "http://1.1.1.1/landing",
                            "success": true,
                            "markdown": {"raw_markdown": "public landing",
                                         "fit_markdown": "public landing"}
                        }]}))
                        .into_response();
                    }
                    axum::Json(json!({"success": true, "results": [{
                        "url": target, "redirected_url": target, "success": true,
                        "markdown": {"raw_markdown": "# Title\n\nHello 🐾 world",
                                     "fit_markdown": "# Title\n\nHello 🐾 world"}
                    }]}))
                    .into_response()
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, log, server)
}

#[tokio::test]
async fn crawl4ai_fetch_posts_markdown_caches_and_partitions_by_service() {
    let (service, recorded, server) = crawl4ai_fixture().await;
    let config = WebConfig {
        allow_private: true,
        fetch: vec![FetchBackend::Crawl4Ai {
            url: service.clone(),
        }],
        ..Default::default()
    };
    let target = "https://example.org/article?page=1#section";
    let first = NetClient::new(&config).unwrap();
    let page = first.fetch(target, 0, 100).await.unwrap();
    assert_eq!(page.url, "https://example.org/article?page=1");
    assert_eq!(page.title, "");
    assert_eq!(page.content, "# Title\n\nHello 🐾 world");
    assert_eq!(page.total_chars, page.content.chars().count());
    assert_eq!(page.next_offset, None);
    {
        let log = recorded.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0.as_deref(), Some("application/json"));
        assert_eq!(
            log[0].2["urls"],
            json!(["https://example.org/article?page=1"])
        );
        assert_eq!(
            log[0].2["crawler_config"]["params"]["markdown_generator"]["params"]["content_filter"]
                ["type"],
            "PruningContentFilter"
        );
    }
    let second = NetClient::new(&config).unwrap();
    assert_eq!(second.fetch(target, 0, 5).await.unwrap().content, "# Tit");
    assert_eq!(recorded.lock().unwrap().len(), 1);
    let (other, other_recorded, other_server) = crawl4ai_fixture().await;
    let other_client = NetClient::new(&WebConfig {
        fetch: vec![FetchBackend::Crawl4Ai { url: other }],
        ..config.clone()
    })
    .unwrap();
    other_client.fetch(target, 0, 5).await.unwrap();
    assert_eq!(other_recorded.lock().unwrap().len(), 1);
    assert_eq!(recorded.lock().unwrap().len(), 1);
    let budgeted = NetClient::new(&WebConfig {
        max_fetches: Some(1),
        ..config.clone()
    })
    .unwrap();
    budgeted.fetch(target, 0, 5).await.unwrap();
    budgeted.fetch(target, 0, 5).await.unwrap();
    assert_eq!(
        budgeted
            .budget
            .fetches
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    server.abort();
    other_server.abort();
}

#[tokio::test]
async fn crawl4ai_errors_name_the_backend_and_never_fall_back_or_cache() {
    let (service, recorded, server) = crawl4ai_fixture().await;
    let client = NetClient::new(&WebConfig {
        allow_private: true,
        fetch: vec![FetchBackend::Crawl4Ai { url: service }],
        ..Default::default()
    })
    .unwrap();
    for (target, expected) in [
        (
            "https://example.org/error",
            "crawl4ai fetch backend returned HTTP 500",
        ),
        (
            "https://example.org/failed",
            "crawl4ai fetch backend reported a failed crawl",
        ),
        (
            "https://example.org/blocked",
            "crawl4ai fetch backend could not crawl the page: blocked by anti-bot protection",
        ),
    ] {
        let error = client.fetch(target, 0, 5).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    assert!(
        client
            .fetch("https://example.org/error", 0, 5)
            .await
            .is_err()
    );
    assert_eq!(recorded.lock().unwrap().len(), 4);
    server.abort();
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let down = NetClient::new(&WebConfig {
        allow_private: true,
        fetch: vec![FetchBackend::Crawl4Ai {
            url: format!("http://127.0.0.1:{port}"),
        }],
        ..Default::default()
    })
    .unwrap();
    let error = down
        .fetch("https://example.org/article", 0, 5)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.ends_with(": crawl4ai fetch backend is unreachable"),
        "{error}"
    );
}

#[tokio::test]
async fn crawl4ai_checks_target_addresses_but_exempts_the_service() {
    let (service, recorded, server) = crawl4ai_fixture().await;
    let client = NetClient::new(&WebConfig {
        fetch: vec![FetchBackend::Crawl4Ai { url: service }],
        ..Default::default()
    })
    .unwrap();
    let error = client
        .fetch("http://127.0.0.1:9/private", 0, 5)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("prohibited address"), "{error}");
    assert!(recorded.lock().unwrap().is_empty());
    let page = client.fetch("http://8.8.8.8/doc", 0, 5).await.unwrap();
    assert_eq!(page.content, "# Tit");
    assert_eq!(recorded.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn crawl4ai_drops_content_from_redirects_to_internal_addresses() {
    let (service, recorded, server) = crawl4ai_fixture().await;
    let client = NetClient::new(&WebConfig {
        fetch: vec![FetchBackend::Crawl4Ai {
            url: service.clone(),
        }],
        ..Default::default()
    })
    .unwrap();
    for target in [
        "http://8.8.8.8/redirect-private",
        "http://8.8.8.8/redirect-private-failed",
    ] {
        let error = client.fetch(target, 0, 100).await.unwrap_err().to_string();
        assert!(
            error.ends_with(": crawl4ai fetch backend followed a redirect to a prohibited address"),
            "{error}"
        );
        assert!(!error.contains("internal secret"));
    }
    assert!(
        client
            .fetch("http://8.8.8.8/redirect-private", 0, 100)
            .await
            .is_err()
    );
    assert_eq!(recorded.lock().unwrap().len(), 3);
    let page = client
        .fetch("http://8.8.8.8/redirect-public", 0, 100)
        .await
        .unwrap();
    assert_eq!(page.url, "http://1.1.1.1/landing");
    assert_eq!(page.content, "public landing");
    let permissive = NetClient::new(&WebConfig {
        allow_private: true,
        fetch: vec![FetchBackend::Crawl4Ai { url: service }],
        ..Default::default()
    })
    .unwrap();
    let page = permissive
        .fetch("http://8.8.8.8/redirect-private", 0, 100)
        .await
        .unwrap();
    assert_eq!(page.url, "http://192.168.1.1/admin");
    assert_eq!(page.content, "internal secret");
    server.abort();
}

#[tokio::test]
async fn crawl4ai_sends_bearer_token_only_when_supplied() {
    let (service, recorded, server) = crawl4ai_fixture().await;
    let client = NetClient::new(&WebConfig {
        allow_private: true,
        fetch: vec![FetchBackend::Crawl4Ai {
            url: service.clone(),
        }],
        ..Default::default()
    })
    .unwrap();
    let target = checked_url("https://example.org/auth-required").unwrap();
    let error = client
        .crawl4ai_page(&service, &target, None)
        .await
        .err()
        .expect("the unauthenticated request must fail")
        .to_string();
    assert_eq!(error, "crawl4ai fetch backend returned HTTP 401");
    let page = client
        .crawl4ai_page(&service, &target, Some("synthetic-token"))
        .await
        .unwrap();
    assert_eq!(page.body, "# Title\n\nHello 🐾 world".as_bytes());
    {
        let log = recorded.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].1, None);
        assert_eq!(log[1].1.as_deref(), Some("Bearer synthetic-token"));
    }
    assert!(non_blank_token(Some("   ".into())).is_none());
    assert_eq!(
        non_blank_token(Some("synthetic-token".into())).as_deref(),
        Some("synthetic-token")
    );
    server.abort();
}
