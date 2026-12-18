//! Provider-scoped dynamic catalog discovery compatible with Pi's pi.dev feed.
//!
//! Pi's runtime catalog source is the per-provider `pi.dev` endpoint. It is
//! separate from the build-time `models.dev`, OpenRouter, Vercel AI Gateway,
//! and Radius sources used to generate Pi's checked-in model data.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::classifier::ClassifierModel;
use crate::runtime::images::{ImagesModel, OPENROUTER_CHAT_IMAGES_API, OPENROUTER_IMAGES_API};

use super::{
    ModelCapabilities, ModelCost, ModelInputLimits, ModelRecord, PI_CATALOG_COMPAT_VERSION,
    static_models,
};

pub const DEFAULT_REMOTE_CATALOG_URL: &str = "https://pi.dev";
pub const REMOTE_CATALOG_REFRESH_INTERVAL_MS: u64 = 4 * 60 * 60 * 1_000;
pub const REMOTE_CATALOG_REQUEST_TIMEOUT_MS: u64 = 4_000;
/// Deployment override for [`REMOTE_CATALOG_REFRESH_INTERVAL_MS`].
const REMOTE_CATALOG_REFRESH_INTERVAL_ENV: &str = "VANORA_MODEL_CATALOG_REFRESH_INTERVAL_MS";
/// Deployment override for [`REMOTE_CATALOG_REQUEST_TIMEOUT_MS`].
const REMOTE_CATALOG_REQUEST_TIMEOUT_ENV: &str = "VANORA_MODEL_CATALOG_REQUEST_TIMEOUT_MS";
const REMOTE_CATALOG_TYPES: &str = "chat,image,classifier";
const BUNDLED_CATALOG_MANIFEST: &str = include_str!("pi-catalog-manifest.json");

/// A non-chat catalog payload retained verbatim alongside its typed view.
///
/// The current Rust image and classifier model structs do not cover every
/// field in Pi's shared `BaseModel` schema, so this payload keeps round-tripping
/// lossless for fields that are not represented by those structs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRawTypedModel {
    pub model_type: String,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_error: Option<String>,
}

/// Parsed provider catalog split into the three model types supported by Pi.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TypedProviderCatalog {
    pub models: Vec<ModelRecord>,
    pub images: Vec<ImagesModel>,
    pub classifiers: Vec<ClassifierModel>,
    pub raw_typed_models: Vec<RemoteRawTypedModel>,
}

/// Persistable cache entry for one provider's dynamic model catalog.
///
/// Timestamps use Unix milliseconds, matching the Pi model-store format.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelCatalogCache {
    #[serde(default)]
    pub models: Vec<ModelRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagesModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classifiers: Vec<ClassifierModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_typed_models: Vec<RemoteRawTypedModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

impl RemoteModelCatalogCache {
    fn has_models(&self) -> bool {
        !self.models.is_empty()
            || !self.images.is_empty()
            || !self.classifiers.is_empty()
            || !self.raw_typed_models.is_empty()
    }

    /// Return the remote overlay only when the server catalog is newer than
    /// the local catalog snapshot, matching Pi's remote-catalog freshness rule.
    pub fn models_newer_than(&self, local_generated_at_ms: u64) -> &[ModelRecord] {
        if self
            .last_modified
            .is_some_and(|last_modified| last_modified > local_generated_at_ms)
        {
            &self.models
        } else {
            &[]
        }
    }

    pub fn images_newer_than(&self, local_generated_at_ms: u64) -> &[ImagesModel] {
        if self
            .last_modified
            .is_some_and(|last_modified| last_modified > local_generated_at_ms)
        {
            &self.images
        } else {
            &[]
        }
    }

    pub fn classifiers_newer_than(&self, local_generated_at_ms: u64) -> &[ClassifierModel] {
        if self
            .last_modified
            .is_some_and(|last_modified| last_modified > local_generated_at_ms)
        {
            &self.classifiers
        } else {
            &[]
        }
    }

    pub fn raw_typed_models_newer_than(
        &self,
        local_generated_at_ms: u64,
    ) -> &[RemoteRawTypedModel] {
        if self
            .last_modified
            .is_some_and(|last_modified| last_modified > local_generated_at_ms)
        {
            &self.raw_typed_models
        } else {
            &[]
        }
    }

    pub fn catalog_newer_than(&self, local_generated_at_ms: u64) -> TypedProviderCatalog {
        TypedProviderCatalog {
            models: self.models_newer_than(local_generated_at_ms).to_vec(),
            images: self.images_newer_than(local_generated_at_ms).to_vec(),
            classifiers: self.classifiers_newer_than(local_generated_at_ms).to_vec(),
            raw_typed_models: self
                .raw_typed_models_newer_than(local_generated_at_ms)
                .to_vec(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteCatalogRefreshState {
    /// The stored catalog was fresh enough; no request was made.
    Cached,
    /// A new response was parsed and stored.
    Updated,
    /// The server returned HTTP 304 and only the check timestamp changed.
    NotModified,
    /// The server does not publish this provider (HTTP 404 or 501).
    Unsupported,
    /// The request returned another non-success HTTP status after retries.
    Failed,
    /// Network access was disabled.
    Offline,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteCatalogRefresh {
    pub state: RemoteCatalogRefreshState,
    /// The cache to persist. Transport and response parsing errors return
    /// `Err` and leave the caller's previous cache untouched.
    pub cache: Option<RemoteModelCatalogCache>,
    /// The portion of the cache newer than the local catalog. Merge this with
    /// the static models so dynamic entries replace matching static entries.
    pub models: Vec<ModelRecord>,
    /// Newer remote image models. Raw payloads are retained separately when
    /// the Rust image struct does not represent the complete catalog schema.
    pub images: Vec<ImagesModel>,
    /// Newer remote classifier models. Raw payloads are retained separately
    /// when an API or field cannot be represented by the Rust classifier type.
    pub classifiers: Vec<ClassifierModel>,
    /// Lossless image/classifier catalog entries from the typed endpoint.
    pub raw_typed_models: Vec<RemoteRawTypedModel>,
    /// Final non-success HTTP status. The cache still carries the updated
    /// check time, matching Pi's behavior before it reports a provider error.
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct RemoteCatalogRefreshOptions {
    /// The freshness boundary of Vanora's bundled catalog, in Unix milliseconds.
    /// Defaults to the bundled Pi revision's `Last-Modified` timestamp.
    pub local_generated_at_ms: u64,
    pub allow_network: bool,
    pub force: bool,
    /// How long a provider catalog check stays fresh, in milliseconds.
    ///
    /// Defaults to [`REMOTE_CATALOG_REFRESH_INTERVAL_MS`]; deployments can
    /// override it with `VANORA_MODEL_CATALOG_REFRESH_INTERVAL_MS`.
    pub refresh_interval_ms: u64,
    /// Timeout for one provider catalog HTTP request, in milliseconds.
    ///
    /// Defaults to [`REMOTE_CATALOG_REQUEST_TIMEOUT_MS`]; deployments can
    /// override it with `VANORA_MODEL_CATALOG_REQUEST_TIMEOUT_MS`.
    pub request_timeout_ms: u64,
}

impl RemoteCatalogRefreshOptions {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            local_generated_at_ms: bundled_catalog_last_modified_ms(),
            allow_network: true,
            force: false,
            refresh_interval_ms: crate::runtime::settings::environment_limit_from(
                &lookup,
                REMOTE_CATALOG_REFRESH_INTERVAL_ENV,
                REMOTE_CATALOG_REFRESH_INTERVAL_MS,
            ),
            request_timeout_ms: crate::runtime::settings::environment_limit_from(
                &lookup,
                REMOTE_CATALOG_REQUEST_TIMEOUT_ENV,
                REMOTE_CATALOG_REQUEST_TIMEOUT_MS,
            ),
        }
    }
}

impl Default for RemoteCatalogRefreshOptions {
    fn default() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }
}

/// Fetches provider-scoped model catalogs from Pi's remote catalog service.
#[derive(Clone, Debug)]
pub struct RemoteModelCatalogClient {
    client: reqwest::Client,
    base_url: reqwest::Url,
    pi_compat_version: &'static str,
}

impl Default for RemoteModelCatalogClient {
    fn default() -> Self {
        Self::new(DEFAULT_REMOTE_CATALOG_URL).expect("the default catalog URL is valid")
    }
}

impl RemoteModelCatalogClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let mut base_url = reqwest::Url::parse(base_url)
            .with_context(|| format!("invalid model catalog base URL: {base_url}"))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            bail!("model catalog URL must use http or https");
        }
        base_url.set_query(None);
        base_url.set_fragment(None);
        let client = reqwest::Client::builder()
            .build()
            .context("create model catalog HTTP client")?;
        Ok(Self {
            client,
            base_url,
            pi_compat_version: PI_CATALOG_COMPAT_VERSION,
        })
    }

    /// Restore a cached overlay or fetch a newer catalog when appropriate.
    ///
    /// A `304` refreshes `checkedAt`; a `404`/`501` stores a zero
    /// `lastModified` marker so cached data stops overriding the static list.
    /// Other HTTP statuses are retried when transient, then returned in
    /// `error` with the refreshed check time and prior overlay. Transport and
    /// parse failures return `Err`, leaving `stored` available for fallback.
    pub async fn refresh_provider(
        &self,
        provider_id: &str,
        stored: Option<&RemoteModelCatalogCache>,
        options: RemoteCatalogRefreshOptions,
    ) -> Result<RemoteCatalogRefresh> {
        let local_catalog = || {
            stored
                .map(|cache| cache.catalog_newer_than(options.local_generated_at_ms))
                .unwrap_or_default()
        };

        if !options.allow_network {
            let catalog = local_catalog();
            return Ok(RemoteCatalogRefresh {
                state: RemoteCatalogRefreshState::Offline,
                cache: stored.cloned(),
                models: catalog.models,
                images: catalog.images,
                classifiers: catalog.classifiers,
                raw_typed_models: catalog.raw_typed_models,
                error: None,
            });
        }

        let now = unix_time_ms();
        if !options.force
            && stored.is_some_and(|cache| {
                cache.checked_at.is_some_and(|checked_at| {
                    cache.last_modified.is_some()
                        && now.saturating_sub(checked_at) < options.refresh_interval_ms
                })
            })
        {
            let catalog = local_catalog();
            return Ok(RemoteCatalogRefresh {
                state: RemoteCatalogRefreshState::Cached,
                cache: stored.cloned(),
                models: catalog.models,
                images: catalog.images,
                classifiers: catalog.classifiers,
                raw_typed_models: catalog.raw_typed_models,
                error: None,
            });
        }

        let mut url = self.base_url.clone();
        {
            let mut segments = url.path_segments_mut().map_err(|()| {
                anyhow::anyhow!("model catalog base URL cannot contain path segments")
            })?;
            segments
                .clear()
                .extend(["api", "models", "providers", provider_id]);
        }
        url.query_pairs_mut()
            .append_pair("types", REMOTE_CATALOG_TYPES);

        let mut request = self
            .client
            .get(url)
            .timeout(Duration::from_millis(options.request_timeout_ms))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::USER_AGENT,
                format!(
                    "pi/{} ({}; vanora/{}; {})",
                    self.pi_compat_version,
                    std::env::consts::OS,
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::ARCH,
                ),
            );
        if let Some(etag) = stored
            .filter(|cache| cache.has_models())
            .and_then(|cache| cache.etag.as_deref())
        {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }

        let response = send_with_retry(request, provider_id).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(mut cache) = stored.cloned() {
                cache.checked_at = Some(now);
                let catalog = cache.catalog_newer_than(options.local_generated_at_ms);
                return Ok(RemoteCatalogRefresh {
                    state: RemoteCatalogRefreshState::NotModified,
                    cache: Some(cache),
                    models: catalog.models,
                    images: catalog.images,
                    classifiers: catalog.classifiers,
                    raw_typed_models: catalog.raw_typed_models,
                    error: None,
                });
            }
            let cache = RemoteModelCatalogCache {
                checked_at: Some(now),
                ..RemoteModelCatalogCache::default()
            };
            return Ok(RemoteCatalogRefresh {
                state: RemoteCatalogRefreshState::Failed,
                cache: Some(cache),
                models: Vec::new(),
                images: Vec::new(),
                classifiers: Vec::new(),
                raw_typed_models: Vec::new(),
                error: Some(format!(
                    "model catalog request for {provider_id:?} failed: HTTP {status} without a cached body"
                )),
            });
        }
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::NOT_IMPLEMENTED
        {
            let mut cache = stored.cloned().unwrap_or_default();
            cache.last_modified = Some(0);
            cache.checked_at = Some(now);
            cache.etag = None;
            return Ok(RemoteCatalogRefresh {
                state: RemoteCatalogRefreshState::Unsupported,
                cache: Some(cache),
                models: Vec::new(),
                images: Vec::new(),
                classifiers: Vec::new(),
                raw_typed_models: Vec::new(),
                error: None,
            });
        }
        if !status.is_success() {
            let mut cache = stored.cloned().unwrap_or_default();
            cache.checked_at = Some(now);
            let catalog = local_catalog();
            return Ok(RemoteCatalogRefresh {
                state: RemoteCatalogRefreshState::Failed,
                cache: Some(cache),
                models: catalog.models,
                images: catalog.images,
                classifiers: catalog.classifiers,
                raw_typed_models: catalog.raw_typed_models,
                error: Some(format!(
                    "model catalog request for {provider_id:?} failed: HTTP {status}"
                )),
            });
        }

        let last_modified = response
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|header| header.to_str().ok())
            .and_then(parse_http_date_ms)
            .unwrap_or(0);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|header| header.to_str().ok())
            .map(str::to_owned);
        let value = response
            .json::<Value>()
            .await
            .with_context(|| format!("parse model catalog response for {provider_id:?}"))?;
        let catalog = parse_typed_provider_catalog(provider_id, value)?;
        let cache = RemoteModelCatalogCache {
            models: catalog.models,
            images: catalog.images,
            classifiers: catalog.classifiers,
            raw_typed_models: catalog.raw_typed_models,
            last_modified: Some(last_modified),
            checked_at: Some(now),
            etag,
        };
        let overlay = cache.catalog_newer_than(options.local_generated_at_ms);
        Ok(RemoteCatalogRefresh {
            state: RemoteCatalogRefreshState::Updated,
            cache: Some(cache),
            models: overlay.models,
            images: overlay.images,
            classifiers: overlay.classifiers,
            raw_typed_models: overlay.raw_typed_models,
            error: None,
        })
    }
}

async fn send_with_retry(
    request: reqwest::RequestBuilder,
    provider_id: &str,
) -> Result<reqwest::Response> {
    const MAX_RETRIES: usize = 2;

    for attempt in 0..=MAX_RETRIES {
        let cloned = request
            .try_clone()
            .context("clone model catalog request for retry")?;
        match cloned.send().await {
            Ok(response) if is_retryable_status(response.status()) && attempt < MAX_RETRIES => {
                drop(response);
            }
            Ok(response) => return Ok(response),
            Err(_) if attempt < MAX_RETRIES => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("request model catalog for provider {provider_id:?}")
                });
            }
        }
    }

    unreachable!("the retry loop always returns on its final attempt")
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

/// Parse Pi's provider catalog response. Pi accepts an array, `{ "models": [] }`,
/// or a provider model map. This chat-only entry point keeps its existing
/// behavior; use [`parse_typed_provider_catalog`] for all Pi model types.
pub fn parse_provider_catalog(provider_id: &str, value: Value) -> Result<Vec<ModelRecord>> {
    let entries = provider_catalog_entries(value)?;
    parse_chat_entries(provider_id, entries, parse_chat_model)
}

fn parse_chat_entries(
    provider_id: &str,
    entries: Vec<Value>,
    decode: fn(Value) -> Result<ModelRecord>,
) -> Result<Vec<ModelRecord>> {
    let mut models = BTreeMap::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        match object.get("type") {
            None => {}
            Some(Value::String(model_type)) if model_type == "chat" => {}
            _ => continue,
        }
        if !object.get("id").is_some_and(Value::is_string) {
            continue;
        }

        let mut model = decode(entry)
            .with_context(|| format!("invalid model in provider catalog {provider_id:?}"))?;
        model.provider = provider_id.to_owned();
        models.insert(model.id.clone(), model);
    }
    Ok(models.into_values().collect())
}

/// Parse chat, image, and classifier entries from a Pi typed catalog response.
/// The non-chat raw payloads are retained even when decoding succeeds because
/// the Rust image/classifier model structs do not yet represent every shared
/// Pi `BaseModel` field.
pub fn parse_typed_provider_catalog(
    provider_id: &str,
    value: Value,
) -> Result<TypedProviderCatalog> {
    let entries = provider_catalog_entries(value)?;
    parse_typed_entries(provider_id, entries, parse_chat_model)
}

fn parse_typed_entries(
    provider_id: &str,
    entries: Vec<Value>,
    decode_chat: fn(Value) -> Result<ModelRecord>,
) -> Result<TypedProviderCatalog> {
    let mut chat_entries = Vec::new();
    let mut images = BTreeMap::new();
    let mut classifiers = BTreeMap::new();
    let mut raw_typed_models = Vec::new();

    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(model_type) = object.get("type").and_then(Value::as_str) else {
            if !object.contains_key("type") {
                chat_entries.push(entry);
            }
            continue;
        };

        match model_type {
            "chat" => chat_entries.push(entry),
            "image" => {
                let model = parse_model_with_provider::<ImagesModel>(&entry, provider_id);
                if let Ok(model) = &model {
                    images.insert(model.id.clone(), model.clone());
                }
                raw_typed_models.push(RemoteRawTypedModel {
                    model_type: model_type.to_owned(),
                    payload: entry,
                    decode_error: model.err().map(|error| error.to_string()),
                });
            }
            "classifier" => {
                let model = parse_model_with_provider::<ClassifierModel>(&entry, provider_id);
                if let Ok(model) = &model {
                    classifiers.insert(model.id.clone(), model.clone());
                }
                raw_typed_models.push(RemoteRawTypedModel {
                    model_type: model_type.to_owned(),
                    payload: entry,
                    decode_error: model.err().map(|error| error.to_string()),
                });
            }
            _ => {}
        }
    }

    Ok(TypedProviderCatalog {
        models: parse_chat_entries(provider_id, chat_entries, decode_chat)?,
        images: images.into_values().collect(),
        classifiers: classifiers.into_values().collect(),
        raw_typed_models,
    })
}

fn provider_catalog_entries(value: Value) -> Result<Vec<Value>> {
    Ok(match value {
        Value::Array(entries) => entries,
        Value::Object(mut object) => match object.remove("models") {
            Some(Value::Array(entries)) => entries,
            Some(other) => {
                object.insert("models".to_owned(), other);
                object.into_values().collect()
            }
            None => object.into_values().collect(),
        },
        _ => bail!("model catalog response must be an array or object"),
    })
}

fn parse_model_with_provider<T: serde::de::DeserializeOwned>(
    entry: &Value,
    provider_id: &str,
) -> Result<T> {
    let mut normalized = entry.clone();
    let object = normalized
        .as_object_mut()
        .context("typed model catalog entry must be an object")?;
    object.insert("provider".to_owned(), Value::String(provider_id.to_owned()));
    serde_json::from_value(normalized).context("deserialize typed model catalog entry")
}

/// Read a provider entry from Pi's JSON-backed model store. The provider is
/// supplied separately because the store itself is keyed by provider ID.
pub fn parse_remote_model_catalog_cache(
    provider_id: &str,
    value: Value,
) -> Result<RemoteModelCatalogCache> {
    let mut object = value
        .as_object()
        .cloned()
        .context("stored model catalog entry must be an object")?;
    let model_values = match object.remove("models") {
        Some(Value::Array(models)) => models,
        None => Vec::new(),
        Some(_) => bail!("stored model catalog `models` field must be an array"),
    };
    let mut catalog = parse_typed_entries(provider_id, model_values, |entry| {
        // Radius and imported Pi caches store flat entries. Only the cache reader
        // also accepts serialized ModelRecords from Vanora's own catalog store.
        ModelRecord::deserialize(&entry).or_else(|_| parse_chat_model(entry))
    })?;
    let mut images = catalog
        .images
        .into_iter()
        .map(|model| (model.id.clone(), model))
        .collect::<BTreeMap<_, _>>();
    let mut classifiers = catalog
        .classifiers
        .into_iter()
        .map(|model| (model.id.clone(), model))
        .collect::<BTreeMap<_, _>>();

    for mut model in parse_cached_models::<ImagesModel>(&mut object, "images")? {
        model.provider = provider_id.to_owned();
        images.insert(model.id.clone(), model);
    }
    for mut model in parse_cached_models::<ClassifierModel>(&mut object, "classifiers")? {
        model.provider = provider_id.to_owned();
        classifiers.insert(model.id.clone(), model);
    }
    if let Some(raw_models) = object.remove("rawTypedModels") {
        let raw_models = serde_json::from_value::<Vec<RemoteRawTypedModel>>(raw_models)
            .context("stored catalog `rawTypedModels` field must be an array")?;
        for raw_model in raw_models {
            if !catalog.raw_typed_models.contains(&raw_model) {
                catalog.raw_typed_models.push(raw_model);
            }
        }
    }

    // Older OpenRouter caches used one API name for chat-based image generation.
    // A catalog written after the endpoint split contains both APIs.
    if provider_id == "openrouter"
        && !images
            .values()
            .any(|model| model.api == OPENROUTER_CHAT_IMAGES_API)
    {
        for model in images
            .values_mut()
            .filter(|model| model.api == OPENROUTER_IMAGES_API)
        {
            model.api = OPENROUTER_CHAT_IMAGES_API.to_owned();
        }
    }
    let last_modified = optional_timestamp(&object, "lastModified")?;
    let checked_at = optional_timestamp(&object, "checkedAt")?;
    let etag = object
        .get("etag")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(RemoteModelCatalogCache {
        models: catalog.models,
        images: images.into_values().collect(),
        classifiers: classifiers.into_values().collect(),
        raw_typed_models: catalog.raw_typed_models,
        last_modified,
        checked_at,
        etag,
    })
}

fn parse_cached_models<T: serde::de::DeserializeOwned>(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<T>> {
    match object.remove(key) {
        Some(Value::Array(models)) => serde_json::from_value(Value::Array(models))
            .with_context(|| format!("stored catalog {key:?} field must contain valid models")),
        Some(_) => bail!("stored catalog {key:?} field must be an array"),
        None => Ok(Vec::new()),
    }
}

/// Combine a provider's bundled static entries with dynamic entries. Dynamic
/// records replace static records with the same provider/model ID, matching
/// Pi's static-plus-remote overlay behavior.
pub fn merge_provider_models(
    provider_id: &str,
    dynamic_models: &[ModelRecord],
) -> Vec<ModelRecord> {
    let mut models = BTreeMap::new();
    for model in static_models()
        .iter()
        .filter(|model| model.provider == provider_id)
        .chain(
            dynamic_models
                .iter()
                .filter(|model| model.provider == provider_id),
        )
    {
        models.insert(model.id.clone(), model.clone());
    }
    models.into_values().collect()
}

/// Merge bundled and remote image models for one provider. Remote entries
/// replace bundled entries with the same model ID.
pub fn merge_provider_image_models(
    provider_id: &str,
    baseline_models: &[ImagesModel],
    dynamic_models: &[ImagesModel],
) -> Vec<ImagesModel> {
    let mut models = BTreeMap::new();
    for model in baseline_models
        .iter()
        .filter(|model| model.provider == provider_id)
        .chain(
            dynamic_models
                .iter()
                .filter(|model| model.provider == provider_id),
        )
    {
        models.insert(model.id.clone(), model.clone());
    }
    models.into_values().collect()
}

/// Merge bundled and remote classifier models for one provider. Remote entries
/// replace bundled entries with the same model ID.
pub fn merge_provider_classifier_models(
    provider_id: &str,
    baseline_models: &[ClassifierModel],
    dynamic_models: &[ClassifierModel],
) -> Vec<ClassifierModel> {
    let mut models = BTreeMap::new();
    for model in baseline_models
        .iter()
        .filter(|model| model.provider == provider_id)
        .chain(
            dynamic_models
                .iter()
                .filter(|model| model.provider == provider_id),
        )
    {
        models.insert(model.id.clone(), model.clone());
    }
    models.into_values().collect()
}

fn parse_chat_model(value: Value) -> Result<ModelRecord> {
    let object = value
        .as_object()
        .context("model catalog entry must be an object")?;
    let id = required_string(object, "id")?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let api = required_string(object, "api")?;
    let input_modalities = string_array(object.get("input"), &["text"])?;
    let output_modalities = string_array(object.get("output"), &["text"])?;
    let reasoning = object
        .get("reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cost = object
        .get("cost")
        .cloned()
        .map(serde_json::from_value::<ModelCost>)
        .transpose()
        .context("parse model cost")?
        .unwrap_or_default();
    let extra = object
        .iter()
        .filter(|(key, _)| !is_known_chat_model_field(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    Ok(ModelRecord {
        provider: String::new(),
        id,
        name,
        api,
        base_url: object
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::to_owned),
        context_window: number_or(object.get("contextWindow"), 4_096),
        max_output_tokens: number_or(object.get("maxTokens"), 4_096),
        capabilities: ModelCapabilities {
            input_modalities,
            output_modalities,
            reasoning,
            tools: object.get("tools").and_then(Value::as_bool),
            structured_output: object.get("structuredOutput").and_then(Value::as_bool),
        },
        cost,
        thinking_level_map: parse_optional(object.get("thinkingLevelMap"))?,
        prompt_cache: parse_optional(object.get("promptCache"))?,
        input_limits: parse_optional::<ModelInputLimits>(object.get("inputLimits"))?,
        headers: object
            .get("headers")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("parse model headers")?
            .unwrap_or_default(),
        compat: object.get("compat").cloned(),
        extra,
    })
}

fn is_known_chat_model_field(key: &str) -> bool {
    matches!(
        key,
        "id" | "name"
            | "api"
            | "provider"
            | "baseUrl"
            | "contextWindow"
            | "maxTokens"
            | "input"
            | "output"
            | "reasoning"
            | "capabilities"
            | "tools"
            | "structuredOutput"
            | "cost"
            | "thinkingLevelMap"
            | "promptCache"
            | "inputLimits"
            | "headers"
            | "compat"
    )
}

fn required_string(object: &serde_json::Map<String, Value>, key: &str) -> Result<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("model catalog entry is missing string field {key:?}"))
}

fn string_array(value: Option<&Value>, default: &[&str]) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(default.iter().map(|item| (*item).to_owned()).collect());
    };
    let values = value
        .as_array()
        .context("model modality field must be an array")?;
    values
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .context("model modality values must be strings")
        })
        .collect()
}

fn number_or(value: Option<&Value>, default: u64) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(default)
}

fn optional_timestamp(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>> {
    object
        .get(key)
        .map(|value| {
            value.as_u64().with_context(|| {
                format!("stored catalog field {key:?} must be an unsigned timestamp")
            })
        })
        .transpose()
}

fn parse_optional<T: serde::de::DeserializeOwned>(value: Option<&Value>) -> Result<Option<T>> {
    value
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("parse optional model metadata")
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn bundled_catalog_last_modified_ms() -> u64 {
    static LAST_MODIFIED_MS: OnceLock<u64> = OnceLock::new();
    *LAST_MODIFIED_MS.get_or_init(|| {
        let manifest: Value = serde_json::from_str(BUNDLED_CATALOG_MANIFEST)
            .expect("bundled Pi catalog manifest must be valid JSON");
        manifest
            .get("lastModified")
            .and_then(Value::as_str)
            .and_then(parse_http_date_ms)
            .expect("bundled Pi catalog manifest must have a valid Last-Modified date")
    })
}

fn parse_http_date_ms(value: &str) -> Option<u64> {
    // RFC 9110 requires recipients to accept all three HTTP-date forms:
    // IMF-fixdate, obsolete RFC 850, and obsolete asctime. Pi uses
    // `Date.parse`, which also accepts these forms for Last-Modified.
    parse_imf_fixdate_ms(value)
        .or_else(|| parse_rfc850_date_ms(value))
        .or_else(|| parse_asctime_date_ms(value))
}

fn parse_imf_fixdate_ms(value: &str) -> Option<u64> {
    let mut words = value.split_whitespace();
    let _weekday = words.next()?;
    let day = words.next()?.parse().ok()?;
    let month = parse_month(words.next()?)?;
    let year = words.next()?.parse().ok()?;
    let time = words.next()?;
    if words.next()? != "GMT" || words.next().is_some() {
        return None;
    }
    parse_calendar_date_ms(year, month, day, time)
}

fn parse_rfc850_date_ms(value: &str) -> Option<u64> {
    let mut words = value.split_whitespace();
    let _weekday = words.next()?;
    let mut date = words.next()?.split('-');
    let day = date.next()?.parse().ok()?;
    let month = parse_month(date.next()?)?;
    let short_year: i64 = date.next()?.parse().ok()?;
    if date.next().is_some() || !(0..=99).contains(&short_year) {
        return None;
    }
    let year = if short_year < 50 {
        2_000 + short_year
    } else {
        1_900 + short_year
    };
    let time = words.next()?;
    if words.next()? != "GMT" || words.next().is_some() {
        return None;
    }
    parse_calendar_date_ms(year, month, day, time)
}

fn parse_asctime_date_ms(value: &str) -> Option<u64> {
    let mut words = value.split_whitespace();
    let _weekday = words.next()?;
    let month = parse_month(words.next()?)?;
    let day = words.next()?.parse().ok()?;
    let time = words.next()?;
    let year = words.next()?.parse().ok()?;
    if words.next().is_some() {
        return None;
    }
    parse_calendar_date_ms(year, month, day, time)
}

fn parse_month(value: &str) -> Option<i64> {
    Some(match value {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

fn parse_calendar_date_ms(year: i64, month: i64, day: i64, time: &str) -> Option<u64> {
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.parse().ok()?;
    if time.next().is_some() {
        return None;
    }

    let leap_year = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap_year => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1601..=9_999).contains(&year)
        || !(1..=days_in_month).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    // Howard Hinnant's civil-date conversion, with Unix epoch offset.
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    let seconds = days_since_epoch * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(seconds).ok()?.checked_mul(1_000)
}

#[cfg(test)]
mod tests {
    use super::{
        REMOTE_CATALOG_REFRESH_INTERVAL_ENV, REMOTE_CATALOG_REFRESH_INTERVAL_MS,
        REMOTE_CATALOG_REQUEST_TIMEOUT_ENV, REMOTE_CATALOG_REQUEST_TIMEOUT_MS,
        RemoteCatalogRefreshOptions, RemoteCatalogRefreshState, RemoteModelCatalogCache,
        RemoteModelCatalogClient, parse_provider_catalog, parse_remote_model_catalog_cache,
    };
    use serde_json::json;

    /// Deployment overrides reach the options defaults, while the published
    /// constants remain the values used when no override is present.
    #[test]
    fn refresh_options_default_to_the_built_in_limits_and_follow_overrides() {
        let defaults = RemoteCatalogRefreshOptions::from_lookup(|_: &str| None);
        assert_eq!(
            defaults.refresh_interval_ms,
            REMOTE_CATALOG_REFRESH_INTERVAL_MS
        );
        assert_eq!(
            defaults.request_timeout_ms,
            REMOTE_CATALOG_REQUEST_TIMEOUT_MS
        );

        let overridden = RemoteCatalogRefreshOptions::from_lookup(|key| match key {
            REMOTE_CATALOG_REFRESH_INTERVAL_ENV => Some("60000".to_owned()),
            REMOTE_CATALOG_REQUEST_TIMEOUT_ENV => Some("250".to_owned()),
            _ => None,
        });
        assert_eq!(overridden.refresh_interval_ms, 60_000);
        assert_eq!(overridden.request_timeout_ms, 250);
    }

    /// A shorter refresh window must turn a stored catalog that the default
    /// window would reuse into a network refresh.
    #[tokio::test]
    async fn refresh_interval_controls_reuse_of_a_stored_catalog() {
        let stored = RemoteModelCatalogCache {
            last_modified: Some(1),
            checked_at: Some(1),
            ..RemoteModelCatalogCache::default()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the test catalog listener");
        let address = listener.local_addr().expect("read the test address");
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let client = RemoteModelCatalogClient::new(&format!("http://{address}"))
            .expect("the test catalog URL is valid");
        let mut options = RemoteCatalogRefreshOptions::from_lookup(|_: &str| None);

        options.refresh_interval_ms = u64::MAX;
        let refresh = client
            .refresh_provider("example", Some(&stored), options)
            .await
            .expect("a fresh catalog needs no network request");
        assert_eq!(refresh.state, RemoteCatalogRefreshState::Cached);

        options.refresh_interval_ms = 1;
        assert!(
            client
                .refresh_provider("example", Some(&stored), options)
                .await
                .is_err(),
            "a stale catalog must attempt the test server"
        );
        server.abort();
    }

    /// The per-request timeout must bound a catalog server that accepts the
    /// connection but never sends response headers.
    #[tokio::test]
    async fn request_timeout_bounds_a_stalled_catalog_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the stalled catalog listener");
        let address = listener.local_addr().expect("read the test address");
        let server = tokio::spawn(async move {
            let mut streams = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                streams.push(stream);
            }
        });
        let client = RemoteModelCatalogClient::new(&format!("http://{address}"))
            .expect("the test catalog URL is valid");
        let options = RemoteCatalogRefreshOptions {
            request_timeout_ms: 10,
            ..RemoteCatalogRefreshOptions::from_lookup(|_: &str| None)
        };

        let refresh = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.refresh_provider("example", None, options),
        )
        .await;
        server.abort();
        assert!(
            matches!(refresh, Ok(Err(_))),
            "the configured request timeout must end the stalled request"
        );
    }

    // Unlike the Vanora account cache, the shared store reads both serialized
    // ModelRecords and flat Pi entries. Both must restore the same chat features.
    #[test]
    fn restores_chat_features_from_both_catalog_cache_formats() {
        let flat = json!([{
            "id": "vision", "api": "openai-responses",
            "input": ["text", "image"], "reasoning": true
        }]);
        let records = parse_provider_catalog("example", flat.clone()).unwrap();
        for models in [flat, json!(records)] {
            let cache =
                parse_remote_model_catalog_cache("example", json!({"models": models})).unwrap();
            let model = cache.models[0].to_pi_model_value().unwrap();
            assert_eq!(model["input"], json!(["text", "image"]));
            assert_eq!(model["reasoning"], true);
        }
    }

    #[test]
    fn restores_legacy_openrouter_image_models_without_rerouting_new_direct_models() {
        let image = json!({
            "type":"image","api":"openrouter-images","id":"old","name":"Draw",
            "input":["text"],"output":["image"],"baseUrl":"https://example.test",
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
        });
        let legacy =
            parse_remote_model_catalog_cache("openrouter", json!({"models":[image]})).unwrap();
        assert_eq!(legacy.images[0].api, "openrouter-chat-images");
        let mut direct = image;
        direct["id"] = json!("new");
        let mut chat = direct.clone();
        chat["id"] = json!("old");
        chat["api"] = json!("openrouter-chat-images");
        let mixed = parse_remote_model_catalog_cache("openrouter", json!({"models":[chat,direct]}))
            .unwrap();
        assert_eq!(
            mixed.images.iter().find(|m| m.id == "new").unwrap().api,
            "openrouter-images"
        );
    }
}
