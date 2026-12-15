//! Bounded, read-only web capabilities shared by CLI and embedded hosts.
use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bubblepaw_core::{Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult};
use reqwest::header;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

mod cache;
mod client;
mod config;
#[cfg(test)]
mod deepseek_tests;
mod fetch;
mod http_guard;
mod passages;
mod search;
mod sources;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_cache;
#[cfg(test)]
mod tests_crawl4ai;

pub use client::NetClient;
pub use config::{
    DEEPSEEK_SEARCH_BASE_URL, FetchBackend, FetchResult, LiveNetConfigFn, NetBackendSnapshot,
    NetLiveUpdate, SearchBackend, SearchOutcome, SearchResult, WebConfig, WebExpose, one_or_many,
};
pub use passages::Passage;
pub use sources::Source;

use fetch::{bound_fetch_reply, bounded_search_outcome};

pub(crate) const BODY_LIMIT: usize = 5_000_000;
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
// Crawl4AI renders the page in a browser before answering, so it gets a longer bound.
pub(crate) const CRAWL4AI_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const RESULT_LIMIT: usize = 60 * 1024;
// Longest cooldown a Retry-After header can impose.
const MAX_COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);

/// The backend answered with HTTP 429 or the service refused the request for rate reasons.
/// Carries the Retry-After hint when one was given.
#[derive(Debug)]
pub(crate) struct RateLimited {
    pub(crate) message: String,
    pub(crate) retry_after: Option<Duration>,
}
impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for RateLimited {}

/// The backend answered with a CAPTCHA or challenge page instead of its results.
#[derive(Debug)]
pub(crate) struct Blocked(pub(crate) &'static str);
impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Blocked {}

/// Cooldown requested by a failure: `Some(None)` means the configured default,
/// `Some(Some(d))` a Retry-After hint. `None` means no cooldown.
pub(crate) fn cooldown_request(error: &anyhow::Error) -> Option<Option<Duration>> {
    if let Some(limited) = error.downcast_ref::<RateLimited>() {
        return Some(limited.retry_after);
    }
    error.downcast_ref::<Blocked>().map(|_| None)
}

/// Process-wide cooldowns keyed by backend identity, like the response cache.
fn cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(Mutex::default)
}

pub(crate) fn cooling_down(identity: &str) -> Option<Duration> {
    let now = Instant::now();
    let mut cooldowns = cooldowns().lock().expect("web cooldown mutex poisoned");
    cooldowns.retain(|_, until| *until > now);
    cooldowns
        .get(identity)
        .map(|until| until.saturating_duration_since(now))
}

pub(crate) fn start_cooldown(identity: &str, duration: Duration) {
    if duration.is_zero() {
        return;
    }
    cooldowns()
        .lock()
        .expect("web cooldown mutex poisoned")
        .insert(
            identity.to_owned(),
            Instant::now() + duration.min(MAX_COOLDOWN),
        );
}

/// Retry-After from the provider parser, capped at a day for web backends.
pub(crate) fn cooldown_retry_after(headers: &header::HeaderMap) -> Option<Duration> {
    bubblepaw_ai::adapter::parse_retry_after(headers.get(header::RETRY_AFTER)?.to_str().ok()?)
        .map(|wait| wait.min(MAX_COOLDOWN))
}

/// A challenge page (Cloudflare, CAPTCHA) in a small body, not a real article.
pub(crate) fn challenge_page(body: &[u8]) -> bool {
    if body.len() > 20_000 {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "just a moment...",
        "cf-challenge",
        "captcha",
        "are you a robot",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub(crate) fn search_label(backend: &SearchBackend) -> String {
    match backend {
        SearchBackend::SearxNg { url } => format!("searxng:{url}"),
        SearchBackend::Brave { .. } => "brave".into(),
        SearchBackend::DeepSeek { .. } => "deepseek".into(),
        SearchBackend::DuckDuckGo => "ddg".into(),
    }
}

/// Cooldown and cache identity; API keys appear only as digests.
pub(crate) fn search_identity(backend: &SearchBackend) -> String {
    let digest = |key: &str| bubblepaw_core::hex_lower(Sha256::digest(key.as_bytes()));
    match backend {
        SearchBackend::Brave { api_key } => format!("brave:{}", digest(api_key)),
        SearchBackend::DeepSeek { base_url, api_key } => {
            format!("deepseek:{base_url}:{}", digest(api_key))
        }
        other => search_label(other),
    }
}

pub(crate) fn fetch_label(backend: &FetchBackend) -> String {
    match backend {
        FetchBackend::Direct => "direct".into(),
        FetchBackend::Crawl4Ai { url } => format!("crawl4ai:{url}"),
    }
}

/// Fetch cache identity: direct and Crawl4AI entries stay apart, as do two Crawl4AI servers.
pub(crate) fn fetch_identity(backend: &FetchBackend) -> String {
    match backend {
        FetchBackend::Direct => "fetch".into(),
        FetchBackend::Crawl4Ai { url } => format!("crawl4ai:{url}"),
    }
}

pub(crate) struct NetTool {
    pub(crate) client: NetClient,
    pub(crate) search: bool,
}

#[async_trait]
impl Tool for NetTool {
    fn definition(&self) -> ToolDefinition {
        let (name, description, input_schema) = if self.search {
            (
                "web_search",
                "Search the web. Returns {backend,results:[{id?,title,url,snippet}]}. Store-aware hosts persist short source IDs (s1, s2, ...) shared with this chat's children. Search snippets are leads; fetch sources before citing them.",
                json!({"type":"object","properties":{"query":{"type":"string"},"count":{"type":"integer","minimum":1,"maximum":20,"default":8}},"required":["query"],"additionalProperties":false}),
            )
        } else {
            (
                "web_fetch",
                "Read a URL or saved source id as Markdown/text. Returns {id?,source?:{id,url,title,backend},url,backend,title,content,total_chars,passages:[{number,text,start_offset,end_offset}],next_offset?}. source is the original saved mapping; url is the final fetched URL. Passages have stable page-local numbers; cite source ID and passage number. Optional query retrieves top_k passages using local BM25. Otherwise offsets page Unicode characters; follow next_offset. Cached reads use no request budget.",
                json!({"type":"object","properties":{"url":{"type":"string"},"id":{"type":"string"},"query":{"type":"string"},"top_k":{"type":"integer","minimum":1,"maximum":20,"default":5},"offset":{"type":"integer","minimum":0,"default":0},"max_chars":{"type":"integer","minimum":1,"default":20000}},"oneOf":[{"required":["url"]},{"required":["id"]}],"additionalProperties":false}),
            )
        };
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            input_schema,
            read_only: true,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        let execute = async {
            if self.search {
                let query = input
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("query must be a string"))?;
                let mut result = self
                    .client
                    .search_served(query, number(&input, "count", 8)?)
                    .await?;
                if let Some(sources) = &self.client.sources {
                    for entry in &mut result.results {
                        entry.id = Some(
                            sources
                                .allocate(
                                    &context.session_id,
                                    &entry.url,
                                    &entry.title,
                                    &result.backend,
                                )?
                                .id,
                        );
                    }
                }
                bounded_search_outcome(&mut result)?;
                Ok(ToolResult::text(serde_json::to_string(&result)?))
            } else {
                ensure!(
                    input.get("url").is_some() != input.get("id").is_some(),
                    "provide exactly one of url or id"
                );
                let saved = if let Some(id) = input.get("id") {
                    let id = id.as_str().ok_or_else(|| anyhow!("id must be a string"))?;
                    let sources = self.client.sources.as_ref().ok_or_else(|| {
                        anyhow!("source IDs require store-aware web tool registration")
                    })?;
                    Some(sources.lookup(&context.session_id, id)?)
                } else {
                    None
                };
                let url = if let Some(saved) = &saved {
                    saved.url.as_str()
                } else {
                    input
                        .get("url")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("url must be a string"))?
                };
                let query = input
                    .get("query")
                    .map(|value| {
                        value
                            .as_str()
                            .ok_or_else(|| anyhow!("query must be a string"))
                    })
                    .transpose()?;
                let mut result = self
                    .client
                    .fetch_selected(
                        url,
                        number(&input, "offset", 0)?,
                        number(&input, "max_chars", 20_000)?,
                        query,
                        number(&input, "top_k", 5)?,
                    )
                    .await?;
                // Keep the requested URL's ID across redirects. Final response
                // URL names the page read; immutable mapping names its lead.
                if let Some(sources) = &self.client.sources {
                    let source = match &saved {
                        Some(source) => source.clone(),
                        None => sources.allocate(
                            &context.session_id,
                            url,
                            &result.title,
                            &result.backend,
                        )?,
                    };
                    result.id = Some(source.id.clone());
                    result.source = Some(source);
                }
                bound_fetch_reply(&mut result, number(&input, "offset", 0)?, query.is_some())?;
                Ok(ToolResult::text(serde_json::to_string(&result)?))
            }
        };
        tokio::select! { biased; _ = context.cancellation.cancelled() => bail!("web request cancelled"), result = execute => result }
    }
}

fn number(input: &Value, field: &str, default: usize) -> Result<usize> {
    input.get(field).map_or(Ok(default), |value| {
        value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| anyhow!("{field} must be a nonnegative integer"))
    })
}

/// Register the exposed fetch/search host capabilities (research is registered separately).
pub fn register_fetch_search_tools(registry: &mut ToolRegistry, config: &WebConfig) -> Result<()> {
    register_sources(
        registry,
        NetClient::new(config)?,
        config.expose.fetch,
        config.expose.search,
    )
}

/// Persist root-chat source IDs and share data_dir/web-cache.db across sessions.
pub fn register_fetch_search_tools_with_store(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
) -> Result<()> {
    register_sources(
        registry,
        NetClient::with_store(config, store)?,
        config.expose.fetch,
        config.expose.search,
    )
}

/// Store-aware web tools whose next request sees the current backend generation.
pub fn register_fetch_search_tools_with_store_live(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
    live: LiveNetConfigFn,
) -> Result<()> {
    register_sources(
        registry,
        NetClient::with_store_live(config, store, live)?,
        config.expose.fetch,
        config.expose.search,
    )
}

/// Give a research child both source tools regardless of parent exposure settings.
pub fn register_research_sources(registry: &mut ToolRegistry, config: &WebConfig) -> Result<()> {
    register_sources(registry, NetClient::new(config)?, true, true)
}

/// Store-aware counterpart for a child's source tools.
pub fn register_research_sources_with_store(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
) -> Result<()> {
    register_sources(registry, NetClient::with_store(config, store)?, true, true)
}

/// Give research both live web tools, including tools hidden from the parent.
pub fn register_research_sources_with_store_live(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
    live: LiveNetConfigFn,
) -> Result<()> {
    register_sources(
        registry,
        NetClient::with_store_live(config, store, live)?,
        true,
        true,
    )
}

pub fn register_sources(
    registry: &mut ToolRegistry,
    client: NetClient,
    fetch: bool,
    search: bool,
) -> Result<()> {
    for is_search in [false, true] {
        if (is_search && search) || (!is_search && fetch) {
            let name = if is_search { "web_search" } else { "web_fetch" };
            registry.register_host(Arc::new(NetTool {
                client: client.clone(),
                search: is_search,
            }))?;
            registry.show_always([name]);
        }
    }
    Ok(())
}
