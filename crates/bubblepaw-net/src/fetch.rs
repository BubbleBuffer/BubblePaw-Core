//! Page fetch chains (direct HTTP and Crawl4AI), SSRF guards, and reply bounding.
use crate::cache;
use crate::client::{CrawlReply, NetClient, Page, ReadablePage, body_limit, spend};
use crate::config::{FetchBackend, FetchResult, SearchOutcome};
use crate::http_guard::{checked_url, public_destination, public_ip, resolve};
use crate::passages;
use crate::{
    Blocked, CRAWL4AI_TIMEOUT, REQUEST_TIMEOUT, RESULT_LIMIT, RateLimited, challenge_page,
    cooldown_retry_after, cooling_down, fetch_identity, fetch_label, start_cooldown,
};
use anyhow::{Result, anyhow, bail, ensure};
use reqwest::{Url, header};
use serde_json::json;
use std::time::Duration;

impl NetClient {
    /// Try each fetch backend in order and return the first page served, with its label.
    /// A challenge page counts as blocked. Only a Crawl4AI service's own HTTP 429 starts a
    /// cooldown: a 429 or challenge from a target site concerns that page, not the backend.
    pub(crate) async fn fetch_chain(&self, url: &Url) -> Result<(ReadablePage, String)> {
        for backend in &self.config.fetch {
            let key = self.cache_key(&fetch_identity(backend), url.as_str())?;
            if let Some(page) = self.lookup::<ReadablePage>(&key).await? {
                return Ok((page, fetch_label(backend)));
            }
        }
        let mut failures = Vec::new();
        let mut spent = false;
        for backend in &self.config.fetch {
            let label = fetch_label(backend);
            let identity = fetch_identity(backend);
            let key = self.cache_key(&identity, url.as_str())?;
            let flight = cache::flight(self.cache.path(), &key);
            let _guard = flight.lock().await;
            if let Some(page) = self.lookup::<ReadablePage>(&key).await? {
                return Ok((page, label));
            }
            if let Some(remaining) = cooling_down(&identity) {
                failures.push(format!(
                    "{label}: cooling down for another {} s",
                    remaining.as_secs().max(1)
                ));
                continue;
            }
            if !spent {
                spend(&self.budget.fetches, self.config.max_fetches, "fetch")?;
                spent = true;
            }
            let attempt = async {
                let page = match backend {
                    FetchBackend::Direct => self.get(url.clone(), false, None).await?,
                    FetchBackend::Crawl4Ai { url: service } => {
                        self.crawl4ai_page(service, url, self.crawl4ai_token().as_deref())
                            .await?
                    }
                };
                if challenge_page(&page.body) {
                    return Err(anyhow::Error::new(Blocked("CAPTCHA or challenge page")));
                }
                let page = ReadablePage::convert(page)?;
                self.insert(&key, page.clone()).await?;
                Ok(page)
            }
            .await;
            match attempt {
                Ok(page) => return Ok((page, label)),
                Err(error) => {
                    if let FetchBackend::Crawl4Ai { .. } = backend
                        && let Some(limited) = error.downcast_ref::<RateLimited>()
                    {
                        start_cooldown(
                            &identity,
                            limited
                                .retry_after
                                .unwrap_or(Duration::from_secs(self.config.cooldown_secs)),
                        );
                    }
                    failures.push(format!("{label}: {error}"));
                }
            }
        }
        bail!("all web fetch backends failed: {}", failures.join("; "))
    }

    /// Ask a Crawl4AI server for the pruned ("fit") Markdown of `target` with POST
    /// `<service>/crawl`, which reports the final URL after redirects. The service URL is
    /// operator configuration, so its own request skips the address check as SearXNG's
    /// does. The target is checked before Crawl4AI fetches it, and the final URL after it.
    pub(crate) async fn crawl4ai_page(
        &self,
        service: &str,
        target: &Url,
        token: Option<&str>,
    ) -> Result<Page> {
        if !self.config.allow_private {
            let addresses = resolve(target).await?;
            ensure!(!addresses.is_empty(), "web host has no addresses");
            ensure!(
                addresses.iter().all(|address| public_ip(address.ip())),
                "web URL resolves to a prohibited address"
            );
        }
        let mut endpoint = checked_url(service)?;
        endpoint.set_path(&format!("{}/crawl", endpoint.path().trim_end_matches('/')));
        endpoint.set_query(None);
        // Pruned Markdown; bypass Crawl4AI's own cache because this client caches responses.
        let body = serde_json::to_vec(&json!({
            "urls": [target.as_str()],
            "crawler_config": {
                "type": "CrawlerRunConfig",
                "params": {
                    "cache_mode": "bypass",
                    "markdown_generator": {
                        "type": "DefaultMarkdownGenerator",
                        "params": {"content_filter": {"type": "PruningContentFilter", "params": {}}}
                    }
                }
            }
        }))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(CRAWL4AI_TIMEOUT)
            .user_agent(&self.config.user_agent)
            .build()
            .map_err(|_| anyhow!("cannot construct crawl4ai client"))?;
        let mut request = client
            .post(endpoint)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        // The token is only ever sent as a header; it is never logged or put in an error.
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                anyhow!("crawl4ai fetch backend timed out after 60 seconds")
            } else {
                anyhow!("crawl4ai fetch backend is unreachable")
            }
        })?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(anyhow::Error::new(RateLimited {
                message: "crawl4ai fetch backend returned HTTP 429 (rate limited)".into(),
                retry_after: cooldown_retry_after(response.headers()),
            }));
        }
        ensure!(
            status.is_success(),
            "crawl4ai fetch backend returned HTTP {}",
            status.as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("crawl4ai fetch backend response could not be read"))?
        {
            ensure!(
                bytes.len().saturating_add(chunk.len()) <= body_limit(),
                "crawl4ai fetch backend response exceeds 5 MB body limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let reply: CrawlReply = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("crawl4ai fetch backend returned an invalid response"))?;
        ensure!(
            reply.success,
            "crawl4ai fetch backend reported a failed crawl"
        );
        let result = reply
            .results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("crawl4ai fetch backend returned an invalid response"))?;
        // Check the final URL before any content is used, even if the crawl reported failure:
        // Crawl4AI fetches redirects itself, so content may come from an internal address.
        let final_url = match result.redirected_url.as_deref() {
            Some(value) => checked_url(value)
                .map_err(|_| anyhow!("crawl4ai fetch backend reported an unusable final URL"))?,
            None => target.clone(),
        };
        if !self.config.allow_private && final_url != *target {
            ensure!(
                public_destination(&final_url).await?,
                "crawl4ai fetch backend followed a redirect to a prohibited address"
            );
        }
        ensure!(
            result.success,
            "crawl4ai fetch backend could not crawl the page: {}",
            result
                .error_message
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
        );
        let markdown = result
            .markdown
            .and_then(|markdown| markdown.fit_markdown)
            .unwrap_or_default();
        Ok(Page {
            url: final_url,
            media_type: "text/markdown".into(),
            body: markdown.into_bytes(),
        })
    }

    pub(crate) async fn get(&self, url: Url, exempt: bool, key: Option<&str>) -> Result<Page> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.get_inner(url, exempt, key))
            .await
            .map_err(|_| anyhow!("web request timed out after 20 seconds"))?
    }

    async fn get_inner(&self, mut url: Url, exempt: bool, key: Option<&str>) -> Result<Page> {
        for hop in 0..=5 {
            let host = url.host_str().ok_or_else(|| anyhow!("URL needs a host"))?;
            let addresses = resolve(&url).await?;
            ensure!(!addresses.is_empty(), "web host has no addresses");
            // Exemption applies only to the configured search request, never redirects.
            if !self.config.allow_private && !(exempt && hop == 0) {
                ensure!(
                    addresses.iter().all(|address| public_ip(address.ip())),
                    "web URL resolves to a prohibited address"
                );
            }
            // Disable environment proxies and pin the already-validated DNS answers.
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(REQUEST_TIMEOUT)
                .user_agent(&self.config.user_agent)
                .resolve_to_addrs(host, &addresses)
                .build()
                .map_err(|_| anyhow!("cannot construct web client"))?;
            let mut request = client.get(url.clone());
            if hop == 0
                && let Some(key) = key
            {
                request = request.header("X-Subscription-Token", key);
            }
            let mut response = request
                .send()
                .await
                .map_err(|_| anyhow!("web request failed"))?;
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                ensure!(hop < 5, "web redirect limit exceeded");
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("redirect has no valid location"))?;
                let next = url
                    .join(location)
                    .map_err(|_| anyhow!("invalid redirect URL"))?;
                url = checked_url(next.as_str())?;
                continue;
            }
            if response.status().as_u16() == 429 {
                return Err(anyhow::Error::new(RateLimited {
                    message: "web server returned HTTP 429 (rate limited)".into(),
                    retry_after: cooldown_retry_after(response.headers()),
                }));
            }
            if !response.status().is_success()
                && response
                    .headers()
                    .get("cf-mitigated")
                    .and_then(|value| value.to_str().ok())
                    == Some("challenge")
            {
                return Err(anyhow::Error::new(Blocked("CAPTCHA or challenge page")));
            }
            ensure!(
                response.status().is_success(),
                "web server returned HTTP {}",
                response.status().as_u16()
            );
            ensure!(
                response
                    .content_length()
                    .is_none_or(|size| size <= body_limit() as u64),
                "web response exceeds 5 MB body limit"
            );
            let media_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow!("cannot read web response"))?
            {
                ensure!(
                    body.len().saturating_add(chunk.len()) <= body_limit(),
                    "web response exceeds 5 MB body limit"
                );
                body.extend_from_slice(&chunk);
            }
            return Ok(Page {
                url,
                media_type,
                body,
            });
        }
        unreachable!()
    }
}

/// Bound after attaching immutable source metadata. Character paging must keep
/// its continuation correct; query replies retain complete ranked passages.
pub(crate) fn bound_fetch_reply(
    result: &mut FetchResult,
    offset: usize,
    query: bool,
) -> Result<()> {
    if serde_json::to_vec(result)?.len() <= RESULT_LIMIT {
        return Ok(());
    }
    if query {
        while serde_json::to_vec(result)?.len() > RESULT_LIMIT && !result.passages.is_empty() {
            result.passages.pop();
            result.content = result
                .passages
                .iter()
                .map(|p| format!("[passage {}]\n{}", p.number, p.text))
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        ensure!(
            serde_json::to_vec(result)?.len() <= RESULT_LIMIT,
            "web metadata exceeds result limit"
        );
        return Ok(());
    }
    let content = std::mem::take(&mut result.content);
    let passages = std::mem::take(&mut result.passages);
    let mut low = 0;
    let mut high = content.chars().count();
    let fits = |taken: usize, result: &mut FetchResult| -> Result<bool> {
        result.content = content.chars().take(taken).collect();
        result.passages = passages::overlapping(&passages, offset, offset + taken);
        result.next_offset = (offset + taken < result.total_chars).then_some(offset + taken);
        Ok(serde_json::to_vec(result)?.len() <= RESULT_LIMIT)
    };
    ensure!(fits(0, result)?, "web metadata exceeds result limit");
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if fits(middle, result)? {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    ensure!(
        low > 0 || offset == result.total_chars,
        "web metadata leaves no room for page content"
    );
    fits(low, result)?;
    Ok(())
}

pub(crate) fn bounded_search_outcome(result: &mut SearchOutcome) -> Result<()> {
    while serde_json::to_vec(result)?.len() > RESULT_LIMIT && !result.results.is_empty() {
        result.results.pop();
    }
    ensure!(
        serde_json::to_vec(result)?.len() <= RESULT_LIMIT,
        "web metadata exceeds result limit"
    );
    Ok(())
}
