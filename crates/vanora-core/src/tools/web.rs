//! Minimal `web_fetch`: fetch a URL, bound the response, and return text.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::Value;

use crate::CancellationToken;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_CAPACITY: usize = 32;

struct CacheEntry {
    fetched_at: Instant,
    text: String,
}

static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached(url: &str) -> Option<String> {
    let mut entries = cache().lock().ok()?;
    let entry = entries.get(url)?;
    if entry.fetched_at.elapsed() < CACHE_TTL {
        return Some(entry.text.clone());
    }
    entries.remove(url);
    None
}

fn store(url: String, text: String) {
    let Ok(mut entries) = cache().lock() else {
        return;
    };
    if entries.len() >= CACHE_CAPACITY
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, entry)| entry.fetched_at)
            .map(|(url, _)| url.clone())
    {
        entries.remove(&oldest);
    }
    entries.insert(
        url,
        CacheEntry {
            fetched_at: Instant::now(),
            text,
        },
    );
}

pub(crate) async fn fetch(input: &Value, cancellation: &CancellationToken) -> Result<String> {
    let raw = input
        .get("url")
        .and_then(Value::as_str)
        .context("web_fetch requires a string `url`")?;
    let url = reqwest::Url::parse(raw).with_context(|| format!("invalid URL {raw:?}"))?;
    validate_url(&url)?;
    if let Some(text) = cached(url.as_str()) {
        return Ok(text);
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        // Proxies may resolve the host themselves, bypassing our resolver.
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .build()
        .context("build web_fetch client")?;
    let mut current = url.clone();
    let mut redirects = 0;
    let response = loop {
        let request = client.get(current.clone()).send();
        let response = tokio::select! {
            _ = cancellation.cancelled() => bail!("web_fetch cancelled"),
            response = request => response.context("web_fetch request failed")?,
        };
        if !response.status().is_redirection() {
            break response;
        }
        if redirects >= 5 {
            bail!("web_fetch exceeded the redirect limit");
        }
        redirects += 1;
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .context("web_fetch redirect is missing a Location header")?;
        current = current
            .join(location)
            .with_context(|| format!("invalid web_fetch redirect {location:?}"))?;
        validate_url(&current)?;
    };
    if !response.status().is_success() {
        bail!("web_fetch returned HTTP {}", response.status());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_html = content_type.contains("text/html") || content_type.contains("application/xhtml");
    let is_text =
        is_html || content_type.starts_with("text/") || content_type.contains("application/json");
    if !is_text {
        bail!("web_fetch does not return content type {content_type:?}");
    }

    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = tokio::select! {
        _ = cancellation.cancelled() => bail!("web_fetch cancelled"),
        chunk = stream.next() => chunk,
    } {
        let chunk = chunk.context("read web_fetch response")?;
        if body.len() + chunk.len() > MAX_BYTES {
            bail!(
                "web_fetch response exceeds {} MiB",
                MAX_BYTES / (1024 * 1024)
            );
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&body);
    let text = if is_html {
        html_to_text(&text)
    } else {
        text.into_owned()
    };
    store(url.as_str().to_owned(), text.clone());
    Ok(text)
}

fn validate_url(url: &reqwest::Url) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("web_fetch only supports http and https");
    }
    if let Some(domain) = url.domain() {
        if domain
            .trim_end_matches('.')
            .eq_ignore_ascii_case("localhost")
        {
            bail!("web_fetch refuses localhost");
        }
        return Ok(());
    }
    // The connector bypasses DNS for IP literals. The URL serializes IPv6 in brackets.
    let ip = url
        .host_str()
        .context("web_fetch URL has no host")?
        .trim_matches(['[', ']'])
        .parse()
        .context("invalid web_fetch IP address")?;
    ensure_public_ip(ip)
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str();
            let addresses: Vec<_> = tokio::net::lookup_host((host, 0))
                .await
                .with_context(|| format!("resolve web_fetch host {host:?}"))?
                .collect();
            if addresses.is_empty() {
                return Err(anyhow::anyhow!("web_fetch host {host:?} did not resolve").into());
            }
            for address in &addresses {
                ensure_public_ip(address.ip())?;
            }
            // Give the connector the exact addresses checked above. It applies the URL port.
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn ensure_public_ip(ip: IpAddr) -> Result<()> {
    let private = match ip {
        IpAddr::V4(ip) => is_private_v4(ip),
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map_or_else(|| is_private_v6(ip), is_private_v4),
    };
    if private {
        bail!("web_fetch refuses private or local address {ip}");
    }
    Ok(())
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
}

fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        let tag = rest[start + 1..start + end].trim().to_ascii_lowercase();
        let name = tag.split_whitespace().next().unwrap_or("");
        if matches!(name, "script" | "style") {
            let closing = format!("</{name}");
            let Some(close_start) = rest[start + end + 1..].to_ascii_lowercase().find(&closing)
            else {
                break;
            };
            let after = start + end + 1 + close_start;
            let Some(close_end) = rest[after..].find('>') else {
                break;
            };
            rest = &rest[after + close_end + 1..];
            continue;
        }
        if matches!(
            name,
            "p" | "br" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        ) {
            output.push('\n');
        }
        rest = &rest[start + end + 1..];
    }
    output.push_str(rest);
    let decoded = output
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    decoded
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Search through an operator-configured JSON backend. The endpoint receives
/// `{"query", "limit"}` and returns `{"results":[{"title","url","snippet"}]}`.
pub(crate) async fn search(input: &Value, cancellation: &CancellationToken) -> Result<String> {
    let query = input
        .get("query")
        .and_then(Value::as_str)
        .filter(|query| !query.trim().is_empty())
        .context("web_search requires a non-empty string `query`")?;
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20);
    let endpoint = std::env::var("VANORA_SEARCH_URL")
        .context("web_search backend is not configured; set VANORA_SEARCH_URL")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("build web_search client")?;
    let mut request = client
        .post(endpoint)
        .json(&serde_json::json!({"query": query.trim(), "limit": limit}));
    if let Ok(key) = std::env::var("VANORA_SEARCH_API_KEY") {
        request = request.bearer_auth(key);
    }
    let response = tokio::select! {
        _ = cancellation.cancelled() => bail!("web_search cancelled"),
        response = request.send() => response.context("web_search request failed")?,
    };
    if !response.status().is_success() {
        bail!("web_search returned HTTP {}", response.status());
    }
    if let Some(length) = response.content_length()
        && length > MAX_BYTES as u64
    {
        bail!(
            "web_search response exceeds {} MiB",
            MAX_BYTES / (1024 * 1024)
        );
    }
    let body = response.bytes().await.context("read web_search response")?;
    if body.len() > MAX_BYTES {
        bail!(
            "web_search response exceeds {} MiB",
            MAX_BYTES / (1024 * 1024)
        );
    }
    let value: Value = serde_json::from_slice(&body).context("parse web_search response")?;
    format_search_results(&value)
}

fn format_search_results(value: &Value) -> Result<String> {
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .context("web_search response is missing a `results` array")?;
    if results.is_empty() {
        return Ok("No search results.".to_owned());
    }
    let mut output = String::new();
    for (index, result) in results.iter().enumerate() {
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("(untitled)");
        let url = result.get("url").and_then(Value::as_str).unwrap_or("");
        let snippet = result.get("snippet").and_then(Value::as_str).unwrap_or("");
        output.push_str(&format!("{}. {title}\n   {url}\n   {snippet}\n", index + 1));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_private_addresses() {
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = host.parse().expect("ip");
            assert!(ensure_public_ip(ip).is_err(), "{host}");
        }
        assert!(ensure_public_ip("93.184.216.34".parse().expect("ip")).is_ok());
    }

    #[test]
    fn validates_url_literals_before_connecting() {
        for target in ["http://[::1]/", "http://127.0.0.1/", "http://localhost./"] {
            let url = reqwest::Url::parse(target).unwrap();
            assert!(validate_url(&url).is_err(), "{target}");
        }
        let url = reqwest::Url::parse("https://[2606:4700:4700::1111]/").unwrap();
        assert!(validate_url(&url).is_ok());
    }

    #[tokio::test]
    async fn web_resolver_rejects_local_addresses() {
        let result = PublicDns.resolve("localhost".parse().unwrap()).await;
        assert!(result.is_err());
    }

    #[test]
    fn caches_a_fetch_by_url() {
        let url = "https://cache-test.invalid/page";
        assert!(cached(url).is_none());
        store(url.to_owned(), "cached body".to_owned());
        assert_eq!(cached(url).as_deref(), Some("cached body"));
    }

    #[test]
    fn formats_search_results() {
        let value = serde_json::json!({
            "results": [{"title": "Example", "url": "https://example.com", "snippet": "A result"}]
        });
        let text = format_search_results(&value).expect("format");
        assert!(text.contains("Example"));
        assert!(text.contains("https://example.com"));
        assert!(text.contains("A result"));
    }

    #[test]
    fn strips_tags_scripts_and_entities() {
        let text = html_to_text("<h1>Title</h1><script>bad()</script><p>One &amp; two</p>");
        assert_eq!(text, "Title\nOne & two");
    }
}
