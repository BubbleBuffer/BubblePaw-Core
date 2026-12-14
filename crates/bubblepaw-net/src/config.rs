//! Web configuration, backend specs, snapshots, and reply payloads.
use crate::http_guard::{checked_url, non_blank_token};
use crate::passages::Passage;
use crate::sources::Source;
use anyhow::{Result, anyhow, ensure};
use reqwest::header;
use serde::{Deserialize, Deserializer, Serialize};
use std::{fmt, sync::Arc};

pub const DEEPSEEK_SEARCH_BASE_URL: &str = "https://api.deepseek.com/v1/tools";

/// Accepts either one value or an array, so a single-string setting stays valid.
pub fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(match OneOrMany::<T>::deserialize(deserializer)? {
        OneOrMany::Many(values) => values,
        OneOrMany::One(value) => vec![value],
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum SearchBackend {
    #[serde(rename = "deepseek")]
    DeepSeek {
        base_url: String,
        api_key: String,
    },
    SearxNg {
        url: String,
    },
    Brave {
        api_key: String,
    },
    DuckDuckGo,
}
impl Default for SearchBackend {
    fn default() -> Self {
        Self::DeepSeek {
            base_url: DEEPSEEK_SEARCH_BASE_URL.into(),
            api_key: String::new(),
        }
    }
}
impl fmt::Debug for SearchBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeepSeek { .. } => {
                f.write_str("DeepSeek { base_url: [configured], api_key: [redacted] }")
            }
            Self::SearxNg { .. } => f.write_str("SearxNg { url: [configured] }"),
            Self::Brave { .. } => f.write_str("Brave { api_key: [redacted] }"),
            Self::DuckDuckGo => f.write_str("DuckDuckGo"),
        }
    }
}

/// Where `web_fetch` reads pages: the harness itself, or a Crawl4AI Docker server.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum FetchBackend {
    #[default]
    Direct,
    /// Base URL of a Crawl4AI server (its `/crawl` route is used).
    #[serde(rename = "crawl4ai")]
    Crawl4Ai { url: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebExpose {
    pub fetch: bool,
    pub search: bool,
}
impl Default for WebExpose {
    fn default() -> Self {
        Self {
            fetch: true,
            search: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// Ordered search backends; a call tries them in turn. Must not be empty.
    #[serde(deserialize_with = "one_or_many")]
    pub search: Vec<SearchBackend>,
    /// Ordered fetch backends; a call tries them in turn. Must not be empty.
    #[serde(deserialize_with = "one_or_many")]
    pub fetch: Vec<FetchBackend>,
    pub expose: WebExpose,
    pub allow_private: bool,
    pub user_agent: String,
    pub cache_ttl_secs: u64,
    /// Maximum serialized response/key bytes in the disposable SQLite cache.
    pub cache_max_bytes: usize,
    /// Only actual cache misses spend the optional per-handle budget.
    pub max_searches: Option<usize>,
    pub max_fetches: Option<usize>,
    /// Seconds a backend that rate-limited or blocked is skipped; 0 disables cooldowns.
    pub cooldown_secs: u64,
}
impl Default for WebConfig {
    fn default() -> Self {
        Self {
            search: vec![SearchBackend::default(), SearchBackend::DuckDuckGo],
            fetch: vec![FetchBackend::default()],
            expose: WebExpose::default(),
            allow_private: false,
            user_agent: "BubblePaw/0.1".into(),
            cache_ttl_secs: 86_400,
            cache_max_bytes: 64 * 1024 * 1024,
            max_searches: None,
            max_fetches: None,
            cooldown_secs: 300,
        }
    }
}

/// Prepared backend choices published with the model-provider generation.
/// Cache, budgets, exposure and address policy stay on the host's client.
pub struct NetBackendSnapshot {
    pub(crate) search: Vec<SearchBackend>,
    pub(crate) fetch: Vec<FetchBackend>,
    pub(crate) cooldown_secs: u64,
    pub(crate) crawl4ai_token: Option<String>,
}
impl fmt::Debug for NetBackendSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetBackendSnapshot")
            .field("search_backend_count", &self.search.len())
            .field("fetch_backend_count", &self.fetch.len())
            .field("cooldown_secs", &self.cooldown_secs)
            .field("crawl4ai_token_configured", &self.crawl4ai_token.is_some())
            .finish()
    }
}
impl NetBackendSnapshot {
    pub fn from_config(config: Option<&WebConfig>) -> Result<Self> {
        Self::from_config_with_env(config, &|name| std::env::var(name).ok())
    }
    pub fn from_config_with_env(
        config: Option<&WebConfig>,
        environment: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self {
                search: Vec::new(),
                fetch: Vec::new(),
                cooldown_secs: 0,
                crawl4ai_token: None,
            });
        };
        ensure!(
            !config.search.is_empty(),
            "web search needs at least one backend"
        );
        ensure!(
            !config.fetch.is_empty(),
            "web fetch needs at least one backend"
        );
        for backend in &config.search {
            if let SearchBackend::DeepSeek { base_url, api_key } = backend {
                checked_url(base_url)?;
                if !api_key.trim().is_empty() {
                    header::HeaderValue::from_str(&format!("Bearer {api_key}"))
                        .map_err(|_| anyhow!("invalid DeepSeek API key header"))?;
                }
            }
            if let SearchBackend::SearxNg { url } = backend {
                checked_url(url)?;
            }
            if let SearchBackend::Brave { api_key } = backend
                && !api_key.trim().is_empty()
            {
                header::HeaderValue::from_str(api_key)
                    .map_err(|_| anyhow!("invalid Brave API key header"))?;
            }
        }
        for backend in &config.fetch {
            if let FetchBackend::Crawl4Ai { url } = backend {
                checked_url(url)?;
            }
        }
        let crawl4ai_token = config
            .fetch
            .iter()
            .any(|backend| matches!(backend, FetchBackend::Crawl4Ai { .. }))
            .then(|| non_blank_token(environment("CRAWL4AI_API_TOKEN")))
            .flatten();
        if let Some(token) = &crawl4ai_token {
            header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| anyhow!("invalid Crawl4AI API token header"))?;
        }
        Ok(Self {
            search: config.search.clone(),
            fetch: config.fetch.clone(),
            cooldown_secs: config.cooldown_secs,
            crawl4ai_token,
        })
    }
}

/// Live web configuration resolved on each request from the host settings hub.
#[derive(Clone)]
pub struct NetLiveUpdate {
    pub net: Arc<NetBackendSnapshot>,
    pub allow_private: bool,
    pub user_agent: String,
    pub max_searches: Option<usize>,
    pub max_fetches: Option<usize>,
}

pub type LiveNetConfigFn = Arc<dyn Fn() -> NetLiveUpdate + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchResult {
    /// Root-chat source ID, present on store-aware tool replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Original immutable source mapping (the final fetched URL may redirect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    pub url: String,
    /// The fetch backend that served the page (`direct` or `crawl4ai:<url>`).
    pub backend: String,
    pub title: String,
    pub content: String,
    pub total_chars: usize,
    /// Stable structural passage numbers. Paging returns overlapping excerpts;
    /// a query returns the top BM25 passages in relevance order.
    pub passages: Vec<Passage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
}

/// Search results with the backend that served them (`deepseek`, `ddg`, `searxng:<url>` or `brave`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchOutcome {
    pub backend: String,
    pub results: Vec<SearchResult>,
}

/// A search answer from the chain: the first backend with results, or the first
/// backend that answered with none when nothing better was found.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SearchServed {
    pub(crate) backend: String,
    pub(crate) results: Vec<SearchResult>,
}
