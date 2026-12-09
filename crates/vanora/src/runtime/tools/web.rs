//! `web_fetch` fetches one URL with a bounded response, and `web_search` queries
//! a configured search backend and normalizes its hits.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::Value;

use crate::runtime::CancellationToken;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_VANORA_QUERY_CHARS: usize = 8_000;
const VANORA_SEARCH_ENDPOINT: &str = "https://vanora.dev/v1/alpha/search";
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
            .or_else(|| nat64_embedded_ipv4(ip))
            .map_or_else(|| is_private_v6(ip), is_private_v4),
    };
    if private {
        bail!("web_fetch refuses private or local address {ip}");
    }
    Ok(())
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 0.0.0.0/8 ("this network", RFC 1122), e.g. 0.0.0.1 routes to localhost on Linux.
        || a == 0
        // 100.64.0.0/10 (Shared Address Space / CGNAT, cloud IMDS, Tailscale).
        || (a == 100 && (64..=127).contains(&b))
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
}

/// The IPv4 address embedded in a well-known-prefix NAT64 address
/// (64:ff9b::/96, RFC 6052). A host with a NAT64 route translates such an
/// address to the embedded IPv4, so the private-address check has to see it.
fn nat64_embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    (segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0]).then(|| {
        Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        )
    })
}

fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let lowercase = html.to_ascii_lowercase();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let after_lt = &rest[1..];
        if !after_lt
            .starts_with(|ch: char| ch.is_ascii_alphabetic() || matches!(ch, '/' | '!' | '?'))
        {
            output.push('<');
            rest = after_lt;
            continue;
        }
        let mut quote = None;
        let end = after_lt.bytes().position(|byte| match quote {
            Some(delimiter) => {
                if byte == delimiter {
                    quote = None;
                }
                false
            }
            None if matches!(byte, b'\'' | b'"') => {
                quote = Some(byte);
                false
            }
            None => byte == b'>',
        });
        let Some(end) = end else {
            break;
        };
        let tag = &after_lt[..end];
        let closing_tag = tag.strip_prefix('/');
        let name = closing_tag
            .unwrap_or(tag)
            .split(['/', ' ', '\t', '\r', '\n', '\x0c'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        rest = &after_lt[end + 1..];
        if closing_tag.is_none() && matches!(name.as_str(), "script" | "style") {
            let lower_rest = &lowercase[html.len() - rest.len()..];
            let closing = format!("</{name}");
            let close = lower_rest.match_indices(&closing).find(|(index, _)| {
                lower_rest
                    .as_bytes()
                    .get(index + closing.len())
                    .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
            });
            let Some((start, _)) = close else {
                rest = "";
                break;
            };
            let Some(end) = rest[start..].find('>') else {
                rest = "";
                break;
            };
            rest = &rest[start + end + 1..];
            continue;
        }
        if matches!(
            name.as_str(),
            "p" | "br" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        ) {
            output.push('\n');
        }
    }
    output.push_str(rest);
    let decoded = output
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    decoded
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A search backend normalized to the shape this tool returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SearchProvider {
    Vanora,
    Custom,
    Tavily,
    Exa,
    Firecrawl,
    Parallel,
    TinyFish,
}

impl SearchProvider {
    /// The providers `random` may pick from. Both `custom` and `vanora` stay
    /// out: `VANORA_SEARCH_URL` pins an operator endpoint, and Vanora's first-party
    /// gateway is billed against the user's Vanora account rather than rotated
    /// across third-party vendor keys.
    const RANDOM_POOL: [Self; 5] = [
        Self::Tavily,
        Self::Exa,
        Self::Firecrawl,
        Self::Parallel,
        Self::TinyFish,
    ];

    /// Parses a `VANORA_SEARCH_PROVIDER` value. `None` means "random".
    fn from_name(name: &str) -> Result<Option<Self>> {
        match name.trim().to_ascii_lowercase().as_str() {
            "random" => Ok(None),
            "vanora" => Ok(Some(Self::Vanora)),
            "custom" => Ok(Some(Self::Custom)),
            "tavily" => Ok(Some(Self::Tavily)),
            "exa" => Ok(Some(Self::Exa)),
            "firecrawl" => Ok(Some(Self::Firecrawl)),
            "parallel" => Ok(Some(Self::Parallel)),
            "tinyfish" => Ok(Some(Self::TinyFish)),
            _ => bail!(
                "unknown VANORA_SEARCH_PROVIDER; use vanora, tavily, exa, firecrawl, parallel, tinyfish, custom, random, or disabled"
            ),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Vanora => "vanora",
            Self::Custom => "custom",
            Self::Tavily => "tavily",
            Self::Exa => "exa",
            Self::Firecrawl => "firecrawl",
            Self::Parallel => "parallel",
            Self::TinyFish => "tinyfish",
        }
    }

    /// The environment variable holding the API key. The custom backend reads
    /// its key at send time because a key is optional there, and `vanora` also
    /// resolves stored `~/.vanora/auth.json` credentials on the async path.
    fn key_var(self) -> &'static str {
        match self {
            Self::Vanora => "VANORA_DEV_API_KEY",
            Self::Custom => "VANORA_SEARCH_API_KEY",
            Self::Tavily => "TAVILY_API_KEY",
            Self::Exa => "EXA_API_KEY",
            Self::Firecrawl => "FIRECRAWL_API_KEY",
            Self::Parallel => "PARALLEL_API_KEY",
            Self::TinyFish => "TINYFISH_API_KEY",
        }
    }

    /// A provider can serve a request when the configuration it cannot run
    /// without is present.
    fn available(self, env: &dyn Fn(&str) -> Option<String>) -> bool {
        let configured = |name: &str| env(name).is_some_and(|value| !value.trim().is_empty());
        match self {
            Self::Custom => configured("VANORA_SEARCH_URL"),
            other => configured(other.key_var()),
        }
    }

    /// Reads results from a backend response. Each backend names its fields
    /// differently, so every normalization lives in this one function.
    fn parse_hits(self, value: &Value) -> Result<Vec<SearchHit>> {
        match self {
            Self::Vanora => parse_vanora(value),
            Self::Custom => {
                parse_results(value, "custom", |result| hit_from(result, "snippet", &[]))
            }
            Self::Tavily => parse_results(value, "tavily", |result| {
                // Tavily calls the snippet `content`.
                hit_from(result, "content", &[])
            }),
            Self::Exa => parse_results(value, "exa", |result| {
                // `text` is often absent; the highlight list is the fallback.
                hit_from(result, "text", &["highlights"])
            }),
            // Firecrawl nests its hits under `data.web`, not at the top level.
            Self::Firecrawl => {
                let results = value
                    .get("data")
                    .and_then(|data| data.get("web"))
                    .and_then(Value::as_array)
                    .context("firecrawl response is missing a `data.web` array")?;
                Ok(results
                    .iter()
                    .map(|result| hit_from(result, "description", &[]))
                    .collect())
            }
            Self::Parallel => parse_results(value, "parallel", |result| {
                hit_from(result, "excerpt", &["excerpts"])
            }),
            // TinyFish documents an explicit `position`, so sort on it.
            Self::TinyFish => parse_tinyfish(value),
        }
    }
}

/// One normalized search hit.
#[derive(Debug, PartialEq, Eq)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

/// Normalizes a single provider result object. `text_field` names the string
/// that carries the snippet; `list_fields` name arrays joined when that string
/// is missing or empty.
fn hit_from(result: &Value, text_field: &str, list_fields: &[&str]) -> SearchHit {
    let mut snippet = result
        .get(text_field)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    for field in list_fields {
        if !snippet.is_empty() {
            break;
        }
        if let Some(items) = result.get(*field).and_then(Value::as_array) {
            snippet = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>()
                .join(" … ");
        }
    }
    SearchHit {
        title: result
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("(untitled)")
            .to_owned(),
        url: result
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        snippet: snippet.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

fn parse_results(
    value: &Value,
    provider: &str,
    normalize: impl Fn(&Value) -> SearchHit,
) -> Result<Vec<SearchHit>> {
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .with_context(|| format!("{provider} response is missing a `results` array"))?;
    Ok(results.iter().map(normalize).collect())
}

/// Reads a TinyFish response. Hits carrying a `position` come first, sorted on
/// it; hits without one keep their arrival order after them.
fn parse_tinyfish(value: &Value) -> Result<Vec<SearchHit>> {
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .context("tinyfish response is missing a `results` array")?;
    let mut hits: Vec<(Option<u64>, SearchHit)> = results
        .iter()
        .map(|result| {
            let position = result.get("position").and_then(Value::as_u64);
            (position, hit_from(result, "snippet", &[]))
        })
        .collect();
    // A stable sort keeps the server order for ties and for missing positions.
    hits.sort_by_key(|(position, _)| match position {
        Some(position) => (0, *position),
        None => (1, 0),
    });
    Ok(hits.into_iter().map(|(_, hit)| hit).collect())
}

/// Reads a Vanora `/v1/alpha/search` response. `results` is optional when no
/// hits match (`output: "No search results."`), so an omitted or null `results`
/// alongside a string `output` normalizes to an empty list while malformed
/// payloads still fail.
fn parse_vanora(value: &Value) -> Result<Vec<SearchHit>> {
    match value.get("results") {
        Some(Value::Array(results)) => Ok(results
            .iter()
            .map(|result| hit_from(result, "snippet", &[]))
            .collect()),
        None | Some(Value::Null) if value.get("output").is_some_and(Value::is_string) => {
            Ok(Vec::new())
        }
        _ => bail!("vanora response is missing a `results` array"),
    }
}

/// The outcome of one request to one backend.
enum SearchAttempt {
    Ok(Vec<SearchHit>),
    /// The backend asked us to slow down; it stays parked until the instant.
    RateLimited(Instant),
    Failed(anyhow::Error),
}

/// How the configured providers share the work.
enum Route {
    /// One provider: chosen explicitly, or implied by configured credentials.
    Single {
        provider: SearchProvider,
        vanora: VanoraAuthSource,
    },
    /// Load-balancing across the providers whose keys are configured.
    Random,
}

enum VanoraAuthSource {
    NotVanora,
    /// `VANORA_SEARCH_PROVIDER=vanora`: resolve lazily after cooldown checks,
    /// allowing `VANORA_API_KEY` as a generic fallback.
    Explicit,
    /// Implicitly selected because Vanora credentials were already resolved.
    PreResolved(String),
}

/// In-memory routing state shared by direct and scripted calls in one session.
/// Only the disable switch is inherited by a child session.
#[derive(Clone, Debug, Default)]
pub(crate) struct SearchSession {
    disabled: Arc<AtomicBool>,
    routing: Arc<Mutex<RoutingState>>,
    #[cfg(test)]
    env_disabled_override: Option<bool>,
}

#[derive(Debug, Default)]
struct RoutingState {
    pinned: Option<SearchProvider>,
    // Keyed by the fixed provider enum; no queries or credentials are stored.
    cooldowns: HashMap<SearchProvider, Instant>,
}

pub(crate) fn search_disabled_by_env() -> bool {
    std::env::var("VANORA_SEARCH_PROVIDER")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("disabled"))
}

impl SearchSession {
    /// Makes fixtures independent of the process environment without changing it.
    #[cfg(test)]
    fn with_env_disabled_for_test(disabled: bool) -> Self {
        Self {
            env_disabled_override: Some(disabled),
            ..Self::default()
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.disabled.load(Ordering::Relaxed) && !self.disabled_by_env()
    }

    fn disabled_by_env(&self) -> bool {
        #[cfg(test)]
        if let Some(disabled) = self.env_disabled_override {
            return disabled;
        }
        search_disabled_by_env()
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.disabled.store(!enabled, Ordering::Relaxed);
    }

    pub(crate) fn child(&self) -> Self {
        Self {
            disabled: Arc::clone(&self.disabled),
            #[cfg(test)]
            env_disabled_override: self.env_disabled_override,
            ..Self::default()
        }
    }

    fn routing(&self) -> std::sync::MutexGuard<'_, RoutingState> {
        self.routing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn parked_for(&self, provider: SearchProvider, now: Instant) -> Option<Duration> {
        let remaining = self
            .routing()
            .cooldowns
            .get(&provider)?
            .saturating_duration_since(now);
        (!remaining.is_zero()).then_some(remaining)
    }

    fn park(&self, provider: SearchProvider, until: Instant) {
        let mut routing = self.routing();
        let deadline = routing.cooldowns.entry(provider).or_insert(until);
        *deadline = (*deadline).max(until);
        if routing.pinned == Some(provider) {
            routing.pinned = None;
        }
    }
}

/// How long a provider stays parked after a rate limit when the backend sends
/// no usable `Retry-After`.
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);
/// A bogus `Retry-After` must not park a provider for the rest of the session.
const MAX_COOLDOWN: Duration = Duration::from_secs(60 * 60);

/// Counts searches so that new sessions do not all start on the same provider.
static NEXT_PROVIDER: AtomicUsize = AtomicUsize::new(0);

/// Chooses the first provider of a random search. The rotation is derived from
/// a counter mixed with the query rather than an RNG, to avoid a dependency and
/// to make the choice reproducible in tests.
fn rotation_start(query: &str, providers: usize) -> usize {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    query.hash(&mut hasher);
    let counter = NEXT_PROVIDER.fetch_add(1, Ordering::Relaxed);
    ((hasher.finish() as usize) % providers + counter % providers) % providers
}

async fn read_search_body(
    response: reqwest::Response,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>> {
    let too_large = || {
        anyhow::anyhow!(
            "web_search response exceeds {} MiB",
            MAX_SEARCH_BYTES / (1024 * 1024)
        )
    };
    if response
        .content_length()
        .is_some_and(|len| len > MAX_SEARCH_BYTES as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("web_search cancelled"),
        chunk = stream.next() => chunk,
    } {
        // Do not retain reqwest errors, which can include the URL (and query).
        let chunk = chunk.map_err(|_| anyhow::anyhow!("read web_search response failed"))?;
        if chunk.len() > MAX_SEARCH_BYTES - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn api_key(provider: SearchProvider, env: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    let var = provider.key_var();
    env(var)
        .filter(|key| !key.trim().is_empty())
        .with_context(|| format!("web_search provider {} requires {var}", provider.name()))
}

fn sensitive_header(value: &str) -> Result<HeaderValue> {
    let mut header = HeaderValue::from_str(value)
        .map_err(|_| anyhow::anyhow!("web_search API key is not a valid header value"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn bearer_header(key: &str) -> Result<HeaderValue> {
    sensitive_header(&format!("Bearer {key}"))
}

fn build_vanora_request(
    client: &reqwest::Client,
    endpoint: &str,
    query: &str,
    limit: u64,
    credential: &str,
) -> Result<reqwest::RequestBuilder> {
    if query.chars().count() > MAX_VANORA_QUERY_CHARS {
        bail!("web_search query exceeds {MAX_VANORA_QUERY_CHARS} characters");
    }
    if credential.trim().is_empty() {
        bail!(
            "web_search provider vanora requires Vanora credentials; sign in with /login vanora or set VANORA_DEV_API_KEY"
        );
    }
    Ok(client
        .post(endpoint)
        .header(AUTHORIZATION, bearer_header(credential)?)
        .json(&serde_json::json!({
            "commands": {"search_query": [{"q": query}]},
            "settings": {"max_results": limit},
        })))
}

/// Builds the request for one provider. Each body follows its vendor's
/// documented search schema, and they are not interchangeable.
fn build_request(
    client: &reqwest::Client,
    provider: SearchProvider,
    query: &str,
    limit: u64,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<reqwest::RequestBuilder> {
    if provider == SearchProvider::Vanora {
        return build_vanora_request(
            client,
            VANORA_SEARCH_ENDPOINT,
            query,
            limit,
            &api_key(provider, env)?,
        );
    }
    let endpoint = match provider {
        SearchProvider::Vanora => unreachable!(),
        SearchProvider::Custom => env("VANORA_SEARCH_URL")
            .context("web_search backend is not configured; set VANORA_SEARCH_URL")?,
        SearchProvider::Tavily => "https://api.tavily.com/search".to_owned(),
        SearchProvider::Exa => "https://api.exa.ai/search".to_owned(),
        SearchProvider::Firecrawl => "https://api.firecrawl.dev/v2/search".to_owned(),
        SearchProvider::Parallel => "https://api.parallel.ai/v1/search".to_owned(),
        SearchProvider::TinyFish => "https://api.search.tinyfish.ai/".to_owned(),
    };
    let request = match provider {
        SearchProvider::Vanora => unreachable!(),
        SearchProvider::Custom => {
            let mut request = client
                .post(endpoint)
                .json(&serde_json::json!({"query": query, "limit": limit}));
            if let Some(key) = env("VANORA_SEARCH_API_KEY").filter(|key| !key.trim().is_empty()) {
                request = request.header(AUTHORIZATION, bearer_header(&key)?);
            }
            request
        }
        SearchProvider::Tavily => client
            .post(endpoint)
            .header(AUTHORIZATION, bearer_header(&api_key(provider, env)?)?)
            .json(&serde_json::json!({"query": query, "max_results": limit})),
        SearchProvider::Exa => client
            .post(endpoint)
            .header("x-api-key", sensitive_header(&api_key(provider, env)?)?)
            .json(&serde_json::json!({
                "query": query, "numResults": limit, "contents": {"highlights": true},
            })),
        SearchProvider::Firecrawl => client
            .post(endpoint)
            .header(AUTHORIZATION, bearer_header(&api_key(provider, env)?)?)
            .json(&serde_json::json!({"query": query, "limit": limit})),
        SearchProvider::Parallel => client
            .post(endpoint)
            .header("x-api-key", sensitive_header(&api_key(provider, env)?)?)
            // Repeating the query as the objective keeps one question intact.
            .json(&serde_json::json!({
                "search_queries": [query],
                "objective": query,
                "advanced_settings": {"max_results": limit},
            })),
        SearchProvider::TinyFish => client
            .get(endpoint)
            .header("x-api-key", sensitive_header(&api_key(provider, env)?)?)
            .query(&[("query", query)]),
    };
    Ok(request)
}

async fn send_search_request(
    provider: SearchProvider,
    request: Result<reqwest::RequestBuilder>,
    cancellation: &CancellationToken,
) -> SearchAttempt {
    let request = match request {
        Ok(request) => request,
        Err(error) => return SearchAttempt::Failed(error),
    };
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            return SearchAttempt::Failed(anyhow::anyhow!("web_search cancelled"));
        }
        response = request.send() => match response {
            Ok(response) => response,
            Err(_) => return SearchAttempt::Failed(anyhow::anyhow!(
                "web_search provider {} request failed", provider.name()
            )),
        },
    };
    match classify_response(provider, response, cancellation).await {
        Ok(outcome) => outcome,
        Err(error) => SearchAttempt::Failed(error),
    }
}

/// Sends one request and normalizes the response.
async fn attempt(
    client: &reqwest::Client,
    provider: SearchProvider,
    query: &str,
    limit: u64,
    env: &(dyn Fn(&str) -> Option<String> + Sync + Send),
    cancellation: &CancellationToken,
) -> SearchAttempt {
    send_search_request(
        provider,
        build_request(client, provider, query, limit, env),
        cancellation,
    )
    .await
}

async fn classify_response(
    provider: SearchProvider,
    response: reqwest::Response,
    cancellation: &CancellationToken,
) -> Result<SearchAttempt> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let rate_limited = || {
        let wait = retry_after.as_deref().map_or(DEFAULT_COOLDOWN, cooldown);
        SearchAttempt::RateLimited(Instant::now() + wait)
    };
    // Status is enough; an oversized, stalled, or malformed body cannot
    // turn a confirmed throttle into another kind of error.
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Ok(rate_limited());
    }
    let http_error = || {
        anyhow::anyhow!(
            "web_search provider {} returned HTTP {status}",
            provider.name()
        )
    };
    let tinyfish_error = provider == SearchProvider::TinyFish && status.is_client_error();
    if !(status.is_success() || tinyfish_error) {
        return Err(http_error());
    }
    let body = read_search_body(response, cancellation).await?;
    let value = serde_json::from_slice(&body);
    if provider == SearchProvider::TinyFish && value.as_ref().is_ok_and(reports_tinyfish_rate_limit)
    {
        return Ok(rate_limited());
    }
    if !status.is_success() {
        return Err(http_error());
    }
    // Never include a response body or serde's diagnostics in an error.
    let value = value.map_err(|_| {
        anyhow::anyhow!(
            "web_search provider {} returned invalid JSON",
            provider.name()
        )
    })?;
    Ok(SearchAttempt::Ok(provider.parse_hits(&value)?))
}

fn reports_tinyfish_rate_limit(value: &Value) -> bool {
    value["error"]["code"].as_str() == Some("RATE_LIMIT_EXCEEDED")
}

/// How long a provider stays parked after a rate limit. `Retry-After` may be a
/// number of seconds or an HTTP date; both forms are honored.
fn cooldown(raw: &str) -> Duration {
    let raw = raw.trim();
    let wait = if let Ok(seconds) = raw.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        // A date already in the past means the wait is over, which is a
        // different case from an unreadable header that needs the default.
        match parse_http_date(raw) {
            Some(at) => at.duration_since(SystemTime::now()).unwrap_or_default(),
            None => DEFAULT_COOLDOWN,
        }
    };
    wait.min(MAX_COOLDOWN)
}

/// Parses an HTTP date into a system time. RFC 9110 allows three formats:
/// `Sun, 06 Nov 1994 08:49:37 GMT`, `Sunday, 06-Nov-94 08:49:37 GMT`, and
/// `Sun Nov  6 08:49:37 1994`.
fn parse_http_date(raw: &str) -> Option<SystemTime> {
    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const LONG_WEEKDAYS: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    fn digits(value: &str, width: usize) -> Option<u16> {
        if value.len() != width || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    }

    let weekday_with_comma = |weekday: &str, names: &[&str]| {
        weekday
            .strip_suffix(',')
            .is_some_and(|day| names.contains(&day))
    };
    let fields: Vec<_> = raw.split(' ').collect();
    let (day, month, year, clock) = match fields.as_slice() {
        [weekday, day, month, year, clock, "GMT"] if weekday_with_comma(weekday, &WEEKDAYS) => {
            (digits(day, 2)?, *month, digits(year, 4)?, *clock)
        }
        [weekday, date, clock, "GMT"] if weekday_with_comma(weekday, &LONG_WEEKDAYS) => {
            let (day, rest) = date.split_once('-')?;
            let (month, year) = rest.split_once('-')?;
            let year = digits(year, 2)?;
            // Keep the existing two-digit year window of 1970–2069.
            let year = year + if year < 70 { 2_000 } else { 1_900 };
            (digits(day, 2)?, month, year, *clock)
        }
        // asctime has no zone token and uses a leading space for a one-digit day.
        [weekday, month, "", day, clock, year] if WEEKDAYS.contains(weekday) => {
            (digits(day, 1)?, *month, digits(year, 4)?, *clock)
        }
        [weekday, month, day, clock, year] if WEEKDAYS.contains(weekday) => {
            (digits(day, 2)?, *month, digits(year, 4)?, *clock)
        }
        _ => return None,
    };

    let month = MONTHS.iter().position(|&name| name == month)?;
    let month = time::Month::try_from(month as u8 + 1).ok()?;
    let date = time::Date::from_calendar_date(i32::from(year), month, day as u8).ok()?;
    let (hour, rest) = clock.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    let second = digits(second, 2)?;
    if second > 60 {
        return None;
    }
    // Preserve HTTP's leap-second spelling, rounding 60 down to 59.
    let time = time::Time::from_hms(
        digits(hour, 2)? as u8,
        digits(minute, 2)? as u8,
        second.min(59) as u8,
    )
    .ok()?;
    let seconds = u64::try_from(date.with_time(time).assume_utc().unix_timestamp()).ok()?;
    std::time::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

/// Renders hits for the model, deduplicated by URL and capped at `limit` so a
/// provider that ignores the requested size cannot flood the context.
fn render_hits(provider: SearchProvider, hits: &[SearchHit], limit: u64) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut output = String::new();
    let mut shown = 0_u64;
    for hit in hits {
        if shown >= limit {
            break;
        }
        // A hit without a URL cannot be deduplicated, so it is always shown.
        if !hit.url.is_empty() && !seen.insert(hit.url.as_str()) {
            continue;
        }
        shown += 1;
        output.push_str(&format!(
            "{shown}. {}\n   {}\n   {}\n",
            hit.title, hit.url, hit.snippet
        ));
    }
    if output.is_empty() {
        return "No search results.".to_owned();
    }
    format!("Results from {}:\n{output}", provider.name())
}

/// Search the configured providers and render the hits. The custom backend
/// selected by `VANORA_SEARCH_URL` keeps its original request and response
/// shape, so existing deployments see no behavior change.
pub(crate) async fn search(
    input: &Value,
    cancellation: &CancellationToken,
    session: &SearchSession,
) -> Result<String> {
    let env = |name: &str| std::env::var(name).ok();
    search_with(
        input,
        cancellation,
        session,
        &env,
        VANORA_SEARCH_ENDPOINT,
        crate::runtime::provider::resolve_vanora_search_credential,
    )
    .await
}

async fn search_with<R, Fut>(
    input: &Value,
    cancellation: &CancellationToken,
    session: &SearchSession,
    env: &(dyn Fn(&str) -> Option<String> + Sync + Send),
    vanora_endpoint: &str,
    mut resolve_vanora: R,
) -> Result<String>
where
    R: FnMut(bool) -> Fut,
    Fut: Future<Output = Result<Option<String>>>,
{
    check_search_ready(session, cancellation)?;
    let query = crate::runtime::permissions::web_search_query(input)
        .context("web_search requires a non-empty string `query`")?;
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20);
    let route = match env("VANORA_SEARCH_PROVIDER") {
        Some(selection) => match SearchProvider::from_name(&selection)? {
            Some(provider) => Route::Single {
                provider,
                vanora: if provider == SearchProvider::Vanora {
                    VanoraAuthSource::Explicit
                } else {
                    VanoraAuthSource::NotVanora
                },
            },
            None => Route::Random,
        },
        // Without the selector, third-party vendor keys stay ignored, a
        // configured VANORA_SEARCH_URL wins first, and Vanora API credentials
        // serve as the default backend when present.
        None if SearchProvider::Custom.available(env) => Route::Single {
            provider: SearchProvider::Custom,
            vanora: VanoraAuthSource::NotVanora,
        },
        None => {
            let credential = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("web_search cancelled"),
                resolved = resolve_vanora(false) => resolved?,
            }
            .context(
                "web_search backend is not configured; sign in with /login vanora, set VANORA_DEV_API_KEY, or set VANORA_SEARCH_URL",
            )?;
            Route::Single {
                provider: SearchProvider::Vanora,
                vanora: VanoraAuthSource::PreResolved(credential),
            }
        }
    };
    let client = search_client(matches!(
        route,
        Route::Single {
            provider: SearchProvider::Custom,
            ..
        }
    ))?;
    match route {
        Route::Single { provider, vanora } => {
            search_selected(
                &client,
                provider,
                vanora,
                query,
                limit,
                cancellation,
                session,
                env,
                vanora_endpoint,
                resolve_vanora,
            )
            .await
        }
        Route::Random => search_rotating(&client, query, limit, cancellation, session, env).await,
    }
}

fn search_client(custom: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .retry(reqwest::retry::never());
    // Keep the legacy redirect behavior for the custom endpoint. Vendor keys
    // must never be sent to a server named by a redirect response.
    if !custom {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    builder
        .build()
        .map_err(|_| anyhow::anyhow!("build web_search client failed"))
}

fn check_search_ready(session: &SearchSession, cancellation: &CancellationToken) -> Result<()> {
    if cancellation.is_cancelled() {
        bail!("web_search cancelled");
    }
    if !session.enabled() {
        bail!("web_search is disabled");
    }
    Ok(())
}

fn rate_limit_error(provider: SearchProvider, wait: Duration) -> anyhow::Error {
    let wait = wait.as_secs_f64().ceil() as u64;
    anyhow::anyhow!(
        "web_search provider {} is rate limited; retry in about {wait}s",
        provider.name()
    )
}

/// Runs one explicitly selected provider. A rate limit on an explicit choice is
/// reported instead of rotated, because the operator asked for that backend.
#[allow(clippy::too_many_arguments)]
async fn search_selected<R, Fut>(
    client: &reqwest::Client,
    provider: SearchProvider,
    vanora: VanoraAuthSource,
    query: &str,
    limit: u64,
    cancellation: &CancellationToken,
    session: &SearchSession,
    env: &(dyn Fn(&str) -> Option<String> + Sync + Send),
    vanora_endpoint: &str,
    mut resolve_vanora: R,
) -> Result<String>
where
    R: FnMut(bool) -> Fut,
    Fut: Future<Output = Result<Option<String>>>,
{
    check_search_ready(session, cancellation)?;
    if let Some(wait) = session.parked_for(provider, Instant::now()) {
        return Err(rate_limit_error(provider, wait));
    }
    let outcome = match vanora {
        VanoraAuthSource::NotVanora => {
            attempt(client, provider, query, limit, env, cancellation).await
        }
        VanoraAuthSource::Explicit => {
            let credential = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("web_search cancelled"),
                resolved = resolve_vanora(true) => resolved?,
            }
            .context(
                "web_search provider vanora requires Vanora credentials; sign in with /login vanora or set VANORA_DEV_API_KEY",
            )?;
            send_search_request(
                provider,
                build_vanora_request(client, vanora_endpoint, query, limit, &credential),
                cancellation,
            )
            .await
        }
        VanoraAuthSource::PreResolved(credential) => {
            send_search_request(
                provider,
                build_vanora_request(client, vanora_endpoint, query, limit, &credential),
                cancellation,
            )
            .await
        }
    };
    match outcome {
        SearchAttempt::Ok(hits) => Ok(render_hits(provider, &hits, limit)),
        SearchAttempt::RateLimited(until) => {
            session.park(provider, until);
            Err(rate_limit_error(
                provider,
                until.saturating_duration_since(Instant::now()),
            ))
        }
        SearchAttempt::Failed(error) => Err(error),
    }
}

/// Runs the `random` route: start at the pinned or rotated provider, move on
/// when one is rate limited, and fail fast when all of them are parked.
async fn search_rotating(
    client: &reqwest::Client,
    query: &str,
    limit: u64,
    cancellation: &CancellationToken,
    session: &SearchSession,
    // `+ Sync + Send` keeps the future `Send` so callers may spawn it.
    env: &(dyn Fn(&str) -> Option<String> + Sync + Send),
) -> Result<String> {
    let mut available: Vec<SearchProvider> = SearchProvider::RANDOM_POOL
        .into_iter()
        .filter(|provider| provider.available(env))
        .collect();
    if available.is_empty() {
        bail!(
            "web_search has no provider configured; with VANORA_SEARCH_PROVIDER=random set at least one of TAVILY_API_KEY, EXA_API_KEY, FIRECRAWL_API_KEY, PARALLEL_API_KEY, or TINYFISH_API_KEY"
        );
    }
    let start = session
        .routing()
        .pinned
        .and_then(|pinned| available.iter().position(|provider| *provider == pinned))
        .unwrap_or_else(|| rotation_start(query, available.len()));
    available.rotate_left(start);
    try_rotating_providers(available, limit, cancellation, session, |provider| {
        attempt(client, provider, query, limit, env, cancellation)
    })
    .await
}

async fn try_rotating_providers<F: Future<Output = SearchAttempt>>(
    available: Vec<SearchProvider>,
    limit: u64,
    cancellation: &CancellationToken,
    session: &SearchSession,
    mut send: impl FnMut(SearchProvider) -> F,
) -> Result<String> {
    let mut parked = Vec::new();
    for provider in available {
        check_search_ready(session, cancellation)?;
        if let Some(wait) = session.parked_for(provider, Instant::now()) {
            parked.push(rate_limit_error(provider, wait).to_string());
            continue;
        }
        match send(provider).await {
            SearchAttempt::Ok(hits) => {
                let mut routing = session.routing();
                if routing
                    .cooldowns
                    .get(&provider)
                    .is_none_or(|until| *until <= Instant::now())
                {
                    routing.pinned = Some(provider);
                }
                drop(routing);
                return Ok(render_hits(provider, &hits, limit));
            }
            SearchAttempt::RateLimited(until) => {
                session.park(provider, until);
                let wait = until.saturating_duration_since(Instant::now());
                parked.push(rate_limit_error(provider, wait).to_string());
            }
            // Do not send the query to another provider on any other error.
            SearchAttempt::Failed(error) => return Err(error),
        }
    }
    check_search_ready(session, cancellation)?;
    bail!("{}", parked.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn random_falls_back_only_on_confirmed_throttling() {
        let cancellation = CancellationToken::new();
        let session = SearchSession::with_env_disabled_for_test(false);
        let providers = vec![SearchProvider::Exa, SearchProvider::TinyFish];
        let mut attempted = Vec::new();
        let error =
            try_rotating_providers(providers.clone(), 1, &cancellation, &session, |provider| {
                attempted.push(provider);
                std::future::ready(SearchAttempt::Failed(anyhow::anyhow!("HTTP 422")))
            })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "HTTP 422");
        assert_eq!(attempted, [SearchProvider::Exa]);

        attempted.clear();
        try_rotating_providers(providers.clone(), 1, &cancellation, &session, |provider| {
            attempted.push(provider);
            std::future::ready(if provider == SearchProvider::Exa {
                SearchAttempt::RateLimited(Instant::now() + DEFAULT_COOLDOWN)
            } else {
                SearchAttempt::Ok(Vec::new())
            })
        })
        .await
        .unwrap();
        assert_eq!(attempted, providers);
        assert_eq!(session.routing().pinned, Some(SearchProvider::TinyFish));
        assert!(
            session
                .parked_for(SearchProvider::Exa, Instant::now())
                .is_some()
        );

        let session = SearchSession::with_env_disabled_for_test(false);
        attempted.clear();
        let error = try_rotating_providers(providers, 1, &cancellation, &session, |provider| {
            attempted.push(provider);
            cancellation.cancel();
            std::future::ready(SearchAttempt::RateLimited(
                Instant::now() + DEFAULT_COOLDOWN,
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "web_search cancelled");
        assert_eq!(attempted, [SearchProvider::Exa]);
    }

    /// Renders a custom-backend response with the legacy entry point. The
    /// production `search` path calls `SearchProvider::parse_hits` directly.
    fn format_search_results(value: &Value) -> Result<String> {
        let hits = SearchProvider::Custom.parse_hits(value)?;
        Ok(render_hits(SearchProvider::Custom, &hits, 20))
    }

    #[test]
    fn rejects_private_addresses() {
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            // Well-known-prefix NAT64 addresses embed the IPv4 address a
            // host with a NAT64 route would translate them to.
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
        ] {
            let ip: IpAddr = host.parse().expect("ip");
            assert!(ensure_public_ip(ip).is_err(), "{host}");
        }
        assert!(ensure_public_ip("93.184.216.34".parse().expect("ip")).is_ok());
        // A NAT64 address embedding a public IPv4 stays public.
        assert!(ensure_public_ip("64:ff9b::5db8:85a3".parse().expect("ip")).is_ok());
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
    fn strips_tags_scripts_and_entities() {
        let text = html_to_text("<h1>Title</h1><script>bad()</script><p>One &amp; two</p>");
        assert_eq!(text, "Title\nOne & two");
    }

    #[test]
    fn fetch_text_preserves_literal_text_and_skips_raw_script_content() {
        assert_eq!(
            html_to_text("1 < 2<br/>3 &amp;lt; 4 <"),
            "1 < 2\n3 &lt; 4 <"
        );
        assert_eq!(
            html_to_text("before<script>const x = '</scripture>';</SCRIPT>after"),
            "beforeafter"
        );
        assert_eq!(html_to_text("visible<style>unclosed"), "visible");
        assert_eq!(
            html_to_text("<div>Price</div><span>Tax</span><p>Alpha</p>Beta"),
            "Price\nTax\nAlpha\nBeta"
        );
        assert_eq!(
            html_to_text(r#"<p title="a > b">One<!-- x > y --> two</p>"#),
            "One two"
        );
    }

    fn hit(title: &str, url: &str, snippet: &str) -> SearchHit {
        SearchHit {
            title: title.to_owned(),
            url: url.to_owned(),
            snippet: snippet.to_owned(),
        }
    }

    #[test]
    fn parses_the_custom_backend_protocol() {
        let value = serde_json::json!({
            "results": [{"title": "Example", "url": "https://example.com", "snippet": "A result"}]
        });
        let text = format_search_results(&value).expect("format");
        assert!(text.contains("Example"));
        assert!(text.contains("https://example.com"));
        assert!(text.contains("A result"));
    }

    #[test]
    fn parses_tavily_content_as_the_snippet() {
        let value = serde_json::json!({
            "query": "rust",
            "results": [{"title": "Rust", "url": "https://rust-lang.org", "content": "A language"}]
        });
        let hits = SearchProvider::Tavily.parse_hits(&value).expect("parse");
        assert_eq!(
            hits,
            vec![hit("Rust", "https://rust-lang.org", "A language")]
        );
    }

    #[test]
    fn parses_exa_and_falls_back_to_highlights() {
        let value = serde_json::json!({
            "results": [
                {"title": "With text", "url": "https://a.example", "text": "Body text"},
                {"title": "Highlights only", "url": "https://b.example", "highlights": ["first", "second"]}
            ]
        });
        let hits = SearchProvider::Exa.parse_hits(&value).expect("parse");
        assert_eq!(hits[0].snippet, "Body text");
        // The highlight array is joined because Exa often omits `text`.
        assert_eq!(hits[1].snippet, "first … second");
    }

    #[test]
    fn parses_firecrawl_data_web() {
        let value = serde_json::json!({
            "success": true,
            "data": {"web": [{"title": "Fire", "url": "https://fire.example", "description": "Crawl"}]}
        });
        let hits = SearchProvider::Firecrawl.parse_hits(&value).expect("parse");
        assert_eq!(hits, vec![hit("Fire", "https://fire.example", "Crawl")]);
        // A top-level `results` array is not the Firecrawl shape.
        let wrong = serde_json::json!({"results": []});
        assert!(SearchProvider::Firecrawl.parse_hits(&wrong).is_err());
    }

    #[test]
    fn parses_parallel_and_joins_excerpts() {
        let value = serde_json::json!({
            "results": [{"url": "https://p.example", "title": "Parallel", "excerpts": ["one", "two"]}]
        });
        let hits = SearchProvider::Parallel.parse_hits(&value).expect("parse");
        assert_eq!(
            hits,
            vec![hit("Parallel", "https://p.example", "one … two")]
        );
    }

    #[test]
    fn parses_tinyfish_in_position_order() {
        let value = serde_json::json!({
            "results": [
                {"title": "Third", "url": "https://c.example", "snippet": "c", "position": 3},
                {"title": "First", "url": "https://a.example", "snippet": "a", "position": 1},
                {"title": "Second", "url": "https://b.example", "snippet": "b", "position": 2}
            ]
        });
        let hits = SearchProvider::TinyFish.parse_hits(&value).expect("parse");
        let order: Vec<&str> = hits.iter().map(|hit| hit.url.as_str()).collect();
        assert_eq!(
            order,
            [
                "https://a.example",
                "https://b.example",
                "https://c.example"
            ]
        );
    }

    #[test]
    fn normalizes_missing_titles_and_whitespace() {
        let value = serde_json::json!({
            "results": [{"url": "https://a.example", "content": "  spaced\n out  "}]
        });
        let hits = SearchProvider::Tavily.parse_hits(&value).expect("parse");
        assert_eq!(
            hits,
            vec![hit("(untitled)", "https://a.example", "spaced out")]
        );
    }

    #[test]
    fn reads_the_provider_selector() {
        assert_eq!(
            SearchProvider::from_name("vanora").unwrap(),
            Some(SearchProvider::Vanora)
        );
        assert_eq!(
            SearchProvider::from_name("tavily").unwrap(),
            Some(SearchProvider::Tavily)
        );
        assert_eq!(
            SearchProvider::from_name(" Parallel ").unwrap(),
            Some(SearchProvider::Parallel)
        );
        assert_eq!(SearchProvider::from_name("random").unwrap(), None);
        assert!(SearchProvider::from_name("bing").is_err());
    }

    #[test]
    fn parses_vanora_alpha_search_hits_and_empty_outputs() {
        let value = serde_json::json!({
            "output": "Vanora Docs\nhttps://vanora.dev/docs\nUnified gateway docs.",
            "encrypted_output": null,
            "results": [{
                "type": "text_result",
                "ref_id": "https://vanora.dev/docs",
                "title": "Vanora Docs",
                "url": "https://vanora.dev/docs",
                "snippet": "Unified gateway docs."
            }]
        });
        let hits = SearchProvider::Vanora.parse_hits(&value).expect("parse");
        assert_eq!(
            hits,
            vec![hit(
                "Vanora Docs",
                "https://vanora.dev/docs",
                "Unified gateway docs."
            )]
        );

        let omitted = serde_json::json!({
            "output": "No search results.",
            "encrypted_output": null
        });
        assert!(
            SearchProvider::Vanora
                .parse_hits(&omitted)
                .unwrap()
                .is_empty()
        );

        let null_results = serde_json::json!({
            "output": "No search results.",
            "results": null
        });
        assert!(
            SearchProvider::Vanora
                .parse_hits(&null_results)
                .unwrap()
                .is_empty()
        );

        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"error": {"message": "bad"}}),
            serde_json::json!({"output": "No search results.", "results": "invalid"}),
        ] {
            assert!(
                SearchProvider::Vanora.parse_hits(&malformed).is_err(),
                "{malformed}"
            );
        }
    }

    async fn mock_search_response(raw: String) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            socket.write_all(raw.as_bytes()).await.unwrap();
        });
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://{addr}"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn classifies_429_before_an_oversized_body() {
        let response = mock_search_response(format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nRetry-After: 30\r\n\r\n",
            MAX_SEARCH_BYTES + 1,
        ))
        .await;
        let now = Instant::now();
        let attempt = classify_response(SearchProvider::Exa, response, &CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(attempt, SearchAttempt::RateLimited(until)
            if until >= now + Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn only_tinyfishs_exact_error_code_can_throttle_without_a_429() {
        let cancellation = CancellationToken::new();
        for (provider, status, code, rate_limited) in [
            (
                SearchProvider::Parallel,
                "422 Unprocessable Entity",
                "RATE_LIMIT_EXCEEDED",
                false,
            ),
            (
                SearchProvider::Tavily,
                "432 Quota",
                "RATE_LIMIT_EXCEEDED",
                false,
            ),
            (SearchProvider::Exa, "200 OK", "RATE_LIMIT_EXCEEDED", false),
            (
                SearchProvider::TinyFish,
                "200 OK",
                "RATE_LIMIT_EXCEEDED",
                true,
            ),
            (SearchProvider::TinyFish, "200 OK", "QUOTA_EXCEEDED", false),
            (
                SearchProvider::TinyFish,
                "200 OK",
                "FAKE_RATE_LIMIT_EXCEEDED",
                false,
            ),
        ] {
            let body = serde_json::json!({"error": {"code": code}}).to_string();
            let response = mock_search_response(format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ))
            .await;
            let outcome = classify_response(provider, response, &cancellation).await;
            if rate_limited {
                assert!(matches!(outcome, Ok(SearchAttempt::RateLimited(_))));
            } else {
                assert!(outcome.is_err(), "{provider:?}: {status}: {code}");
            }
        }
    }

    #[test]
    fn builds_documented_requests_without_exposing_credentials_in_debug() {
        let env = |name: &str| {
            let value = if name == "VANORA_SEARCH_URL" {
                "https://search.example/v1"
            } else {
                "sample-secret"
            };
            Some(value.to_owned())
        };
        let client = reqwest::Client::new();
        let build = |provider| {
            build_request(&client, provider, "sample query", 4, &env)
                .unwrap()
                .build()
                .unwrap()
        };
        let body = |request: &reqwest::Request| -> Value {
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap()
        };
        let parallel = build(SearchProvider::Parallel);
        assert_eq!(parallel.url().as_str(), "https://api.parallel.ai/v1/search");
        assert_eq!(body(&parallel)["advanced_settings"]["max_results"], 4);
        let exa = build(SearchProvider::Exa);
        assert_eq!(body(&exa)["contents"]["highlights"], true);
        let tinyfish = build(SearchProvider::TinyFish);
        assert_eq!(tinyfish.method(), reqwest::Method::GET);
        assert_eq!(tinyfish.url().query(), Some("query=sample+query"));
        let legacy = build(SearchProvider::Custom);
        assert_eq!(legacy.url().as_str(), "https://search.example/v1");
        assert_eq!(legacy.method(), reqwest::Method::POST);
        assert_eq!(
            body(&legacy),
            serde_json::json!({"query": "sample query", "limit": 4})
        );
        let vanora = build(SearchProvider::Vanora);
        assert_eq!(vanora.url().as_str(), "https://vanora.dev/v1/alpha/search");
        assert_eq!(vanora.method(), reqwest::Method::POST);
        assert_eq!(
            body(&vanora),
            serde_json::json!({
                "commands": {"search_query": [{"q": "sample query"}]},
                "settings": {"max_results": 4}
            })
        );
        let oversized_query = "a".repeat(MAX_VANORA_QUERY_CHARS + 1);
        assert!(
            build_vanora_request(
                &client,
                VANORA_SEARCH_ENDPOINT,
                &oversized_query,
                4,
                "sample-secret",
            )
            .is_err()
        );
        for request in [
            vanora,
            parallel,
            exa,
            tinyfish,
            legacy,
            build(SearchProvider::Tavily),
            build(SearchProvider::Firecrawl),
        ] {
            let headers = request.headers();
            let key = headers
                .get("x-api-key")
                .or_else(|| headers.get(AUTHORIZATION))
                .unwrap();
            assert!(key.is_sensitive());
            assert!(!format!("{request:?}").contains("sample-secret"));
        }
        let error = sensitive_header("sample-secret\n").unwrap_err();
        assert!(!format!("{error:#}").contains("sample-secret"));
    }

    #[test]
    fn reads_retry_after_seconds_and_dates() {
        assert_eq!(cooldown("30"), Duration::from_secs(30));
        assert_eq!(cooldown(" 7 "), Duration::from_secs(7));
        // An unreadable header falls back to the default instead of parking for
        // the life of the session.
        assert_eq!(cooldown("soon"), DEFAULT_COOLDOWN);
        // A date in the past means the wait is already over.
        assert_eq!(cooldown("Thu, 01 Jan 1970 00:00:00 GMT"), Duration::ZERO);
        // A date far in the future is clamped so a bogus header cannot park a
        // provider for years.
        assert_eq!(cooldown("Fri, 31 Dec 9999 23:59:59 GMT"), MAX_COOLDOWN);
    }

    #[test]
    fn parses_http_dates_in_all_three_forms() {
        let epoch = |raw: &str, seconds: u64| {
            assert_eq!(
                parse_http_date(raw),
                Some(std::time::UNIX_EPOCH + Duration::from_secs(seconds)),
                "{raw}"
            );
        };
        // 1994-11-06T08:49:37Z in all three RFC 9110 formats.
        epoch("Sun, 06 Nov 1994 08:49:37 GMT", 784_111_777);
        epoch("Sunday, 06-Nov-94 08:49:37 GMT", 784_111_777);
        epoch("Sun Nov  6 08:49:37 1994", 784_111_777);
        epoch("Tue, 29 Feb 2000 00:00:00 GMT", 951_782_400);
        epoch("Sat, 31 Dec 2016 23:59:60 GMT", 1_483_228_799);
        assert!(parse_http_date("not a date").is_none());
    }

    #[test]
    fn malformed_retry_after_dates_use_the_default_cooldown() {
        // Future-looking dates would hit the cap if accepted.
        for raw in [
            "Sat, 06 Nov 2094 08:49:37 UTC",
            "Sat, 06 Nov 2094 08:49:37 gmt",
            "Sat, 06 Nov 2094 08:49:37",
            "Wednesday, 06-Nov-69 08:49:37",
            "Wednesday, 06-Nov-69 08:49:37 PST",
            "Wednesday, 06-Nov-69 08:49:37 GMT extra",
            "Wednesday, 06-Nov-69-extra 08:49:37 GMT",
            "Sat Nov  6 08:49:37 2094 GMT",
            "Sat, 06 Nov 2094 24:00:00 GMT",
            "Sat, 06 Nov 2094 08:60:00 GMT",
            "Sat, 06 Nov 2094 08:49:-1 GMT",
            "Sat, 06 Nov 2094 08:49:61 GMT",
            "Sat, 06 Nov 2094 8:49:37 GMT",
            "Fri, 31 Apr 2094 00:00:00 GMT",
            "Mon, 29 Feb 2100 00:00:00 GMT",
            "Sat, 06 November 2094 08:49:37 GMT",
            "Sat, 06 Nov 69 08:49:37 GMT",
        ] {
            assert_eq!(cooldown(raw), DEFAULT_COOLDOWN, "{raw}");
        }
    }

    #[test]
    fn provider_pins_and_cooldowns_are_session_scoped() {
        let session = SearchSession::with_env_disabled_for_test(false);
        let snapshot = session.clone();
        let child = session.child();
        let unrelated = SearchSession::default();
        let provider = SearchProvider::TinyFish;
        let now = Instant::now();
        session.routing().pinned = Some(provider);
        assert_eq!(snapshot.routing().pinned, Some(provider));
        assert_eq!(child.routing().pinned, None);
        session.park(provider, now + Duration::from_secs(2));
        assert_eq!(snapshot.routing().pinned, None);
        assert_eq!(
            snapshot.parked_for(provider, now),
            Some(Duration::from_secs(2))
        );
        assert!(child.parked_for(provider, now).is_none());
        assert!(unrelated.parked_for(provider, now).is_none());
        assert!(
            snapshot
                .parked_for(provider, now + Duration::from_secs(2))
                .is_none()
        );
        assert!(snapshot.enabled());
        assert!(child.enabled());
        session.set_enabled(false);
        assert!(!snapshot.enabled());
        assert!(!child.enabled());
    }

    #[test]
    fn rotates_the_starting_provider() {
        // A zero divisor would panic, so an empty pool returns before calling
        // this; guard the arithmetic for every other size.
        for providers in 1..=SearchProvider::RANDOM_POOL.len() {
            for query in ["rust", "", "a much longer query with spaces"] {
                let start = rotation_start(query, providers);
                assert!(start < providers, "{query:?} over {providers}");
            }
        }
        // Consecutive searches advance by exactly one provider for one query,
        // so repeated queries reach every provider and the arithmetic cannot
        // collapse onto a subset. The counter is process-global and other tests
        // bump it, but only the difference between two calls is asserted.
        for query in ["rust", "deterministic"] {
            let providers = SearchProvider::RANDOM_POOL.len();
            let mut first = rotation_start(query, providers);
            for _ in 0..providers {
                let next = rotation_start(query, providers);
                assert_eq!(next, (first + 1) % providers, "{query:?}");
                first = next;
            }
        }
    }

    #[test]
    fn selects_available_providers_and_ignores_the_rest() {
        let env = |name: &str| match name {
            "EXA_API_KEY" => Some("exa-key".to_owned()),
            // A blank key counts as unset, matching how the request reads it.
            "TAVILY_API_KEY" => Some("   ".to_owned()),
            "VANORA_SEARCH_URL" => Some("https://search.example/v1".to_owned()),
            _ => None,
        };
        let available: Vec<SearchProvider> = SearchProvider::RANDOM_POOL
            .into_iter()
            .filter(|provider| provider.available(&env))
            .collect();
        assert_eq!(available, vec![SearchProvider::Exa]);
        assert!(SearchProvider::Custom.available(&env));
        assert!(!SearchProvider::TinyFish.available(&env));
    }

    #[test]
    fn ssrf_validation_blocks_cgnat_and_zero_network() {
        for blocked in [
            "0.0.0.0",
            "0.0.0.1",
            "0.255.255.255",
            "100.64.0.0",
            "100.100.100.200",
            "100.127.255.255",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                ensure_public_ip(ip).is_err(),
                "expected {blocked} to be refused"
            );
        }
        for allowed in ["100.63.255.255", "100.128.0.0", "1.1.1.1"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                ensure_public_ip(ip).is_ok(),
                "expected {allowed} to be allowed"
            );
        }
    }

    #[tokio::test]
    async fn routes_default_and_explicit_vanora_searches_offline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_once(response_raw: String) -> (String, tokio::task::JoinHandle<String>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0_u8; 4096];
                let mut total = 0;
                loop {
                    let read = socket.read(&mut buf[total..]).await.unwrap();
                    assert_ne!(read, 0, "unexpected EOF before HTTP body");
                    total += read;
                    let text = String::from_utf8_lossy(&buf[..total]);
                    if let Some((headers, rest)) = text.split_once("\r\n\r\n") {
                        let expected = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|len| len.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if rest.len() >= expected {
                            socket.write_all(response_raw.as_bytes()).await.unwrap();
                            return text.into_owned();
                        }
                    }
                }
            });
            (format!("http://{addr}/v1/alpha/search"), handle)
        }

        let cancellation = CancellationToken::new();
        let session = SearchSession::with_env_disabled_for_test(false);
        let input = serde_json::json!({"query": "vanora alpha search", "limit": 3});

        // 1. Unset VANORA_SEARCH_PROVIDER + unset VANORA_SEARCH_URL + Vanora auth => Vanora.
        let body = serde_json::json!({
            "output": "Alpha\nhttps://vanora.dev/docs\nUnified search.",
            "encrypted_output": null,
            "results": [{
                "type": "text_result",
                "ref_id": "https://vanora.dev/docs",
                "title": "Alpha",
                "url": "https://vanora.dev/docs",
                "snippet": "Unified search."
            }]
        })
        .to_string();
        let (endpoint, handle) = serve_once(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let mut allow_generic_flags = Vec::new();
        let empty_env = |_: &str| None;
        let rendered = search_with(
            &input,
            &cancellation,
            &session,
            &empty_env,
            &endpoint,
            |allow_generic| {
                allow_generic_flags.push(allow_generic);
                std::future::ready(Ok(Some("vanora-oauth-token".to_owned())))
            },
        )
        .await
        .unwrap();
        let raw_request = handle.await.unwrap();
        assert_eq!(allow_generic_flags, [false]);
        assert!(raw_request.starts_with("POST /v1/alpha/search HTTP/1.1\r\n"));
        assert!(
            raw_request
                .to_ascii_lowercase()
                .contains("authorization: bearer vanora-oauth-token\r\n")
        );
        assert!(rendered.starts_with("Results from vanora:\n1. Alpha\n"));

        // 2. VANORA_SEARCH_URL takes precedence when VANORA_SEARCH_PROVIDER is unset.
        let custom_body = serde_json::json!({
            "results": [{"title": "Custom", "url": "https://custom.example", "snippet": "Pinned"}]
        })
        .to_string();
        let (custom_url, custom_handle) = serve_once(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{custom_body}",
            custom_body.len()
        ))
        .await;
        let custom_env = |name: &str| (name == "VANORA_SEARCH_URL").then(|| custom_url.clone());
        let custom_rendered = search_with(
            &input,
            &cancellation,
            &session,
            &custom_env,
            "http://127.0.0.1:1/unused",
            |_| -> std::future::Ready<Result<Option<String>>> {
                panic!("VANORA_SEARCH_URL must win without resolving Vanora credentials")
            },
        )
        .await
        .unwrap();
        custom_handle.await.unwrap();
        assert!(custom_rendered.starts_with("Results from custom:\n1. Custom\n"));

        // 3. Explicit VANORA_SEARCH_PROVIDER=vanora passes allow_generic=true and honors cooldowns.
        let explicit_env =
            |name: &str| (name == "VANORA_SEARCH_PROVIDER").then(|| "vanora".to_owned());
        let (throttled_endpoint, throttled_handle) = serve_once(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 45\r\nContent-Length: 0\r\n\r\n"
                .to_owned(),
        )
        .await;
        let mut explicit_flags = Vec::new();
        let throttle_err = search_with(
            &input,
            &cancellation,
            &session,
            &explicit_env,
            &throttled_endpoint,
            |allow_generic| {
                explicit_flags.push(allow_generic);
                std::future::ready(Ok(Some("generic-key".to_owned())))
            },
        )
        .await
        .unwrap_err();
        throttled_handle.await.unwrap();
        assert_eq!(explicit_flags, [true]);
        assert!(
            throttle_err
                .to_string()
                .contains("web_search provider vanora is rate limited")
        );

        // Cooldown rejects before attempting credential resolution again.
        let parked_err = search_with(
            &input,
            &cancellation,
            &session,
            &explicit_env,
            "http://127.0.0.1:1/unused",
            |_| -> std::future::Ready<Result<Option<String>>> {
                panic!("parked provider must fail before resolving credentials")
            },
        )
        .await
        .unwrap_err();
        assert!(
            parked_err
                .to_string()
                .contains("web_search provider vanora is rate limited")
        );

        // 4. Unconfigured default route fails clearly.
        let fresh_session = SearchSession::with_env_disabled_for_test(false);
        let unconfigured = search_with(
            &input,
            &cancellation,
            &fresh_session,
            &empty_env,
            VANORA_SEARCH_ENDPOINT,
            |_| std::future::ready(Ok(None)),
        )
        .await
        .unwrap_err();
        assert!(
            unconfigured
                .to_string()
                .contains("web_search backend is not configured")
        );
    }
}
