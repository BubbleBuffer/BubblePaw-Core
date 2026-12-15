use super::*;
use crate::http_guard::checked_url;
use crate::search::{parse_ddg, parse_json_search};
use axum::{Router, routing::get};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl Gate {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
    async fn pause_if_armed(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }
}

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
        let searched: Value = serde_json::from_str(
            &registry
                .get_host("web_search")
                .unwrap()
                .invoke(context(), json!({"query":"second root cache fixture"}))
                .await
                .unwrap()
                .body(),
        )
        .unwrap();
        assert_eq!(searched["results"][0]["id"], "s1");
        let fetched: Value = serde_json::from_str(
            &registry
                .get_host("web_fetch")
                .unwrap()
                .invoke(context(), json!({"id":"s1"}))
                .await
                .unwrap()
                .body(),
        )
        .unwrap();
        assert_eq!(fetched["source"]["url"], page_url);
        assert_eq!(fetched["source"]["title"], "Saved lead title");
        let query = json!({"id":"s1","query":"platypus aqueduct","top_k":1});
        let ranked: Value = serde_json::from_str(
            &registry
                .get_host("web_fetch")
                .unwrap()
                .invoke(context(), query.clone())
                .await
                .unwrap()
                .body(),
        )
        .unwrap();
        assert_eq!(ranked["passages"][0]["number"], 7);
        let repeated: Value = serde_json::from_str(
            &registry
                .get_host("web_fetch")
                .unwrap()
                .invoke(context(), query)
                .await
                .unwrap()
                .body(),
        )
        .unwrap();
        assert_eq!(repeated["passages"], ranked["passages"]);
        if let Some(original) = &original_passages {
            assert_eq!(&ranked["passages"], original);
        }
        original_passages = Some(ranked["passages"].clone());
        assert_eq!(
            (
                searches.load(Ordering::Relaxed),
                fetches.load(Ordering::Relaxed)
            ),
            (1, 1)
        );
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
    Arc<Gate>,
    tokio::task::JoinHandle<()>,
) {
    let fetches = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Gate::default());
    let fetch_counter = fetches.clone();
    let search_counter = searches.clone();
    let fetch_gate = gate.clone();
    let search_gate = gate.clone();
    let app = Router::new()
        .route(
            "/{page}",
            get(move || {
                let count = fetch_counter.clone();
                let gate = fetch_gate.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    gate.pause_if_armed().await;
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
                    let gate = search_gate.clone();
                    async move {
                        count.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(query["q"], "cache fixture");
                        gate.pause_if_armed().await;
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
    (url, fetches, searches, gate, server)
}

#[tokio::test]
async fn fetch_cache_singleflight_pagination_budget_and_policy_partition() {
    let (base, fetches, _, gate, server) = counted_fixture().await;
    let config = WebConfig {
        allow_private: true,
        max_fetches: Some(1),
        ..Default::default()
    };
    let first = NetClient::new(&config).unwrap();
    let clone = first.clone();
    let url = format!("{base}/one");
    gate.arm();
    let a = tokio::spawn({
        let c = first.clone();
        let u = url.clone();
        async move { c.fetch(&u, 0, 1).await }
    });
    gate.entered.notified().await;
    let b = tokio::spawn({
        let c = clone.clone();
        let u = url.clone();
        async move { c.fetch(&u, 1, 2).await }
    });
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    gate.release.notify_one();
    assert_eq!(a.await.unwrap().unwrap().content, "a");
    assert_eq!(b.await.unwrap().unwrap().content, "🐾b");
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    assert_eq!(first.budget.fetches.load(Ordering::Relaxed), 1);

    // Cached fragment hit costs neither network nor budget; miss past limit is rejected.
    assert_eq!(
        clone
            .fetch(&format!("{url}#fragment"), 3, 20)
            .await
            .unwrap()
            .content,
        "cé"
    );
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    assert!(
        first
            .fetch(&format!("{base}/two"), 0, 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("fetch budget exhausted (limit 1)")
    );
    assert_eq!(fetches.load(Ordering::Relaxed), 1);

    // Fresh handle hits shared cache; unbudgeted second hits /two; restricted policy cannot reuse permissive cache.
    let fresh = NetClient::new(&WebConfig {
        max_fetches: None,
        ..config
    })
    .unwrap();
    fresh.fetch(&url, 0, 1).await.unwrap();
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    fresh.fetch(&format!("{base}/two"), 0, 1).await.unwrap();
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
        allow_private: true,
        ..Default::default()
    })
    .unwrap();
    disabled.fetch(&url, 0, 1).await.unwrap();
    disabled.fetch(&url, 0, 1).await.unwrap();
    assert_eq!(fetches.load(Ordering::Relaxed), 4);
    server.abort();
}

#[tokio::test]
async fn search_cache_normalizes_partitions_budgets_and_blocks_restricted_redirects() {
    let (base, _, searches, gate, server) = counted_fixture().await;
    let config = WebConfig {
        search: vec![SearchBackend::SearxNg { url: base.clone() }],
        max_searches: Some(1),
        ..Default::default()
    };
    let first = NetClient::new(&config).unwrap();
    let clone = first.clone();
    gate.arm();
    let a = tokio::spawn({
        let c = first.clone();
        async move { c.search(" CACHE  fixture ", 1).await }
    });
    gate.entered.notified().await;
    let b = tokio::spawn({
        let c = clone.clone();
        async move { c.search("cache\nfixture", 2).await }
    });
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    gate.release.notify_one();
    assert_eq!(a.await.unwrap().unwrap().len(), 1);
    assert_eq!(b.await.unwrap().unwrap().len(), 2);
    assert_eq!(searches.load(Ordering::Relaxed), 1);
    assert_eq!(first.budget.searches.load(Ordering::Relaxed), 1);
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

    // Backend identity partitions entries even for the same normalized query.
    let (other, _, other_searches, _, other_server) = counted_fixture().await;
    let other_label = format!("searxng:{other}");
    let other_client = NetClient::new(&WebConfig {
        search: vec![SearchBackend::SearxNg { url: other }],
        max_searches: None,
        ..config
    })
    .unwrap();
    let served = other_client
        .search_served("cache fixture", 2)
        .await
        .unwrap();
    assert_eq!((served.results.len(), served.backend), (2, other_label));
    assert_eq!(other_searches.load(Ordering::Relaxed), 1);
    other_client
        .search_served("cache fixture", 1)
        .await
        .unwrap();
    assert_eq!(other_searches.load(Ordering::Relaxed), 1);
    server.abort();
    other_server.abort();

    // Permissive search cache does not bypass restricted redirect policy.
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
    let redir_cfg = WebConfig {
        search: vec![SearchBackend::SearxNg {
            url: format!("http://{}", listener.local_addr().unwrap()),
        }],
        allow_private: true,
        ..Default::default()
    };
    let redir_server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let allowed = NetClient::new(&redir_cfg).unwrap();
    assert_eq!(
        allowed.search("redirect fixture", 1).await.unwrap().len(),
        1
    );
    let restricted = NetClient::new(&WebConfig {
        allow_private: false,
        ..redir_cfg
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
    redir_server.abort();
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
    assert_eq!(
        (
            results[0].url.as_str(),
            results[0].title.as_str(),
            results[0].snippet.as_str()
        ),
        (
            "https://example.com/one",
            "One & Two",
            "A supporting snippet."
        )
    );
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
    assert_eq!(
        (results[0].title.as_str(), results[0].snippet.as_str()),
        ("Brave fixture", "Fixture description")
    );
    server.abort();
}
