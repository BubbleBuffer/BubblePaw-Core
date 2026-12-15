//! Client handle, cache lookup/insert helpers, and public fetch/search entry points.
use crate::cache::SqliteCache;
use crate::config::{
    FetchBackend, FetchResult, LiveNetConfigFn, NetBackendSnapshot, SearchBackend, SearchOutcome,
    SearchResult, WebConfig,
};
use crate::fetch::bounded_search_outcome;
use crate::http_guard::{checked_url, crawl4ai_token, html_content};
use crate::passages::{self, Passage};
use crate::search::bounded_search;
use crate::sources::SourceStore;
use crate::{BODY_LIMIT, RESULT_LIMIT};
use anyhow::{Result, anyhow, bail, ensure};
use bubblepaw_core::Store;
use reqwest::header;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Clone)]
pub struct NetClient {
    pub(crate) config: WebConfig,
    pub(crate) live: Option<LiveNetConfigFn>,
    pub(crate) backend_snapshot: Option<Arc<NetBackendSnapshot>>,
    pub(crate) budget: Arc<Budget>,
    pub(crate) cache: SqliteCache,
    pub(crate) sources: Option<SourceStore>,
}

#[derive(Default)]
pub(crate) struct Budget {
    pub(crate) searches: AtomicUsize,
    pub(crate) fetches: AtomicUsize,
}

#[derive(Clone)]
pub(crate) struct Page {
    pub(crate) url: reqwest::Url,
    pub(crate) media_type: String,
    pub(crate) body: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ReadablePage {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) content: String,
    pub(crate) passages: Vec<Passage>,
    pub(crate) total_chars: usize,
}
impl ReadablePage {
    pub(crate) fn convert(page: Page) -> Result<Self> {
        let text = String::from_utf8_lossy(&page.body);
        let (title, content) = if matches!(
            page.media_type.as_str(),
            "text/html" | "application/xhtml+xml"
        ) {
            html_content(&text)?
        } else if page.media_type.starts_with("text/")
            || page.media_type == "application/json"
            || page.media_type.ends_with("+json")
        {
            (String::new(), text.into_owned())
        } else {
            bail!("unsupported web content type");
        };
        let passages = passages::split(&content);
        let total_chars = content.chars().count();
        Ok(Self {
            url: page.url.to_string(),
            title,
            content,
            passages,
            total_chars,
        })
    }
}

/// The fields of Crawl4AI's `/crawl` reply that the harness uses.
#[derive(Deserialize)]
pub(crate) struct CrawlReply {
    pub(crate) success: bool,
    #[serde(default)]
    pub(crate) results: Vec<CrawlResultReply>,
}
#[derive(Deserialize)]
pub(crate) struct CrawlResultReply {
    pub(crate) success: bool,
    #[serde(default)]
    pub(crate) redirected_url: Option<String>,
    #[serde(default)]
    pub(crate) error_message: Option<String>,
    #[serde(default)]
    pub(crate) markdown: Option<CrawlMarkdownReply>,
}
#[derive(Deserialize)]
pub(crate) struct CrawlMarkdownReply {
    #[serde(default)]
    pub(crate) fit_markdown: Option<String>,
}

// Versioned keys partition backend, address policy and user agent. IDs never
// enter shared cache payloads.
#[derive(Serialize)]
struct CacheKey<'a> {
    version: u8,
    kind: &'a str,
    target: &'a str,
    allow_private: bool,
    user_agent: &'a str,
}

#[allow(deprecated)] // fetch_update supports the workspace's Rust 1.88 MSRV.
pub(crate) fn spend(counter: &AtomicUsize, limit: Option<usize>, name: &str) -> Result<()> {
    let Some(limit) = limit else {
        return Ok(());
    };
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used < limit).then(|| used + 1)
        })
        .map(|_| ())
        .map_err(|_| anyhow!("web {name} budget exhausted (limit {limit})"))
}

impl NetClient {
    pub fn new(config: &WebConfig) -> Result<Self> {
        ensure!(
            config.max_searches != Some(0),
            "web max_searches must be positive"
        );
        ensure!(
            config.max_fetches != Some(0),
            "web max_fetches must be positive"
        );
        ensure!(
            config.cache_max_bytes > 0,
            "web cache_max_bytes must be positive"
        );
        header::HeaderValue::from_str(&config.user_agent)
            .map_err(|_| anyhow!("invalid web user agent"))?;
        ensure!(
            !config.search.is_empty(),
            "web search needs at least one backend"
        );
        ensure!(
            !config.fetch.is_empty(),
            "web fetch needs at least one backend"
        );
        for backend in &config.search {
            if let SearchBackend::DeepSeek { base_url, .. } = backend {
                checked_url(base_url)?;
            }
            if let SearchBackend::SearxNg { url } = backend {
                checked_url(url)?;
            }
        }
        for backend in &config.fetch {
            if let FetchBackend::Crawl4Ai { url } = backend {
                checked_url(url)?;
            }
        }
        let cache = SqliteCache::temporary_shared()?;
        cache.enforce_limit(config.cache_max_bytes)?;
        Ok(Self {
            config: config.clone(),
            live: None,
            backend_snapshot: None,
            budget: Arc::new(Budget::default()),
            cache,
            sources: None,
        })
    }

    /// Bind the cache to host data_dir and persist source IDs in root chats.
    pub fn with_store(config: &WebConfig, store: &Store) -> Result<Self> {
        let mut client = Self::new(config)?;
        if let Some(directory) = store.data_dir() {
            client.cache = SqliteCache::open(directory.join("web-cache.db"))?;
            client.cache.enforce_limit(config.cache_max_bytes)?;
        }
        client.sources = Some(SourceStore::new(store));
        Ok(client)
    }

    /// Keep the existing cache, source IDs and miss budgets across backend updates.
    pub fn with_store_live(
        config: &WebConfig,
        store: &Store,
        live: LiveNetConfigFn,
    ) -> Result<Self> {
        let mut client = Self::with_store(config, store)?;
        client.live = Some(live);
        Ok(client)
    }

    fn request_client(&self) -> Self {
        let mut client = self.clone();
        if let Some(live) = &self.live {
            let update = live();
            client.config.search = update.net.search.clone();
            client.config.fetch = update.net.fetch.clone();
            client.config.cooldown_secs = update.net.cooldown_secs;
            client.config.allow_private = update.allow_private;
            client.config.user_agent = update.user_agent;
            client.config.max_searches = update.max_searches;
            client.config.max_fetches = update.max_fetches;
            client.backend_snapshot = Some(update.net);
        }
        client.live = None;
        client
    }

    pub(crate) fn crawl4ai_token(&self) -> Option<String> {
        match &self.backend_snapshot {
            Some(snapshot) => snapshot.crawl4ai_token.clone(),
            None => crawl4ai_token(),
        }
    }

    /// Explicit cache path for embedders without a directory Store.
    pub fn with_cache_path(config: &WebConfig, path: impl AsRef<Path>) -> Result<Self> {
        let mut client = Self::new(config)?;
        client.cache = SqliteCache::open(path)?;
        client.cache.enforce_limit(config.cache_max_bytes)?;
        Ok(client)
    }

    /// Reclaim the disposable cache WAL when the host is idle.
    pub fn checkpoint_cache(&self) -> Result<()> {
        self.cache.checkpoint()
    }

    pub async fn fetch(&self, url: &str, offset: usize, max_chars: usize) -> Result<FetchResult> {
        self.fetch_selected(url, offset, max_chars, None, 5).await
    }

    /// Optional local BM25 retrieval over deterministic numbered passages.
    pub async fn fetch_selected(
        &self,
        url: &str,
        offset: usize,
        max_chars: usize,
        query: Option<&str>,
        top_k: usize,
    ) -> Result<FetchResult> {
        self.request_client()
            .fetch_selected_fixed(url, offset, max_chars, query, top_k)
            .await
    }

    async fn fetch_selected_fixed(
        &self,
        url: &str,
        offset: usize,
        max_chars: usize,
        query: Option<&str>,
        top_k: usize,
    ) -> Result<FetchResult> {
        ensure!(max_chars > 0, "max_chars must be positive");
        ensure!((1..=20).contains(&top_k), "top_k must be between 1 and 20");
        if let Some(query) = query {
            ensure!(!query.trim().is_empty(), "query must not be empty");
            ensure!(query.len() <= 16 * 1024, "query is too long");
            ensure!(
                offset == 0,
                "query cannot be combined with a nonzero offset"
            );
        }
        let mut url = checked_url(url)?;
        url.set_fragment(None);
        let (page, backend) = self.fetch_chain(&url).await?;
        ensure!(offset <= page.total_chars, "offset exceeds total_chars");
        let mut result = FetchResult {
            id: None,
            source: None,
            url: page.url.clone(),
            backend,
            title: page.title.clone(),
            content: String::new(),
            total_chars: page.total_chars,
            passages: Vec::new(),
            next_offset: None,
        };
        if let Some(query) = query {
            result.passages = passages::rank(&page.passages, query, top_k);
            while !result.passages.is_empty() {
                result.content = result
                    .passages
                    .iter()
                    .map(|p| format!("[passage {}]\n{}", p.number, p.text))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if serde_json::to_vec(&result)?.len() <= RESULT_LIMIT - 128
                    && result.content.chars().count() <= max_chars
                {
                    break;
                }
                result.passages.pop();
            }
            if result.passages.is_empty() {
                result.content.clear();
            }
        } else {
            let candidate: String = page
                .content
                .chars()
                .skip(offset)
                .take(max_chars.min(RESULT_LIMIT))
                .collect();
            let count = candidate.chars().count();
            let fits = |taken: usize, result: &mut FetchResult| -> Result<bool> {
                result.content = candidate.chars().take(taken).collect();
                result.passages = passages::overlapping(&page.passages, offset, offset + taken);
                result.next_offset = (offset + taken < page.total_chars).then_some(offset + taken);
                Ok(serde_json::to_vec(result)?.len() <= RESULT_LIMIT - 128)
            };
            let mut low = 0;
            let mut high = count;
            ensure!(fits(0, &mut result)?, "web metadata exceeds result limit");
            while low < high {
                let middle = low + (high - low).div_ceil(2);
                if fits(middle, &mut result)? {
                    low = middle;
                } else {
                    high = middle - 1;
                }
            }
            fits(low, &mut result)?;
        }
        Ok(result)
    }

    pub async fn search(&self, query: &str, count: usize) -> Result<Vec<SearchResult>> {
        Ok(self.search_served(query, count).await?.results)
    }

    pub async fn search_served(&self, query: &str, count: usize) -> Result<SearchOutcome> {
        self.request_client()
            .search_served_fixed(query, count)
            .await
    }

    async fn search_served_fixed(&self, query: &str, count: usize) -> Result<SearchOutcome> {
        ensure!(!query.trim().is_empty(), "query must not be empty");
        ensure!(query.len() <= 16 * 1024, "query is too long");
        ensure!((1..=20).contains(&count), "count must be between 1 and 20");
        let query = query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let served = self.search_chain(&query).await?;
        let mut outcome = SearchOutcome {
            backend: served.backend,
            results: bounded_search(served.results.into_iter().take(count).collect())?,
        };
        bounded_search_outcome(&mut outcome)?;
        Ok(outcome)
    }

    pub(crate) fn cache_key(&self, kind: &str, target: &str) -> Result<String> {
        Ok(serde_json::to_string(&CacheKey {
            version: 1,
            kind,
            target,
            allow_private: self.config.allow_private,
            user_agent: &self.config.user_agent,
        })?)
    }

    pub(crate) async fn lookup<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        key: &str,
    ) -> Result<Option<T>> {
        self.cache
            .lookup_async(
                key,
                Duration::from_secs(self.config.cache_ttl_secs),
                self.config.cache_max_bytes,
            )
            .await
    }

    pub(crate) async fn insert<T: Serialize + Send + 'static>(
        &self,
        key: &str,
        value: T,
    ) -> Result<()> {
        self.cache
            .insert_async(
                key,
                value,
                Duration::from_secs(self.config.cache_ttl_secs),
                self.config.cache_max_bytes,
            )
            .await
    }
}

pub(crate) fn body_limit() -> usize {
    BODY_LIMIT
}
