use super::*;
use crate::client::ReadablePage;
use crate::http_guard::public_ip;
use crate::passages;
use crate::sources::Source;
use axum::{Router, routing::get};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn crawl_credentials_belong_to_the_request_environment() {
    let config = WebConfig {
        fetch: vec![FetchBackend::Crawl4Ai {
            url: "https://example.test".into(),
        }],
        ..Default::default()
    };
    let client = NetBackendSnapshot::from_config_with_env(Some(&config), &|name| {
        (name == "CRAWL4AI_API_TOKEN").then(|| "client-token".into())
    })
    .unwrap();
    let absent = NetBackendSnapshot::from_config_with_env(Some(&config), &|_| None).unwrap();
    assert_eq!(client.crawl4ai_token.as_deref(), Some("client-token"));
    assert!(absent.crawl4ai_token.is_none());
}

#[test]
fn live_backend_debug_never_contains_credentials() {
    let snapshot = NetBackendSnapshot {
        search: vec![SearchBackend::Brave {
            api_key: "fixture-private-search-key".into(),
        }],
        fetch: vec![FetchBackend::Direct],
        cooldown_secs: 300,
        crawl4ai_token: Some("fixture-private-crawl-token".into()),
    };
    let debug = format!("{snapshot:?}");
    assert!(!debug.contains("fixture-private-search-key"));
    assert!(!debug.contains("fixture-private-crawl-token"));
    assert!(debug.contains("crawl4ai_token_configured: true"));
}

#[test]
fn live_backend_prepare_rejects_invalid_brave_header_without_the_key() {
    let config = WebConfig {
        search: vec![SearchBackend::Brave {
            api_key: "fixture-private-key\ninvalid".into(),
        }],
        ..Default::default()
    };
    let error = NetBackendSnapshot::from_config(Some(&config)).unwrap_err();
    assert_eq!(error.to_string(), "invalid Brave API key header");
}

#[test]
fn conservative_public_address_rules() {
    for ip in [
        "0.0.0.0",
        "127.0.0.1",
        "10.2.3.4",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.100.100.200",
        "224.0.0.1",
        "::",
        "::1",
        "fd00::1",
        "fe80::1",
        "fec0::1",
        "::ffff:127.0.0.1",
        "64:ff9b::a9fe:a9fe",
        "2002:7f00:1::",
        "2001::7f00:1",
    ] {
        assert!(!public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "8.8.8.8",
        "1.1.1.1",
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
    ] {
        assert!(public_ip(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn configuration_defaults_and_debug_redaction() {
    let config: WebConfig = serde_json::from_str("{}").unwrap();
    assert!(config.expose.fetch && config.expose.search);
    assert!(!config.allow_private);
    assert_eq!(config.cache_ttl_secs, 86_400);
    assert_eq!((config.max_searches, config.max_fetches), (None, None));
    assert_eq!(config.cache_max_bytes, 64 * 1024 * 1024);
    let config = WebConfig {
        search: vec![SearchBackend::Brave {
            api_key: "synthetic-key-never-print".into(),
        }],
        ..config
    };
    assert!(!format!("{config:?}").contains("synthetic-key-never-print"));
    let backend: SearchBackend =
        serde_json::from_str(r#"{"backend":"searx_ng","url":"http://127.0.0.1:1"}"#).unwrap();
    assert!(matches!(backend, SearchBackend::SearxNg { .. }));
}

#[test]
fn final_reply_bounds_include_escaped_source_and_search_metadata() {
    let content = "\"🐾\\\n".repeat(20_000);
    let page = ReadablePage {
        url: "https://example.org/".into(),
        title: "\"🐾".repeat(500),
        total_chars: content.chars().count(),
        passages: passages::split(&content),
        content: content.clone(),
    };
    let source = Source {
        id: "s123456".into(),
        url: format!("https://example.org/{}", "long".repeat(1000)),
        title: page.title.clone(),
        backend: "direct".into(),
    };
    let mut result = FetchResult {
        id: Some(source.id.clone()),
        source: Some(source),
        url: page.url,
        title: page.title,
        backend: "direct".into(),
        total_chars: page.total_chars,
        content,
        passages: page.passages,
        next_offset: None,
    };
    bound_fetch_reply(&mut result, 0, false).unwrap();
    assert!(serde_json::to_vec(&result).unwrap().len() <= RESULT_LIMIT);
    assert_eq!(result.next_offset, Some(result.content.chars().count()));
    assert_eq!(
        result.passages.last().unwrap().end_offset,
        result.next_offset.unwrap()
    );
    let mut search = SearchOutcome {
        backend: "backend".repeat(1000),
        results: (0..20)
            .map(|n| SearchResult {
                id: Some(format!("s{n}")),
                title: "\"🐾".repeat(500),
                url: "https://example.org/".into(),
                snippet: "\\\n🐾".repeat(1000),
                published_at: Some("2026-10-18".into()),
            })
            .collect(),
    };
    bounded_search_outcome(&mut search).unwrap();
    assert!(serde_json::to_vec(&search).unwrap().len() <= RESULT_LIMIT);
    assert!(!search.results.is_empty());
}

#[tokio::test]
async fn fifty_store_aware_fetches_measure_cache_record_and_pagination_writes() {
    use bubblepaw_core::CancellationToken;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_data_dir(directory.path()).unwrap();
    let session = store.create_session("cache measurement").unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let app = Router::new().route(
        "/{page}",
        get(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                (
                    [("content-type", "text/html")],
                    format!(
                        "<title>Cache evidence</title><h1>Measured source</h1><p>{}</p>",
                        "Readable paragraph with supporting fixture evidence. ".repeat(200)
                    ),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = NetClient::with_store(
        &WebConfig {
            allow_private: true,
            ..Default::default()
        },
        &store,
    )
    .unwrap();
    let tool = NetTool {
        client: client.clone(),
        search: false,
    };
    let before = store.storage_stats().unwrap();
    let context = || ToolContext {
        session_id: session.id.clone(),
        run_id: "fixture".into(),
        invocation_id: "fetch".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    };
    let mut maximum_wal = 0;
    for index in 0..50 {
        let reply = tool
            .invoke(
                context(),
                json!({"url":format!("{base}/p{index}"),"max_chars":100}),
            )
            .await
            .unwrap();
        assert!(reply.text_has(&format!("\"id\":\"s{}\"", index + 1)));
        maximum_wal = maximum_wal.max(client.cache.measurements().unwrap().2);
    }
    let stats = client.cache.measurements().unwrap();
    let cached = rusqlite::Connection::open(client.cache.path()).unwrap();
    let payload: Vec<u8> = cached
        .query_row("SELECT payload FROM responses LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let payload = String::from_utf8(payload).unwrap();
    assert!(payload.contains("passages") && payload.contains("Readable paragraph"));
    assert!(
        !payload.contains("<h1>")
            && !payload.contains("<p>")
            && !payload.contains("\"id\"")
            && !payload.contains(&session.id)
    );
    drop(cached);
    let record = store.storage_stats().unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 50);
    assert_eq!(stats.3, 50);
    assert_eq!(
        record.chat_transaction_count - before.chat_transaction_count,
        50
    );
    for index in 1..=50 {
        tool.invoke(
            context(),
            json!({"id":format!("s{index}"),"offset":100,"max_chars":100}),
        )
        .await
        .unwrap();
    }
    assert_eq!(hits.load(Ordering::Relaxed), 50);
    assert_eq!(client.cache.measurements().unwrap().3, 50);
    assert_eq!(
        store.storage_stats().unwrap().chat_transaction_count,
        record.chat_transaction_count
    );
    client.checkpoint_cache().unwrap();
    let after = client.cache.measurements().unwrap();
    assert!(after.1 <= after.0 as u64 + 256 * 1024);
    assert_eq!(after.2, 0);
    drop(tool);
    drop(client);
    drop(store);
    let cache_path = directory.path().join("web-cache.db");
    std::fs::remove_file(&cache_path).unwrap();
    let reopened = Store::open_data_dir(directory.path()).unwrap();
    let replacement = NetClient::with_store(
        &WebConfig {
            allow_private: true,
            ..Default::default()
        },
        &reopened,
    )
    .unwrap();
    let tool = NetTool {
        client: replacement,
        search: false,
    };
    let reply = tool
        .invoke(context(), json!({"id":"s7","max_chars":100}))
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(&reply.body()).unwrap();
    assert_eq!(reply["id"], "s7");
    assert_eq!(reply["source"]["url"], format!("{base}/p6"));
    assert_eq!(hits.load(Ordering::Relaxed), 51);
    server.abort();
}
