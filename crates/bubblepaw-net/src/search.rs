//! Search backend execution, cooldowns/budgets, and result parsers.
use crate::cache;
use crate::client::{NetClient, body_limit, spend};
use crate::config::{SearchBackend, SearchResult, SearchServed};
use crate::http_guard::{checked_url, html_text};
use crate::{
    Blocked, REQUEST_TIMEOUT, RESULT_LIMIT, RateLimited, cooldown_request, cooldown_retry_after,
    cooling_down, search_identity, search_label, start_cooldown,
};
use anyhow::{Result, anyhow, bail, ensure};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

impl NetClient {
    /// Hits precede cooldown/budgets. Singleflight waiters recheck the cache;
    /// only the caller starting network requests spends once per logical call.
    pub(crate) async fn search_chain(&self, query: &str) -> Result<SearchServed> {
        let mut empty = None;
        for backend in &self.config.search {
            let key = self.cache_key(&search_identity(backend), query)?;
            if let Some(served) = self.lookup::<SearchServed>(&key).await? {
                if !served.results.is_empty() {
                    return Ok(served);
                }
                empty.get_or_insert(served);
            }
        }
        let mut spent = false;
        let mut failures = Vec::new();
        for backend in &self.config.search {
            let label = search_label(backend);
            if let SearchBackend::DeepSeek { api_key, .. } = backend
                && api_key.trim().is_empty()
            {
                tracing::warn!(target: "bubblepaw::web", "deepseek search skipped: no API key (set web.deepseek_key_env)");
                failures.push(format!("{label}: skipped, no API key"));
                continue;
            }
            if let SearchBackend::Brave { api_key } = backend
                && api_key.trim().is_empty()
            {
                tracing::warn!(target: "bubblepaw::web", "brave search skipped: no API key (set web.key_env)");
                failures.push(format!("{label}: skipped, no API key"));
                continue;
            }
            let identity = search_identity(backend);
            let key = self.cache_key(&identity, query)?;
            let flight = cache::flight(self.cache.path(), &key);
            let _guard = flight.lock().await;
            if let Some(served) = self.lookup::<SearchServed>(&key).await? {
                if !served.results.is_empty() {
                    return Ok(served);
                }
                empty.get_or_insert(served);
                continue;
            }
            if let Some(remaining) = cooling_down(&identity) {
                failures.push(format!(
                    "{label}: cooling down for another {} s",
                    remaining.as_secs().max(1)
                ));
                continue;
            }
            if !spent {
                spend(&self.budget.searches, self.config.max_searches, "search")?;
                spent = true;
            }
            match self.search_backend(backend, query).await {
                Ok(results) => {
                    let served = SearchServed {
                        backend: label.clone(),
                        results,
                    };
                    self.insert(&key, served.clone()).await?;
                    if !served.results.is_empty() {
                        return Ok(served);
                    }
                    failures.push(format!("{label}: no results"));
                    empty.get_or_insert(served);
                }
                Err(error) => {
                    if let Some(hint) = cooldown_request(&error) {
                        start_cooldown(
                            &identity,
                            hint.unwrap_or(Duration::from_secs(self.config.cooldown_secs)),
                        );
                    }
                    failures.push(format!("{label}: {error}"));
                }
            }
        }
        match empty {
            Some(served) => Ok(served),
            None => bail!("all web search backends failed: {}", failures.join("; ")),
        }
    }

    async fn search_backend(
        &self,
        backend: &SearchBackend,
        query: &str,
    ) -> Result<Vec<SearchResult>> {
        if let SearchBackend::DeepSeek { base_url, api_key } = backend {
            return bounded_search(self.deepseek_search(base_url, api_key, query).await?);
        }
        let (mut url, exempt, key) = match backend {
            SearchBackend::DeepSeek { .. } => unreachable!(),
            SearchBackend::SearxNg { url } => {
                let mut url = checked_url(url)?;
                url.set_path(&format!("{}/search", url.path().trim_end_matches('/')));
                url.set_query(None);
                url.query_pairs_mut().append_pair("format", "json");
                (url, true, None)
            }
            SearchBackend::Brave { api_key } => {
                ensure!(
                    !api_key.trim().is_empty(),
                    "Brave search key is not configured"
                );
                (
                    checked_url("https://api.search.brave.com/res/v1/web/search")?,
                    false,
                    Some(api_key.as_str()),
                )
            }
            SearchBackend::DuckDuckGo => (
                checked_url("https://html.duckduckgo.com/html/")?,
                false,
                None,
            ),
        };
        url.query_pairs_mut().append_pair("q", query);
        if key.is_some() {
            url.query_pairs_mut().append_pair("count", "20");
        }
        let page = self.get(url, exempt, key).await?;
        let results = match backend {
            SearchBackend::DeepSeek { .. } => unreachable!(),
            SearchBackend::SearxNg { .. } => parse_json_search(&page.body, false, 20)?,
            SearchBackend::Brave { .. } => parse_json_search(&page.body, true, 20)?,
            SearchBackend::DuckDuckGo => parse_ddg(&String::from_utf8_lossy(&page.body), 20)?,
        };
        bounded_search(results)
    }

    /// DeepSeek's search API returns snippets directly; it needs no model call.
    /// Reject redirects so the bearer credential never reaches another endpoint.
    async fn deepseek_search(
        &self,
        base_url: &str,
        api_key: &str,
        query: &str,
    ) -> Result<Vec<SearchResult>> {
        let mut endpoint = checked_url(base_url)?;
        endpoint.set_path(&format!("{}/search", endpoint.path().trim_end_matches('/')));
        endpoint.set_query(None);
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(&self.config.user_agent)
            .build()
            .map_err(|_| anyhow!("cannot construct DeepSeek search client"))?;
        let mut response = client
            .post(endpoint)
            .bearer_auth(api_key)
            .json(&json!({"query": query, "count": 20, "need_content": false}))
            .send()
            .await
            .map_err(|_| anyhow!("DeepSeek search request failed"))?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(anyhow::Error::new(RateLimited {
                message: "DeepSeek search returned HTTP 429 (rate limited)".into(),
                retry_after: cooldown_retry_after(response.headers()),
            }));
        }
        ensure!(
            status.is_success(),
            "DeepSeek search returned HTTP {}",
            status.as_u16()
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("cannot read DeepSeek search response"))?
        {
            ensure!(
                body.len().saturating_add(chunk.len()) <= body_limit(),
                "DeepSeek search response exceeds 5 MB body limit"
            );
            body.extend_from_slice(&chunk);
        }
        parse_deepseek_search(&body, 20)
    }
}

pub(crate) fn parse_json_search(
    body: &[u8],
    brave: bool,
    count: usize,
) -> Result<Vec<SearchResult>> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| anyhow!("search server returned invalid JSON"))?;
    let results = if brave {
        value.pointer("/web/results")
    } else {
        value.get("results")
    };
    let results = results
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("search JSON has no results array"))?;
    Ok(results
        .iter()
        .filter_map(|entry| {
            let url = entry.get("url")?.as_str()?;
            checked_url(url).ok()?;
            Some(SearchResult {
                id: None,
                title: entry.get("title")?.as_str()?.to_owned(),
                url: url.to_owned(),
                snippet: entry
                    .get(if brave { "description" } else { "content" })
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                published_at: None,
            })
        })
        .take(count)
        .collect())
}

fn parse_deepseek_search(body: &[u8], count: usize) -> Result<Vec<SearchResult>> {
    #[derive(Deserialize)]
    struct Reply {
        results: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        title: String,
        url: String,
        snippet: Option<String>,
        date: Option<String>,
    }
    let reply: Reply = serde_json::from_slice(body)
        .map_err(|_| anyhow!("DeepSeek search returned an invalid response"))?;
    Ok(reply
        .results
        .into_iter()
        .filter_map(|entry| {
            checked_url(&entry.url).ok()?;
            Some(SearchResult {
                id: None,
                title: entry.title,
                url: entry.url,
                snippet: entry.snippet.unwrap_or_default(),
                published_at: entry.date.filter(|date| !date.is_empty()),
            })
        })
        .take(count)
        .collect())
}

pub(crate) fn parse_ddg(html: &str, count: usize) -> Result<Vec<SearchResult>> {
    let anchors = Regex::new(
        r#"(?is)<a\b([^>]*\bclass\s*=\s*["'][^"']*\bresult__a\b[^"']*["'][^>]*)>(.*?)</a\s*>"#,
    )?;
    let href = Regex::new(r#"(?is)\bhref\s*=\s*["']([^"']+)["']"#)?;
    let snippet = Regex::new(
        r#"(?is)<(?:a|div|span)\b[^>]*\bclass\s*=\s*["'][^"']*\bresult__snippet\b[^"']*["'][^>]*>(.*?)</(?:a|div|span)\s*>"#,
    )?;
    let matches: Vec<_> = anchors.captures_iter(html).collect();
    let mut results = Vec::new();
    for (index, capture) in matches.iter().enumerate() {
        let Some(link) = href.captures(&capture[1]) else {
            continue;
        };
        let link = html_text(&link[1])?;
        let link = if link.starts_with("//") {
            format!("https:{link}")
        } else {
            link
        };
        let Ok(mut url) = checked_url(&link) else {
            continue;
        };
        if url
            .host_str()
            .is_some_and(|host| host == "duckduckgo.com" || host.ends_with(".duckduckgo.com"))
            && let Some(target) = url
                .query_pairs()
                .find_map(|(key, value)| (key == "uddg").then(|| value.into_owned()))
        {
            let Ok(target) = checked_url(&target) else {
                continue;
            };
            url = target;
        }
        let start = capture.get(0).expect("full match").end();
        let end = matches
            .get(index + 1)
            .and_then(|c| c.get(0))
            .map_or(html.len(), |m| m.start());
        let snippet = snippet
            .captures(&html[start..end])
            .map(|c| html_text(&c[1]))
            .transpose()?
            .unwrap_or_default();
        results.push(SearchResult {
            id: None,
            title: html_text(&capture[2])?,
            url: url.into(),
            snippet,
            published_at: None,
        });
        if results.len() == count {
            break;
        }
    }
    // DuckDuckGo answers a bot check with a page that has no results, not an error status.
    if results.is_empty() {
        let lower = html.to_ascii_lowercase();
        if ["anomaly-modal", "bots use duckduckgo", "captcha"]
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return Err(anyhow::Error::new(Blocked("CAPTCHA or challenge page")));
        }
    }
    Ok(results)
}

pub(crate) fn bounded_search(mut results: Vec<SearchResult>) -> Result<Vec<SearchResult>> {
    for result in &mut results {
        result.title = result.title.chars().take(1000).collect();
        result.snippet = result.snippet.chars().take(3000).collect();
    }
    while serde_json::to_vec(&results)?.len() > RESULT_LIMIT {
        results.pop();
    }
    Ok(results)
}
