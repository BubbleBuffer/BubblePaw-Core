//! URL, DNS/SSRF validation, Crawl4AI bearer token helper, and HTML conversion.
use anyhow::{Result, anyhow};
use regex::Regex;
use reqwest::Url;
use std::net::{IpAddr, SocketAddr};

/// True when every address the URL's host resolves to is public.
pub(crate) async fn public_destination(url: &Url) -> Result<bool> {
    let addresses = resolve(url).await?;
    anyhow::ensure!(!addresses.is_empty(), "web host has no addresses");
    Ok(addresses.iter().all(|address| public_ip(address.ip())))
}

/// Optional bearer token for a Crawl4AI server that requires one (`CRAWL4AI_API_TOKEN`).
pub(crate) fn crawl4ai_token() -> Option<String> {
    non_blank_token(std::env::var("CRAWL4AI_API_TOKEN").ok())
}

pub(crate) fn non_blank_token(raw: Option<String>) -> Option<String> {
    raw.filter(|token| !token.trim().is_empty())
}

pub(crate) fn checked_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow!("invalid web URL"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "web URL must use http or https"
    );
    anyhow::ensure!(url.host().is_some(), "web URL needs a host");
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "web URLs with credentials are not supported"
    );
    Ok(url)
}

pub(crate) async fn resolve(url: &Url) -> Result<Vec<SocketAddr>> {
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("URL needs a port"))?;
    let host = url.host_str().ok_or_else(|| anyhow!("URL needs a host"))?;
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(vec![SocketAddr::new(ip, port)])
    } else {
        tokio::net::lookup_host((host, port))
            .await
            .map(|addresses| addresses.collect())
            .map_err(|_| anyhow!("cannot resolve web host"))
    }
}

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(matches!(a, 0 | 10 | 127)
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && (b == 168 || b == 0 || (b == 88 && c == 99)))
                || (a == 198 && matches!(b, 18 | 19))
                || ip.is_documentation())
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return public_ip(ip.into());
            }
            let s = ip.segments();
            // Keep transition/translation mechanisms from tunnelling a denied
            // IPv4 destination (NAT64, Teredo, 6to4). Ordinary global unicast
            // currently lives in 2000::/3; mapped addresses were checked above.
            !(s[0] & 0xe000 != 0x2000
                || s[0] == 0x2002
                || (s[0] == 0x2001 && s[1] < 0x0200)
                || ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || s[0] & 0xfe00 == 0xfc00
                || s[0] & 0xffc0 == 0xfe80
                || s[0] & 0xffc0 == 0xfec0
                || s[0] == 0
                || (s[0] == 0x2001 && s[1] == 0xdb8))
        }
    }
}

pub(crate) fn html_content(html: &str) -> Result<(String, String)> {
    let title_re = Regex::new(r"(?is)<title\b[^>]*>(.*?)</title\s*>")?;
    let title = title_re
        .captures(html)
        .map(|c| html_text(&c[1]))
        .transpose()?
        .unwrap_or_default();
    let mut clean = html.to_owned();
    for tag in ["script", "style", "nav", "title"] {
        clean = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}\s*>"))?
            .replace_all(&clean, "")
            .into_owned();
    }
    let content = html2text::from_read(clean.as_bytes(), 120)
        .map_err(|_| anyhow!("cannot convert web HTML"))?;
    Ok((title, content.trim().to_owned()))
}

pub(crate) fn html_text(html: &str) -> Result<String> {
    html2text::config::plain_no_decorate()
        .string_from_read(html.as_bytes(), 1000)
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .map_err(|_| anyhow!("cannot read search HTML"))
}
