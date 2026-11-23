//! HTTP clients shared across provider, classifier, and image requests.
//!
//! Building a reqwest client loads the TLS root store and starts an empty
//! connection pool, so a client per request or per subagent pays a fresh TLS
//! handshake every time. Requests whose clients have identical builder
//! settings share one client instead.
//!
//! A pooled connection is driven by a task on the runtime that opened it, and
//! that task dies with its runtime. Sharing one client across runtimes (every
//! `#[tokio::test]` builds its own) could hand a request a connection whose
//! driver is gone, so the shared clients are kept per runtime.

use std::sync::{Mutex, PoisonError};

use reqwest::{
    Client,
    header::{Entry, HeaderMap},
};

/// Builder settings a shared client was created with. Clients built with
/// different settings are never merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientSettings {
    /// `Client::builder()` with no changes.
    Default,
    /// [`super::http_client_builder`] with this idle timeout in milliseconds;
    /// zero means no idle timeout.
    IdleTimeout(u64),
}

struct CachedClient {
    runtime: tokio::runtime::Id,
    settings: ClientSettings,
    client: Client,
}

/// Bound on cached clients. A process normally runs one or two runtimes; the
/// bound keeps test binaries, which start a runtime per test, from
/// accumulating clients for runtimes that have already shut down.
const MAX_CACHED_CLIENTS: usize = 8;

static CLIENTS: Mutex<Vec<CachedClient>> = Mutex::new(Vec::new());

/// A client equivalent to `Client::builder().build()`, shared with other
/// requests on the current runtime.
pub(crate) fn shared_default_client() -> reqwest::Result<Client> {
    shared_client(ClientSettings::Default, || Client::builder().build())
}

/// A client equivalent to [`super::http_client_builder`]`().build()`, which
/// enforces the configured idle timeout, shared with other provider requests
/// on the current runtime.
pub(crate) fn shared_provider_client() -> reqwest::Result<Client> {
    // The idle timeout is part of the key because it can be reconfigured at
    // runtime; a client built under the old setting must not be reused.
    shared_client(
        ClientSettings::IdleTimeout(super::http_idle_timeout_ms()),
        || super::http_client_builder().build(),
    )
}

fn shared_client(
    settings: ClientSettings,
    build: impl FnOnce() -> reqwest::Result<Client>,
) -> reqwest::Result<Client> {
    // Outside a runtime there is no driver to tie connections to; behave as
    // before and give the caller its own client.
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return build();
    };
    shared_client_in(&CLIENTS, handle.id(), settings, build)
}

fn shared_client_in(
    cache: &Mutex<Vec<CachedClient>>,
    runtime: tokio::runtime::Id,
    settings: ClientSettings,
    build: impl FnOnce() -> reqwest::Result<Client>,
) -> reqwest::Result<Client> {
    if let Some(client) = cached_client(cache, runtime, settings) {
        return Ok(client);
    }
    // Build outside the lock: loading the TLS root store can take a while.
    let client = build()?;
    let mut clients = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(cached) = clients
        .iter()
        .find(|cached| cached.runtime == runtime && cached.settings == settings)
    {
        // Another caller won the race; share its client so both use one pool.
        return Ok(cached.client.clone());
    }
    if clients.len() >= MAX_CACHED_CLIENTS {
        clients.remove(0);
    }
    clients.push(CachedClient {
        runtime,
        settings,
        client: client.clone(),
    });
    Ok(client)
}

fn cached_client(
    cache: &Mutex<Vec<CachedClient>>,
    runtime: tokio::runtime::Id,
    settings: ClientSettings,
) -> Option<Client> {
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|cached| cached.runtime == runtime && cached.settings == settings)
        .map(|cached| cached.client.clone())
}

/// Add `defaults` to a request's headers the way reqwest applies a client's
/// default headers: only for names the request does not already carry, using
/// the first default value for each name.
pub(crate) fn apply_default_headers(headers: &mut HeaderMap, defaults: &HeaderMap) {
    for (name, value) in defaults {
        if let Entry::Vacant(entry) = headers.entry(name) {
            entry.insert(value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn runtime_id() -> tokio::runtime::Id {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(async { tokio::runtime::Handle::current().id() })
    }

    /// Fetch a client from `cache` and report whether it had to be built.
    fn fetch(
        cache: &Mutex<Vec<CachedClient>>,
        runtime: tokio::runtime::Id,
        settings: ClientSettings,
    ) -> bool {
        let mut built = false;
        shared_client_in(cache, runtime, settings, || {
            built = true;
            Client::builder().build()
        })
        .expect("client");
        built
    }

    #[test]
    fn clients_are_shared_per_runtime_and_setting() {
        let cache = Mutex::new(Vec::new());
        let first_runtime = runtime_id();
        let second_runtime = runtime_id();
        assert_ne!(first_runtime, second_runtime);

        assert!(fetch(&cache, first_runtime, ClientSettings::Default));
        assert!(!fetch(&cache, first_runtime, ClientSettings::Default));
        assert!(fetch(&cache, first_runtime, ClientSettings::IdleTimeout(1)));
        assert!(fetch(&cache, first_runtime, ClientSettings::IdleTimeout(2)));
        assert!(fetch(&cache, second_runtime, ClientSettings::Default));
        assert!(!fetch(&cache, second_runtime, ClientSettings::Default));
        assert_eq!(cache.lock().unwrap().len(), 4);
    }

    #[test]
    fn the_cache_drops_its_oldest_client_when_full() {
        let cache = Mutex::new(Vec::new());
        let runtimes = (0..=MAX_CACHED_CLIENTS)
            .map(|_| runtime_id())
            .collect::<Vec<_>>();
        for runtime in &runtimes {
            assert!(fetch(&cache, *runtime, ClientSettings::Default));
        }
        assert_eq!(cache.lock().unwrap().len(), MAX_CACHED_CLIENTS);
        assert!(fetch(&cache, runtimes[0], ClientSettings::Default));
        assert!(!fetch(
            &cache,
            runtimes[MAX_CACHED_CLIENTS],
            ClientSettings::Default
        ));
    }

    #[tokio::test]
    async fn shared_clients_resolve_inside_a_runtime() {
        shared_default_client().expect("default client");
        shared_provider_client().expect("provider client");
    }

    #[test]
    fn default_headers_fill_only_missing_names() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request", HeaderValue::from_static("request"));
        headers.insert("x-shared", HeaderValue::from_static("request"));
        let mut defaults = HeaderMap::new();
        defaults.insert("x-shared", HeaderValue::from_static("model"));
        defaults.insert("x-model", HeaderValue::from_static("model"));
        apply_default_headers(&mut headers, &defaults);
        assert_eq!(headers["x-request"], "request");
        assert_eq!(headers["x-shared"], "request");
        assert_eq!(headers["x-model"], "model");
        assert_eq!(headers.len(), 3);
    }
}
