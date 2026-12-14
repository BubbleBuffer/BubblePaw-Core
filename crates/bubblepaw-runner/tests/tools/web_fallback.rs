//! Ordered backend fallback for web_search and web_fetch, against local HTTP mocks only.
#[allow(unused_imports)]
use crate::http_server;
use axum::{
    Router,
    body::Body,
    http::Response,
    routing::{get, post},
};
use bubblepaw_runner::net::{FetchBackend, NetClient, SearchBackend, WebConfig};
use http_server::serve;
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinHandle;

struct Srv(String, JoinHandle<()>);
impl Drop for Srv {
    fn drop(&mut self) {
        self.1.abort();
    }
}
const JSON: &[(&str, &str)] = &[("content-type", "application/json")];

fn reply(status: u16, headers: &[(&str, &str)], body: String) -> Response<Body> {
    let mut b = Response::builder().status(status);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body)).unwrap()
}
async fn srv(
    is_post: bool,
    path: &'static str,
    status: u16,
    hdrs: &'static [(&'static str, &'static str)],
    body: String,
) -> (Srv, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hc = hits.clone();
    let h = move || {
        let (hits, body) = (hc.clone(), body.clone());
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            reply(status, hdrs, body)
        }
    };
    let r = if is_post {
        Router::new().route(path, post(h))
    } else {
        Router::new().route(path, get(h))
    };
    let (u, t) = serve(r).await;
    (Srv(u, t), hits)
}
fn client(
    search: Vec<SearchBackend>,
    fetch: Vec<FetchBackend>,
    max_s: Option<usize>,
    max_f: Option<usize>,
) -> NetClient {
    let mut cfg = WebConfig {
        allow_private: true,
        max_searches: max_s,
        max_fetches: max_f,
        ..Default::default()
    };
    if !search.is_empty() {
        cfg.search = search;
    }
    if !fetch.is_empty() {
        cfg.fetch = fetch;
    }
    NetClient::new(&cfg).unwrap()
}
fn searx(u: &str) -> SearchBackend {
    SearchBackend::SearxNg { url: u.to_owned() }
}

#[tokio::test]
async fn search_fallback_budget_empty_brave_and_cooldown() {
    let (a, _) = srv(false, "/search", 500, &[], String::new()).await;
    let (empty, _) = srv(
        false,
        "/search",
        200,
        JSON,
        json!({"results":[]}).to_string(),
    )
    .await;
    let ok = json!({"results":[{"title":"C","url":"https://example.com/s","content":"snip"}]});
    let (c, _) = srv(false, "/search", 200, JSON, ok.to_string()).await;
    let backends = vec![
        SearchBackend::Brave {
            api_key: String::new(),
        },
        searx(&a.0),
        searx(&empty.0),
        searx(&c.0),
    ];
    let budgeted = client(backends, vec![], Some(1), None);
    let served = budgeted.search_served("fallback", 8).await.unwrap();
    assert!(served.backend == format!("searxng:{}", c.0) && served.results[0].title == "C");
    assert!(
        budgeted
            .search_served("again", 8)
            .await
            .unwrap_err()
            .to_string()
            .contains("web search budget exhausted (limit 1)")
    );

    let (r, hits_r) = srv(
        false,
        "/search",
        429,
        &[("retry-after", "1")],
        String::new(),
    )
    .await;
    let cd = client(vec![searx(&r.0), searx(&c.0)], vec![], None, None);
    cd.search_served("1", 8).await.unwrap();
    cd.search_served("2", 8).await.unwrap();
    assert_eq!(hits_r.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    cd.search_served("3", 8).await.unwrap();
    assert_eq!(hits_r.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fetch_fallback_challenge_budget_and_cooldown_isolation() {
    let (x, _) = srv(true, "/crawl", 500, &[], String::new()).await;
    let chall = json!({"success":true,"results":[{"success":true,"markdown":{"fit_markdown":"Just a moment... cf-challenge"}}]});
    let (y, _) = srv(true, "/crawl", 200, JSON, chall.to_string()).await;
    let hits_t = Arc::new(AtomicUsize::new(0));
    let ct = hits_t.clone();
    let app = Router::new()
        .route(
            "/page",
            get(|| async {
                reply(
                    200,
                    &[("content-type", "text/html")],
                    "<html><title>Direct</title><body><p>Direct body</p></body></html>".into(),
                )
            }),
        )
        .route(
            "/limited",
            get(move || {
                let c = ct.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    reply(429, &[], String::new())
                }
            }),
        );
    let (du, dt) = serve(app).await;
    let d = Srv(du, dt);
    let c = client(
        vec![],
        vec![
            FetchBackend::Crawl4Ai { url: x.0.clone() },
            FetchBackend::Crawl4Ai { url: y.0.clone() },
            FetchBackend::Direct,
        ],
        None,
        Some(1),
    );
    let page = format!("{}/page", d.0);
    let f = c.fetch(&page, 0, 20_000).await.unwrap();
    assert!(f.backend == "direct" && f.title == "Direct" && f.content.contains("Direct body"));
    assert!(
        c.fetch(&format!("{page}?second=1"), 0, 20_000)
            .await
            .unwrap_err()
            .to_string()
            .contains("web fetch budget exhausted (limit 1)")
    );

    let (l, hits_l) = srv(true, "/crawl", 429, &[("retry-after", "60")], String::new()).await;
    let cd = client(
        vec![],
        vec![
            FetchBackend::Crawl4Ai { url: l.0.clone() },
            FetchBackend::Direct,
        ],
        None,
        None,
    );
    let page2 = format!("{page}?cd=1");
    assert_eq!(cd.fetch(&page2, 0, 20_000).await.unwrap().backend, "direct");
    assert_eq!(cd.fetch(&page2, 0, 20_000).await.unwrap().backend, "direct");
    assert_eq!(hits_l.load(Ordering::SeqCst), 1);

    let direct = client(vec![], vec![FetchBackend::Direct], None, None);
    for n in 1..=2 {
        assert!(
            direct
                .fetch(&format!("{}/limited?n={n}", d.0), 0, 20_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("HTTP 429")
        );
    }
    assert_eq!(hits_t.load(Ordering::SeqCst), 2);
}
