//! Explicit one-request live checks; never contacted by ordinary workspace tests.
use bubblepaw_runner::net::{FetchBackend, NetClient, SearchBackend, WebConfig};

fn live(var: &str) -> String {
    std::env::var(var).unwrap_or_else(|_| panic!("set {var} to run this live test"))
}

#[tokio::test]
#[ignore = "Makes one public DuckDuckGo search; run only after approval"]
async fn live_ddg_search() {
    assert!(
        !NetClient::new(&WebConfig::default())
            .unwrap()
            .search("Rust programming language official", 3)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "Runs the SearXNG-then-DuckDuckGo chain; set BUBBLEPAW_LIVE_SEARXNG_URL and run only after approval"]
async fn live_search_fallback_chain() {
    let cfg = WebConfig {
        search: vec![
            SearchBackend::SearxNg {
                url: live("BUBBLEPAW_LIVE_SEARXNG_URL"),
            },
            SearchBackend::DuckDuckGo,
        ],
        ..Default::default()
    };
    let served = NetClient::new(&cfg)
        .unwrap()
        .search_served("Rust programming language official", 3)
        .await
        .unwrap();
    assert!(served.backend.starts_with("searxng:") && !served.results.is_empty());
}

#[tokio::test]
#[ignore = "Fetches https://example.com/ through Crawl4AI-then-direct; set BUBBLEPAW_LIVE_CRAWL4AI_URL and run only after approval"]
async fn live_fetch_fallback_chain() {
    let cfg = WebConfig {
        fetch: vec![
            FetchBackend::Crawl4Ai {
                url: live("BUBBLEPAW_LIVE_CRAWL4AI_URL"),
            },
            FetchBackend::Direct,
        ],
        ..Default::default()
    };
    let page = NetClient::new(&cfg)
        .unwrap()
        .fetch("https://example.com/", 0, 2_000)
        .await
        .unwrap();
    assert!(page.backend.starts_with("crawl4ai:") && !page.content.trim().is_empty());
}
