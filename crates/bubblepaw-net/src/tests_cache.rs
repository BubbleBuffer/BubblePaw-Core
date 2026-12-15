use super::*;
use crate::http_guard::checked_url;
use crate::search::{parse_ddg, parse_json_search};
use axum::{Router, routing::get};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn second_root_reuses_cache_and_preserves_query_passage_numbers() {
    use bubblepaw_core::CancellationToken;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_data_dir(directory.path()).unwrap();
    let first = store.create_session("first root").unwrap();
    let second = store.create_session("second root").unwrap();
    let fetches = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    let fetch_counter = fetches.clone();
    let search_counter = searches.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let page_url = format!("{base}/page");
    let search_url = page_url.clone();
    let app = Router::new()
        .route(
            "/page",
            get(move || {
                let count = fetch_counter.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    let body: String = (1..=10)
                        .map(|number| {
                            format!(
                                "<h1>Section {number}</h1><p>{}</p>",
                                if number == 7 {
                                    "Platypus aqueduct evidence. ".repeat(50)
                                } else {
                                    "Ordinary explanatory background. ".repeat(50)
                                }
                            )
                        })
                        .collect();
                    (
                        [("content-type", "text/html")],
                        format!("<title>Stable passages</title>{body}"),
                    )
                }
            }),
        )
        .route(
            "/search",
            get(move || {
                let count = search_counter.clone();
                let url = search_url.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    axum::Json(json!({"results":[{"title":"Saved lead title","url":url,"content":"Read the actual source."}]}))
                }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = WebConfig {
        allow_private: true,
        search: vec![SearchBackend::SearxNg { url: base }],
        max_searches: Some(1),
        max_fetches: Some(1),
        ..Default::default()
    };
    let mut original_passages = None;
    for session in [&first.id, &second.id] {
        let mut registry = ToolRegistry::new();
        register_fetch_search_tools_with_store(&mut registry, &config, &store).unwrap();
        let context = || ToolContext {
            session_id: session.clone(),
            run_id: "fixture".into(),
            invocation_id: "source".into(),
            cancellation: CancellationToken::new(),
            extensions: Default::default(),
        };
        let searched = registry
            .get_host("web_search")
            .unwrap()
            .invoke(context(), json!({"query":"second root cache fixture"}))
            .await
            .unwrap();
        let searched: Value = serde_json::from_str(&searched.body()).unwrap();
        assert_eq!(searched["results"][0]["id"], "s1");
        let fetched = registry
            .get_host("web_fetch")
            .unwrap()
            .invoke(context(), json!({"id":"s1"}))
            .await
            .unwrap();
        let fetched: Value = serde_json::from_str(&fetched.body()).unwrap();
        assert_eq!(fetched["source"]["url"], page_url);
        assert_eq!(fetched["source"]["title"], "Saved lead title");
        let query = json!({"id":"s1","query":"platypus aqueduct","top_k":1});
        let ranked = registry
            .get_host("web_fetch")
            .unwrap()
            .invoke(context(), query.clone())
            .await
            .unwrap();
        let ranked: Value = serde_json::from_str(&ranked.body()).unwrap();
        assert_eq!(ranked["passages"][0]["number"], 7);
        let repeated = registry
            .get_host("web_fetch")
            .unwrap()
            .invoke(context(), query)
            .await
            .unwrap();
        let repeated: Value = serde_json::from_str(&repeated.body()).unwrap();
        assert_eq!(repeated["passages"], ranked["passages"]);
        if let Some(original) = &original_passages {
            assert_eq!(&ranked["passages"], original);
        }
        original_passages = Some(ranked["passages"].clone());
        assert_eq!(searches.load(Ordering::Relaxed), 1);
        assert_eq!(fetches.load(Ordering::Relaxed), 1);
    }
    assert!(
        store
            .attachment(&first.id, "web-source:s1")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .attachment(&second.id, "web-source:s1")
            .unwrap()
            .is_some()
    );
    server.abort();
}

async fn counted_fixture() -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let fetches = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    let fetch_counter = fetches.clone();
    let search_counter = searches.clone();
    let app = Router::new()
        .route(
            "/{page}",
            get(move || {
                let count = fetch_counter.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    ([("content-type", "text/plain")], "a🐾bcé")
                }
            }),
        )
        .route(
            "/search",
            get(
                move |axum::extract::Query(query): axum::extract::Query<
                    HashMap<String, String>,
                >| {
                    let count = search_counter.clone();
                    async move {
                        count.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(query["q"], "cache fixture");
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        axum::Json(json!({"results":[
                            {"title":"One","url":"https://example.org/one","content":"One snippet"},
                            {"title":"Two","url":"https://example.org/two","content":"Two snippet"}
                        ]}))
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, fetches, searches, server)
}

#[tokio::test]
async fn shared_fetch_cache_singleflight_pagination_misses_and_policy_partition() {
    let (base, fetches, _, server) = counted_fixture().await;
    let config = WebConfig {
        allow_private: true,
        ..Default::default()
    };
    let first = NetClient::new(&config).unwrap();
    let second = NetClient::new(&config).unwrap();
    let url = format!("{base}/one");
    let (a, b) = tokio::join!(first.fetch(&url, 0, 1), second.fetch(&url, 1, 2));
    assert_eq!(a.unwrap().content, "a");
    assert_eq!(b.unwrap().content, "🐾b");
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    assert_eq!(
        second
            .fetch(&format!("{url}#fragment"), 3, 20)
            .await
            .unwrap()
            .content,
        "cé"
    );
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    second.fetch(&format!("{base}/two"), 0, 1).await.unwrap();
    assert_eq!(fetches.load(Ordering::Relaxed), 2);
    let restricted = NetClient::new(&WebConfig::default()).unwrap();
    assert!(
        restricted
            .fetch(&url, 0, 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("prohibited address")
    );
    assert_eq!(fetches.load(Ordering::Relaxed), 2);
    let disabled = NetClient::new(&WebConfig {
        cache_ttl_secs: 0,
        ..config
    })
    .unwrap();
    disabled.fetch(&url, 0, 1).await.unwrap();
    disabled.fetch(&url, 0, 1).await.unwrap();
    assert_eq!(fetches.load(Ordering::Relaxed), 4);
    server.abort();
}

#[tokio::test]
async fn shared_search_cache_normalizes_queries_and_partitions_backends() {
    let (base, _, searches, server) = counted_fixture().await;
    let config = WebConfig {
        search: vec![SearchBackend::SearxNg { url: base.clone() }],
        ..Default::default()
    };
    let first = NetClient::new(&config).unwrap();
    let second = NetClient::new(&config).unwrap();
    let (a, b) = tokio::join!(
        first.search(" CACHE  fixture ", 1),
        second.search("cache\nfixture", 2)
    );
    assert_eq!(a.unwrap().len(), 1);
    assert_eq!(b.unwrap().len(), 2);
    assert_eq!(searches.load(Ordering::Relaxed), 1);
    second.search("cache fixture", 2).await.unwrap();
    assert_eq!(searches.load(Ordering::Relaxed), 1);
    // Backend identity partitions entries even for the same normalized query.
    let (other, _, other_searches, other_server) = counted_fixture().await;
    let other_label = format!("searxng:{other}");
    let other = NetClient::new(&WebConfig {
        search: vec![SearchBackend::SearxNg { url: other }],
        ..config
    })
    .unwrap();
    let served = other.search_served("cache fixture", 2).await.unwrap();
    assert_eq!(served.results.len(), 2);
    assert_eq!(served.backend, other_label);
    assert_eq!(other_searches.load(Ordering::Relaxed), 1);
    other.search_served("cache fixture", 1).await.unwrap();
    assert_eq!(other_searches.load(Ordering::Relaxed), 1);
    server.abort();
    other_server.abort();
}

#[tokio::test]
async fn cloned_handle_budgets_charge_only_singleflight_leader_and_misses() {
    let (base, fetches, searches, server) = counted_fixture().await;
    let client = NetClient::new(&WebConfig {
        allow_private: true,
        search: vec![SearchBackend::SearxNg { url: base.clone() }],
        max_fetches: Some(1),
        max_searches: Some(1),
        ..Default::default()
    })
    .unwrap();
    let clone = client.clone();
    let url = format!("{base}/one");
    let (a, b) = tokio::join!(client.fetch(&url, 0, 1), clone.fetch(&url, 0, 1));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    let error = client
        .fetch(&format!("{base}/two"), 0, 1)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("fetch budget exhausted (limit 1)"));
    client.search("cache fixture", 1).await.unwrap();
    clone.search("cache fixture", 2).await.unwrap();
    assert_eq!(searches.load(Ordering::Relaxed), 1);
    assert!(
        clone
            .search("different query", 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("search budget exhausted (limit 1)")
    );
    let fresh = NetClient::new(&client.config).unwrap();
    fresh.fetch(&url, 0, 1).await.unwrap();
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    assert_eq!(client.budget.fetches.load(Ordering::Relaxed), 1);
    assert_eq!(client.budget.searches.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn permissive_search_cache_does_not_bypass_restricted_redirect_policy() {
    let app = Router::new()
        .route(
            "/search",
            get(|| async { axum::response::Redirect::temporary("/page") }),
        )
        .route(
            "/page",
            get(|| async {
                axum::Json(json!({"results":[
                    {"title":"Fixture","url":"https://example.org/","content":"Fixture"}
                ]}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = WebConfig {
        search: vec![SearchBackend::SearxNg {
            url: format!("http://{}", listener.local_addr().unwrap()),
        }],
        allow_private: true,
        ..Default::default()
    };
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let allowed = NetClient::new(&config).unwrap();
    assert_eq!(
        allowed.search("redirect fixture", 1).await.unwrap().len(),
        1
    );
    let restricted = NetClient::new(&WebConfig {
        allow_private: false,
        ..config
    })
    .unwrap();
    assert!(
        restricted
            .search("redirect fixture", 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("prohibited address")
    );
    server.abort();
}

#[tokio::test]
async fn ddg_and_brave_parsers_read_local_http_fixtures_without_real_key() {
    let app = Router::new()
        .route("/ddg",get(|| async { r#"<div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fone&amp;rut=ignored">One &amp; Two</a><a class="result__snippet">A <b>supporting</b> snippet.</a></div><div><a href='https://example.org/two' class='result__a'>Second</a><div class='result__snippet'>Second snippet</div></div>"# }))
        .route("/brave",get(|headers:axum::http::HeaderMap| async move {
            assert_eq!(headers.get("X-Subscription-Token").unwrap(),"synthetic-fixture-key");
            axum::Json(json!({"web":{"results":[{"title":"Brave fixture","url":"https://example.org/brave","description":"Fixture description"}]}}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = NetClient::new(&WebConfig {
        allow_private: true,
        ..Default::default()
    })
    .unwrap();
    let page = client
        .get(checked_url(&format!("{base}/ddg")).unwrap(), false, None)
        .await
        .unwrap();
    let results = parse_ddg(&String::from_utf8(page.body).unwrap(), 8).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url, "https://example.com/one");
    assert_eq!(results[0].title, "One & Two");
    assert_eq!(results[0].snippet, "A supporting snippet.");
    assert_eq!(results[1].url, "https://example.org/two");
    let page = client
        .get(
            checked_url(&format!("{base}/brave")).unwrap(),
            false,
            Some("synthetic-fixture-key"),
        )
        .await
        .unwrap();
    let results = parse_json_search(&page.body, true, 8).unwrap();
    assert_eq!(results[0].title, "Brave fixture");
    assert_eq!(results[0].snippet, "Fixture description");
    server.abort();
}
