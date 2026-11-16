//! Google Vertex AI's native Gemini `streamGenerateContent` adapter.
//!
//! Vertex has a different endpoint and authentication scheme from the Gemini
//! Developer API. API keys use Vertex Express at the global endpoint; normal
//! Vertex requests use Application Default Credentials and a project/location
//! resource path.

use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use google_cloud_auth::credentials::{
    AccessTokenCredentials, Builder as AdcBuilder, CacheableResource, CredentialsProvider,
    external_account::Builder as ExternalAccountBuilder,
    external_account_authorized_user::Builder as ExternalAccountAuthorizedUserBuilder,
    impersonated::Builder as ImpersonatedBuilder,
    service_account::Builder as ServiceAccountBuilder, user_account::Builder as UserAccountBuilder,
};
use reqwest::{Client, Url};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::{
    GoogleThinkingLevel, ProviderCallContext, ProviderRequestOptions, ProviderResponse,
    ThinkingLevel, ToolChoice,
    model::{Completion, Message, ToolCall, ToolSpec, normalize_tool_call_arguments},
    model_catalog::{ModelRecord, find_model},
};

use super::google_genai::{
    GoogleRequestAuth, GoogleResponse, GoogleSseReader, google_params_to_rest_body,
    google_status_label, google_tool_schema, response_metadata, send_google_request,
    supports_google_strict_tool_sampling,
};

const API_VERSION: &str = "v1";
const VERTEX_CREDENTIALS_MARKER: &str = "gcp-vertex-credentials";

static TOOL_CALL_COUNTER: AtomicU64 = AtomicU64::new(0);
static RETRY_JITTER_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Native Vertex AI REST adapter.
///
/// `project` and `location` are explicit headless settings. When absent, the
/// adapter reads the same Google Cloud environment variables as Pi. A custom
/// base URL follows the Google SDK's collection scope and does not prepend a
/// project/location resource path.
pub(crate) struct GoogleVertexProvider {
    pub client: Client,
    pub provider: String,
    pub model_headers: reqwest::header::HeaderMap,
    pub model: String,
    pub api_key: String,
    pub base_url: Option<String>,
    pub project: Option<String>,
    pub location: Option<String>,
    adc: Arc<Mutex<HashMap<Option<String>, AccessTokenCredentials>>>,
}

impl GoogleVertexProvider {
    pub(crate) fn new(
        client: Client,
        model_headers: reqwest::header::HeaderMap,
        provider: String,
        model: String,
        api_key: String,
        base_url: Option<String>,
        project: Option<String>,
        location: Option<String>,
    ) -> Result<Self> {
        let api_key = resolve_api_key(&api_key);
        let base_url = base_url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty() && !value.contains("{location}"));
        if let Some(base_url) = &base_url {
            let url = Url::parse(base_url)
                .with_context(|| format!("invalid Vertex AI base URL: {base_url}"))?;
            if url.scheme() != "http" && url.scheme() != "https" {
                bail!("Vertex AI base URL must use http or https");
            }
        }
        let project = project.filter(|value| !value.trim().is_empty());
        let location = location.filter(|value| !value.trim().is_empty());

        Ok(Self {
            client,
            model_headers,
            provider,
            model,
            api_key: api_key.unwrap_or_default(),
            base_url,
            project,
            location,
            adc: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) async fn complete<F>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Google Vertex request was aborted");
        }
        validate_vertex_options(options, tools)?;
        let model_record = find_model("google-vertex", &self.model);
        let contents = json!(google_contents(
            messages,
            &self.model,
            model_record.as_ref().is_none_or(|model| {
                model
                    .capabilities
                    .input_modalities
                    .iter()
                    .any(|modality| modality == "image")
            }),
        )?);
        let mut config = Map::new();
        if !system.is_empty() {
            config.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": system}]}),
            );
        }
        if let Some(temperature) = options.temperature {
            if !temperature.is_finite() {
                bail!("Google Vertex temperature must be a finite number");
            }
            config.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(max_tokens) = options.max_tokens {
            config.insert("maxOutputTokens".to_owned(), json!(max_tokens));
        }
        if let Some(thinking_config) =
            google_thinking_config(&self.model, model_record.as_ref(), options)?
        {
            config.insert("thinkingConfig".to_owned(), thinking_config);
        }
        if !tools.is_empty() {
            let supports_strict_sampling = supports_google_strict_tool_sampling(&self.model);
            let mut uses_strict_sampling = false;
            let function_declarations = tools
                .iter()
                .map(|tool| {
                    let (schema, strict) = google_tool_schema(tool, supports_strict_sampling)?;
                    uses_strict_sampling |= strict;
                    Ok(json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parametersJsonSchema": schema,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            config.insert(
                "tools".to_owned(),
                json!([{"functionDeclarations": function_declarations}]),
            );
            if let Some(mode) =
                google_tool_choice(options.tool_choice.as_ref(), uses_strict_sampling)?
            {
                config.insert(
                    "toolConfig".to_owned(),
                    json!({"functionCallingConfig": {"mode": mode}}),
                );
            }
        }

        // Match Pi's public onPayload shape. @google/genai accepts model,
        // contents and config as parameters, then the REST request encodes the
        // generation settings under generationConfig.
        config.insert("automaticContinuation".to_owned(), json!(false));
        let mut payload = json!({
            "model": self.model,
            "contents": contents,
            "config": Value::Object(config),
        });
        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "google-vertex".to_owned(),
            model: self.model.clone(),
        };
        if let Some(hook) = options.on_payload.as_ref() {
            hook(&mut payload, &call_context).await?;
        }
        let (request_model, body) = google_params_to_rest_body(&payload, "Google Vertex AI")?;

        let api_key = options.api_key.as_ref().map_or_else(
            || valid_api_key(&self.api_key),
            |key| valid_api_key(key.expose_secret()),
        );
        let project = request_option_value(options.project.as_deref())
            .or_else(|| self.project.clone())
            .or_else(|| request_env_value(options, "GOOGLE_CLOUD_PROJECT"))
            .or_else(|| request_env_value(options, "GCLOUD_PROJECT"));
        let location = request_option_value(options.location.as_deref())
            .or_else(|| self.location.clone())
            .or_else(|| request_env_value(options, "GOOGLE_CLOUD_LOCATION"));
        if api_key.is_none() {
            project
                .as_deref()
                .context("Vertex AI requires a project ID")?;
            location
                .as_deref()
                .context("Vertex AI requires a location")?;
        }
        let endpoint = self.stream_endpoint(
            api_key.is_some(),
            project.as_deref(),
            location.as_deref(),
            &request_model,
        )?;
        let mut request_model_headers = self.model_headers.clone();
        let mut credential_auth_headers = reqwest::header::HeaderMap::new();
        let access_token = if api_key.is_none() {
            let credentials = self.adc_credentials(options).await?;
            let token = if let Some(signal) = options.signal.as_ref() {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Google Vertex request was aborted"),
                    token = credentials.access_token() => token,
                }
            } else {
                credentials.access_token().await
            }
            .context("obtain Google Application Default Credentials access token")?;

            // GoogleAuth adds the quota project from ADC credentials as
            // x-goog-user-project. The Rust adapter sends a raw access token,
            // so carry that auth default through the request sender.
            let auth_headers = if let Some(signal) = options.signal.as_ref() {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Google Vertex request was aborted"),
                    headers = credentials.headers(Default::default()) => headers,
                }
            } else {
                credentials.headers(Default::default()).await
            }
            .context("obtain Google Application Default Credentials headers")?;
            let quota_project = match auth_headers {
                CacheableResource::New { data, .. } => data.get("x-goog-user-project").cloned(),
                CacheableResource::NotModified => None,
            };
            if let Some(quota_project) = quota_project {
                credential_auth_headers.insert(
                    reqwest::header::HeaderName::from_static("x-goog-user-project"),
                    quota_project,
                );
            }
            Some(token.token)
        } else {
            None
        };
        let auth = match (api_key.as_deref(), access_token.as_deref()) {
            (Some(api_key), _) => GoogleRequestAuth::ApiKey(api_key),
            (_, Some(token)) => GoogleRequestAuth::BearerWithHeaders {
                token,
                headers: &credential_auth_headers,
            },
            _ => unreachable!("Vertex auth is either an API key or an ADC token"),
        };
        let response = send_vertex_request(
            &self.client,
            endpoint,
            auth,
            &body,
            options,
            self.base_url
                .as_deref()
                .unwrap_or("https://aiplatform.googleapis.com"),
            &request_model_headers,
        )
        .await?;
        if let Some(hook) = options.on_response.as_ref() {
            let metadata = response_metadata(&response);
            hook(&metadata, &call_context).await?;
        }
        let response = check_vertex_response(response, options.signal.as_ref()).await?;

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut seen_ids = HashMap::<String, ()>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        let mut stream = GoogleSseReader::new(response);
        while let Some(event) = stream.next_event(options.signal.as_ref()).await? {
            if event == "[DONE]" {
                continue;
            }
            let payload: Value =
                serde_json::from_str(&event).context("parse Google Vertex AI stream event")?;
            if let Some(hook) = options.on_provider_stream_event.as_ref() {
                hook(&payload, &call_context).await?;
            }
            if let Some(error) = payload.get("error").filter(|error| !error.is_null()) {
                bail!(
                    "Google Vertex AI stream error: {}",
                    google_vertex_error_message(error)
                );
            }
            if let Some(raw_usage) = payload.get("usageMetadata").and_then(google_vertex_usage) {
                usage = Some(raw_usage);
            }
            if response_id.is_none() {
                response_id = payload
                    .get("responseId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }

            let Some(candidate) = payload
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|candidates| candidates.first())
            else {
                continue;
            };

            if let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    // The core completion record currently has no reasoning
                    // block or thought-signature field to preserve. Pi still
                    // processes functionCall independently when a part is
                    // marked as thought, so only skip its text payload here.
                    let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                    if !is_thought {
                        if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                            if !fragment.is_empty() {
                                text.push_str(fragment);
                                on_text(fragment)?;
                            }
                        }
                    }

                    if let Some(function_call) = part
                        .get("functionCall")
                        .filter(|function_call| !function_call.is_null())
                    {
                        let name = function_call
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let provided_id = function_call.get("id").and_then(Value::as_str);
                        let id = match provided_id {
                            Some(id) if !id.is_empty() && !seen_ids.contains_key(id) => {
                                id.to_owned()
                            }
                            _ => fresh_tool_call_id(name),
                        };
                        seen_ids.insert(id.clone(), ());
                        let value = function_call
                            .get("args")
                            .filter(|args| !args.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let (input, arguments_error) = normalize_tool_call_arguments(value);
                        calls.push(ToolCall {
                            id,
                            name: name.to_owned(),
                            input,
                            arguments_error,
                        });
                    }
                }
            }

            if let Some(reason) = candidate
                .get("finishReason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                finish_reason = Some(reason.to_owned());
            }
        }

        // The reader can already be marked finished after a terminal event or
        // EOF, in which case its next call returns without polling the signal.
        // Pi checks cancellation after consuming the stream before accepting
        // the final stop reason.
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Google Vertex request was aborted");
        }

        let reason = finish_reason
            .as_deref()
            .context("Google Vertex AI stream ended without a finish reason")?;
        let stop_reason = match reason {
            "STOP" if calls.is_empty() => "stop",
            "STOP" => "toolUse",
            // Pi maps both a per-request token limit and Gemini's continuation
            // marker to a completed turn at the length boundary. It does not
            // transparently resume the stream after CONTINUATION.
            "MAX_TOKENS" | "CONTINUATION" => "length",
            "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "SAFETY"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION"
            | "IMAGE_OTHER"
            | "RECITATION"
            | "FINISH_REASON_UNSPECIFIED"
            | "OTHER"
            | "LANGUAGE"
            | "MALFORMED_FUNCTION_CALL"
            | "UNEXPECTED_TOOL_CALL"
            | "TOO_MANY_TOOL_CALLS"
            | "NO_IMAGE" => bail!("Google Vertex AI stopped with reason {reason:?}"),
            other => bail!("unknown Google Vertex AI finish reason {other:?}"),
        };

        Ok(Completion {
            text,
            tool_calls: calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
        })
    }

    fn stream_endpoint(
        &self,
        use_api_key: bool,
        project: Option<&str>,
        location: Option<&str>,
        model: &str,
    ) -> Result<Url> {
        let (mut url, include_project_location) = match self.base_url.as_deref() {
            Some(base_url) => (
                Url::parse(base_url).context("parse Vertex AI base URL")?,
                false,
            ),
            None if !use_api_key => {
                project.context("Vertex AI requires a project ID")?;
                let location = location.context("Vertex AI requires a location")?;
                (Url::parse(&vertex_host(location))?, true)
            }
            None => (Url::parse("https://aiplatform.googleapis.com")?, false),
        };

        let has_version = url
            .path_segments()
            .is_some_and(|segments| segments.into_iter().any(is_api_version));
        {
            let method = format!("{model}:streamGenerateContent");
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Vertex AI base URL cannot be a base"))?;
            segments.pop_if_empty();
            if !has_version {
                segments.push(API_VERSION);
            }
            if include_project_location {
                segments
                    .push("projects")
                    .push(project.expect("validated project"))
                    .push("locations")
                    .push(location.expect("validated location"));
            }
            segments
                .push("publishers")
                .push("google")
                .push("models")
                .push(&method);
        }
        // @google/genai sets `alt=sse` with URLSearchParams.set(), replacing
        // the first existing value and dropping duplicate `alt` parameters.
        let query_pairs = url
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        let mut updated_pairs = Vec::with_capacity(query_pairs.len() + 1);
        let mut replaced_alt = false;
        for (name, value) in query_pairs {
            if name == "alt" {
                if !replaced_alt {
                    updated_pairs.push((name, "sse".to_owned()));
                    replaced_alt = true;
                }
            } else {
                updated_pairs.push((name, value));
            }
        }
        if !replaced_alt {
            updated_pairs.push(("alt".to_owned(), "sse".to_owned()));
        }
        let mut query = url.query_pairs_mut();
        query.clear();
        for (name, value) in updated_pairs {
            query.append_pair(&name, &value);
        }
        Ok(url)
    }

    async fn adc_credentials(
        &self,
        options: &ProviderRequestOptions,
    ) -> Result<AccessTokenCredentials> {
        // Pi passes GOOGLE_APPLICATION_CREDENTIALS from its provider-scoped
        // environment into GoogleAuth's keyFilename option. The Rust ADC
        // builder only reads process environment, so load that explicit
        // service-account file directly and cache credentials by path.
        let explicit_path = options
            .env
            .as_ref()
            .and_then(|env| env.get("GOOGLE_APPLICATION_CREDENTIALS"))
            .and_then(|path| request_option_value(Some(path)));
        if let Some(credentials) = self.adc.lock().await.get(&explicit_path).cloned() {
            return Ok(credentials);
        }

        let credentials = build_vertex_adc(explicit_path.as_deref())?;
        let mut cache = self.adc.lock().await;
        Ok(cache.entry(explicit_path).or_insert(credentials).clone())
    }
}

fn build_vertex_adc(path: Option<&str>) -> Result<AccessTokenCredentials> {
    let Some(path) = path else {
        return AdcBuilder::default()
            .build_access_token_credentials()
            .context("load Google Application Default Credentials");
    };

    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("read Google credentials file {path:?}"))?;
    let credentials: Value =
        serde_json::from_str(&contents).context("parse Google credentials file")?;
    let credential_type = credentials
        .get("type")
        .and_then(Value::as_str)
        .context("Google credentials file must contain a type key")?
        .to_owned();
    let quota_project_id = std::env::var("GOOGLE_CLOUD_QUOTA_PROJECT")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            credentials
                .get("quota_project_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });

    macro_rules! build_credentials {
        ($builder:expr) => {{
            let builder = $builder;
            let builder = if let Some(quota_project_id) = quota_project_id.clone() {
                builder.with_quota_project_id(quota_project_id)
            } else {
                builder
            };
            builder.build_access_token_credentials()
        }};
    }

    let built = match credential_type.as_str() {
        "service_account" => build_credentials!(ServiceAccountBuilder::new(credentials)),
        "authorized_user" => build_credentials!(UserAccountBuilder::new(credentials)),
        "external_account" => build_credentials!(ExternalAccountBuilder::new(credentials)),
        "external_account_authorized_user" => {
            build_credentials!(ExternalAccountAuthorizedUserBuilder::new(credentials))
        }
        "impersonated_service_account" => {
            build_credentials!(ImpersonatedBuilder::new(credentials))
        }
        _ => bail!("unsupported Google credentials file type {credential_type:?}"),
    };
    built.context("build Google Application Default Credentials")
}

fn validate_vertex_options(options: &ProviderRequestOptions, tools: &[ToolSpec]) -> Result<()> {
    if options
        .temperature
        .is_some_and(|temperature| !temperature.is_finite())
    {
        bail!("Google Vertex temperature must be a finite number");
    }
    if !tools.is_empty()
        && matches!(
            options.tool_choice.as_ref(),
            Some(ToolChoice::Function { .. })
        )
    {
        bail!(
            "Google Vertex supports tool_choice auto, none, and required, but not named functions"
        );
    }
    Ok(())
}

fn google_tool_choice(
    choice: Option<&ToolChoice>,
    uses_strict_sampling: bool,
) -> Result<Option<&'static str>> {
    match choice {
        None if uses_strict_sampling => Ok(Some("VALIDATED")),
        None => Ok(None),
        Some(ToolChoice::Auto) if uses_strict_sampling => Ok(Some("VALIDATED")),
        Some(ToolChoice::Auto) => Ok(Some("AUTO")),
        Some(ToolChoice::None) => Ok(Some("NONE")),
        Some(ToolChoice::Required) => Ok(Some("ANY")),
        Some(ToolChoice::Function { .. }) => {
            bail!("Google Vertex does not support selecting a named function with tool_choice")
        }
    }
}

/// Return the provider schema for one tool and whether strict sampling was applied.
fn google_thinking_config(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> Result<Option<Value>> {
    let Some(model) = model.filter(|model| model.capabilities.reasoning) else {
        // Pi silently omits thinkingConfig for models without reasoning support.
        return Ok(None);
    };

    if let Some(thinking) = options.google_thinking.as_ref() {
        if !thinking.enabled {
            return disabled_google_thinking_config(model_id, model).map(Some);
        }

        let mut config = serde_json::Map::from_iter([("includeThoughts".to_owned(), json!(true))]);
        if let Some(level) = thinking.level {
            config.insert(
                "thinkingLevel".to_owned(),
                json!(google_explicit_thinking_level(level)),
            );
        } else if let Some(budget) = thinking.budget_tokens {
            config.insert("thinkingBudget".to_owned(), json!(budget));
        }
        return Ok(Some(Value::Object(config)));
    }

    let Some(requested_level) = options.reasoning else {
        // The agent-facing Pi path uses streamSimple, whose absent reasoning
        // option is normalized to "off" before reaching this adapter.
        return disabled_google_thinking_config(model_id, model).map(Some);
    };

    let level = clamp_google_thinking_level(model_id, model, requested_level)?;
    let wire_level = resolve_google_thinking_level(model_id, model, level)?;

    if uses_google_thinking_level(model_id) {
        return Ok(Some(json!({
            "includeThoughts": true,
            "thinkingLevel": wire_level.to_ascii_uppercase(),
        })));
    }

    let budget = google_thinking_budget(model_id, wire_level, options);
    Ok(Some(json!({
        "includeThoughts": true,
        "thinkingBudget": budget,
    })))
}

fn google_explicit_thinking_level(level: GoogleThinkingLevel) -> &'static str {
    match level {
        GoogleThinkingLevel::ThinkingLevelUnspecified => "THINKING_LEVEL_UNSPECIFIED",
        GoogleThinkingLevel::Minimal => "MINIMAL",
        GoogleThinkingLevel::Low => "LOW",
        GoogleThinkingLevel::Medium => "MEDIUM",
        GoogleThinkingLevel::High => "HIGH",
    }
}

fn disabled_google_thinking_config(model_id: &str, model: &ModelRecord) -> Result<Value> {
    if !uses_google_thinking_level(model_id)
        || model
            .thinking_level_map
            .as_ref()
            .and_then(|mapping| mapping.get("off"))
            .is_none_or(Option::is_some)
    {
        return Ok(json!({"thinkingBudget": 0}));
    }

    let first_available = [
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ]
    .into_iter()
    .find(|level| google_level_is_supported(model, *level))
    .context("Google Vertex model has no supported thinking level")?;
    let wire_level = resolve_google_thinking_level(model_id, model, first_available)?;
    Ok(json!({"thinkingLevel": wire_level.to_ascii_uppercase()}))
}

fn clamp_google_thinking_level(
    model_id: &str,
    model: &ModelRecord,
    requested: ThinkingLevel,
) -> Result<ThinkingLevel> {
    let levels = [
        None,
        Some(ThinkingLevel::Minimal),
        Some(ThinkingLevel::Low),
        Some(ThinkingLevel::Medium),
        Some(ThinkingLevel::High),
        Some(ThinkingLevel::Xhigh),
        Some(ThinkingLevel::Max),
    ];
    let requested_index = levels
        .iter()
        .position(|level| *level == Some(requested))
        .context("invalid Google Vertex thinking level")?;
    for level in levels.iter().skip(requested_index).flatten() {
        if google_level_is_supported(model, *level) {
            return Ok(*level);
        }
    }
    for level in levels.iter().take(requested_index).rev().flatten() {
        if google_level_is_supported(model, *level) {
            return Ok(*level);
        }
    }
    bail!(
        "Google Vertex model {model_id:?} has no compatible level for reasoning effort {requested:?}"
    )
}

fn google_level_is_supported(model: &ModelRecord, level: ThinkingLevel) -> bool {
    let key = thinking_level_key(level);
    match model
        .thinking_level_map
        .as_ref()
        .and_then(|mapping| mapping.get(key))
    {
        Some(None) => false,
        Some(Some(_)) => true,
        None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
    }
}

fn resolve_google_thinking_level(
    model_id: &str,
    model: &ModelRecord,
    level: ThinkingLevel,
) -> Result<String> {
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|mapping| mapping.get(thinking_level_key(level)))
        .and_then(Option::as_deref)
        .unwrap_or(thinking_level_key(level));
    let normalized = mapped.to_ascii_lowercase();
    if matches!(normalized.as_str(), "minimal" | "low" | "medium" | "high") {
        return Ok(normalized);
    }
    bail!(
        "unsupported Google thinking level mapping for google-vertex/{model_id}: {level:?} -> {mapped}"
    )
}

fn thinking_level_key(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn google_thinking_budget(
    model_id: &str,
    resolved_level: &str,
    options: &ProviderRequestOptions,
) -> i64 {
    let custom = options
        .thinking_budgets
        .as_ref()
        .and_then(|budgets| match resolved_level {
            "minimal" => budgets.minimal,
            "low" => budgets.low,
            "medium" => budgets.medium,
            "high" => budgets.high,
            _ => None,
        });
    if let Some(budget) = custom {
        return i64::from(budget);
    }

    if model_id.contains("2.5-pro") {
        return match resolved_level {
            "minimal" => 128,
            "low" => 2_048,
            "medium" => 8_192,
            _ => 32_768,
        };
    }
    if model_id.contains("2.5-flash") {
        return match resolved_level {
            "minimal" => 128,
            "low" => 2_048,
            "medium" => 8_192,
            _ => 24_576,
        };
    }
    // Pi uses -1 for dynamic thinking when the model accepts a token budget
    // but does not have a provider-specific default budget table.
    -1
}

fn uses_google_thinking_level(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    // Pi's shared `usesGoogleThinkingLevel` uses unanchored regexes, which
    // also recognize provider-qualified/custom IDs such as
    // `google/gemini-3.1-pro-preview`.
    let gemini_three = id.match_indices("gemini-3").any(|(start, _)| {
        let tail = &id[start + "gemini-3".len()..];
        if let Some(versioned_family) = tail.strip_prefix('.') {
            let Some((minor, family)) = versioned_family.split_once('-') else {
                return false;
            };
            !minor.is_empty()
                && minor.chars().all(|character| character.is_ascii_digit())
                && (family.starts_with("pro") || family.starts_with("flash"))
        } else if let Some(family) = tail.strip_prefix('-') {
            family.starts_with("pro") || family.starts_with("flash")
        } else {
            false
        }
    });
    let gemini_four_or_later = id.match_indices("gemini-").any(|(start, _)| {
        let mut version = id[start + "gemini-".len()..].chars();
        match (version.next(), version.next()) {
            (Some('4'..='9'), _) | (Some('1'..='9'), Some('0'..='9')) => true,
            _ => false,
        }
    });
    gemini_three
        || gemini_four_or_later
        || id == "gemini-flash-latest"
        || id == "gemini-flash-lite-latest"
        || id.contains("gemma4")
        || id.contains("gemma-4")
}

async fn check_vertex_response(
    mut response: GoogleResponse,
    signal: Option<&crate::CancellationToken>,
) -> Result<GoogleResponse> {
    if (200..300).contains(&response.status()) {
        return Ok(response);
    }
    let status = google_status_label(response.status());
    let body = response.read_all_body(signal, "Google Vertex AI").await?;
    match serde_json::from_str::<Value>(&body) {
        Ok(error) => bail!(
            "Google Vertex AI returned HTTP {status}: {}",
            google_vertex_error_message(&error)
        ),
        Err(_) => bail!("Google Vertex AI returned HTTP {status}: {body}"),
    }
}

async fn send_vertex_request(
    client: &Client,
    endpoint: Url,
    auth: GoogleRequestAuth<'_>,
    body: &Value,
    options: &ProviderRequestOptions,
    base_url: &str,
    model_headers: &reqwest::header::HeaderMap,
) -> Result<GoogleResponse> {
    // The shared Google sender owns the transport details, but its default
    // backoff is deterministic and its HTTP-date parser only accepts IMF-fixdate.
    // Run one transport attempt at a time here so Vertex can match Pi's retry
    // timing without changing Google GenAI's independently reviewed behavior.
    let mut attempt_options = options.clone();
    attempt_options.max_retries = Some(0);
    let max_retries = options.max_retries.unwrap_or_default();
    let mut retries = 0;

    loop {
        let response = send_google_request(
            client,
            endpoint.clone(),
            auth,
            body,
            &attempt_options,
            base_url,
            model_headers,
            "Google Vertex AI",
        )
        .await?;
        let metadata = response.metadata();
        if retries >= max_retries || !vertex_response_is_retryable(&metadata) {
            return Ok(response);
        }

        let delay = vertex_retry_delay(&metadata, retries, options.max_retry_delay_ms)?;
        retries += 1;
        drop(response);
        sleep_vertex_retry(delay, options.signal.as_ref()).await?;
    }
}

fn vertex_response_is_retryable(response: &ProviderResponse) -> bool {
    match vertex_response_header(response, "x-should-retry").as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => matches!(response.status, 408 | 409 | 429) || response.status >= 500,
    }
}

fn vertex_retry_delay(
    response: &ProviderResponse,
    retry_index: u32,
    max_retry_delay_ms: Option<u64>,
) -> Result<Duration> {
    let retry_after_ms = vertex_response_header(response, "retry-after-ms")
        .as_deref()
        .and_then(parse_float_prefix)
        .filter(|value| value.is_finite());
    if let Some(delay_ms) = retry_after_ms {
        return checked_vertex_server_delay(delay_ms, max_retry_delay_ms);
    }

    if let Some(value) = vertex_response_header(response, "retry-after") {
        let delay_ms = match parse_float_prefix(&value) {
            Some(seconds) => Some(seconds * 1_000.0),
            None => http_date_retry_delay_ms(&value),
        }
        .filter(|delay_ms| delay_ms.is_finite());
        if let Some(delay_ms) = delay_ms {
            return checked_vertex_server_delay(delay_ms, max_retry_delay_ms);
        }
    }

    Ok(vertex_default_retry_delay(retry_index))
}

fn checked_vertex_server_delay(delay_ms: f64, max_retry_delay_ms: Option<u64>) -> Result<Duration> {
    let limit = max_retry_delay_ms.unwrap_or(60_000);
    if limit > 0 && delay_ms > limit as f64 {
        bail!("Google provider requested a retry delay of {delay_ms}ms (maximum: {limit}ms)");
    }
    Duration::try_from_secs_f64(delay_ms.max(0.0) / 1_000.0)
        .context("Google provider requested an unrepresentable retry delay")
}

fn vertex_response_header(response: &ProviderResponse, name: &str) -> Option<String> {
    response
        .headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Match JavaScript's `Number.parseFloat` prefix parsing used by Pi's provider retry helper.
fn parse_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start();
    if value.starts_with("Infinity") || value.starts_with("+Infinity") {
        return Some(f64::INFINITY);
    }
    if value.starts_with("-Infinity") {
        return Some(f64::NEG_INFINITY);
    }

    let bytes = value.as_bytes();
    let mut end = usize::from(
        bytes
            .first()
            .is_some_and(|byte| *byte == b'+' || *byte == b'-'),
    );
    let mut has_digit = false;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        has_digit = true;
        end += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            has_digit = true;
            end += 1;
        }
    }
    if !has_digit {
        return None;
    }
    if bytes
        .get(end)
        .is_some_and(|byte| *byte == b'e' || *byte == b'E')
    {
        let mut exponent_end = end + 1;
        if bytes
            .get(exponent_end)
            .is_some_and(|byte| *byte == b'+' || *byte == b'-')
        {
            exponent_end += 1;
        }
        let first_exponent_digit = exponent_end;
        while bytes.get(exponent_end).is_some_and(u8::is_ascii_digit) {
            exponent_end += 1;
        }
        if exponent_end > first_exponent_digit {
            end = exponent_end;
        }
    }
    value[..end].parse().ok()
}

/// Parse the three HTTP-date forms accepted by JavaScript `Date.parse` for
/// Retry-After: IMF-fixdate, obsolete RFC 850, and ANSI C asctime.
fn http_date_retry_delay_ms(value: &str) -> Option<f64> {
    let value = value.trim();
    let (day, month, time, year) = if let Some((_, fields)) = value.split_once(", ") {
        let fields = fields.split_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<u32>().ok()?;
            let month = parse_english_month(date.next()?)?;
            let short_year = date.next()?.parse::<i64>().ok()?;
            if date.next().is_some() || !(0..=99).contains(&short_year) {
                return None;
            }
            let year = if short_year < 50 {
                2_000 + short_year
            } else {
                1_900 + short_year
            };
            (day, month, fields[1], year)
        } else {
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<u32>().ok()?,
                parse_english_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        let fields = value.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<u32>().ok()?,
            parse_english_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };
    let (hour, minute, second) = parse_http_time(time)?;
    validated_http_date_delay_ms(year, month, day, hour, minute, second)
}

fn parse_english_month(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_http_time(time: &str) -> Option<(u32, u32, u32)> {
    let mut fields = time.split(':');
    let result = (
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
    );
    fields.next().is_none().then_some(result)
}

fn validated_http_date_delay_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<f64> {
    if year < 1
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let target_seconds = (days_from_civil(year, month, day) as f64 * 86_400.0)
        + f64::from(hour * 3_600 + minute * 60 + second);
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some((target_seconds - now_seconds) * 1_000.0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn vertex_default_retry_delay(retry_index: u32) -> Duration {
    let exponential_ms = 500_u64
        .saturating_mul(1_u64 << retry_index.min(4))
        .min(8_000);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let sequence = RETRY_JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    nanos.hash(&mut hasher);
    sequence.hash(&mut hasher);
    let unit = (hasher.finish() >> 11) as f64 / (1_u64 << 53) as f64;
    Duration::from_secs_f64(exponential_ms as f64 * (1.0 - unit * 0.25) / 1_000.0)
}

async fn sleep_vertex_retry(
    delay: Duration,
    signal: Option<&crate::CancellationToken>,
) -> Result<()> {
    if let Some(signal) = signal {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Google Vertex AI request was aborted"),
            _ = tokio::time::sleep(delay) => Ok(()),
        }
    } else {
        tokio::time::sleep(delay).await;
        Ok(())
    }
}

fn google_vertex_error_message(error: &Value) -> String {
    let error = error.get("error").unwrap_or(error);
    if let Some(message) = error.as_str() {
        return message.to_owned();
    }
    let Some(object) = error.as_object() else {
        return error.to_string();
    };
    let label = object
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            object.get("code").and_then(|code| match code {
                Value::String(value) => Some(value.clone()),
                Value::Number(_) => Some(code.to_string()),
                _ => None,
            })
        });
    let message = object.get("message").and_then(Value::as_str);
    match (label.as_deref(), message) {
        (Some(label), Some(message)) => format!("{label}: {message}"),
        (Some(label), None) => label.to_owned(),
        (None, Some(message)) => message.to_owned(),
        (None, None) => error.to_string(),
    }
}

fn google_vertex_usage(value: &Value) -> Option<crate::ProviderUsage> {
    // Pi materializes a usage record whenever usageMetadata is present and
    // defaults each absent counter, including totalTokenCount, to zero.
    let object = value.as_object()?;
    let reported_input_tokens = object
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cache_read_tokens = object
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let candidates_tokens = object
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let thought_tokens = value
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Some(crate::ProviderUsage {
        input_tokens: reported_input_tokens.saturating_sub(cache_read_tokens),
        output_tokens: candidates_tokens.saturating_add(thought_tokens),
        cache_read_tokens,
        cache_write_tokens: 0,
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: Some(thought_tokens),
        total_tokens: object
            .get("totalTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

fn resolve_api_key(explicit: &str) -> Option<String> {
    valid_api_key(explicit)
}

fn request_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|env| env.get(name))
        .cloned()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

fn request_option_value(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn valid_api_key(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value == VERTEX_CREDENTIALS_MARKER {
        return None;
    }
    if value.starts_with('<') && value.ends_with('>') {
        return None;
    }
    Some(value.to_owned())
}

fn vertex_host(location: &str) -> String {
    match location {
        "global" => "https://aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("https://aiplatform.{location}.rep.googleapis.com"),
        _ => format!("https://{location}-aiplatform.googleapis.com"),
    }
}

fn is_api_version(segment: &str) -> bool {
    let Some(version) = segment.strip_prefix('v') else {
        return false;
    };
    let (major, beta) = version
        .split_once("beta")
        .map_or((version, None), |(major, beta)| (major, Some(beta)));
    !major.is_empty()
        && major.chars().all(|character| character.is_ascii_digit())
        && beta.is_none_or(|beta| beta.is_empty() || beta.chars().all(|c| c.is_ascii_digit()))
}

/// Convert the core transcript into Gemini Content objects.
fn google_contents(messages: &[Message], model: &str, supports_images: bool) -> Result<Vec<Value>> {
    let mut contents = Vec::new();
    let mut tool_names = HashMap::<String, String>::new();
    let include_tool_ids = requires_tool_call_id(model);
    let mut normalized_ids = HashMap::<String, String>::new();
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut tool_results = HashMap::<String, ()>::new();

    for message in messages {
        match message {
            Message::User(content) => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                contents.push(json!({"role": "user", "parts": [{"text": content}]}));
            }
            Message::UserWithImages { text, images } => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                let mut parts = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if supports_images {
                    parts.extend(images.iter().map(|image| {
                        json!({
                            "inlineData": {
                                "mimeType": image.mime_type,
                                "data": image.data
                            }
                        })
                    }));
                } else if !images.is_empty() {
                    // Pi downgrades unsupported images to a user-visible note
                    // before converting the transcript for a provider.
                    parts.push(json!({
                        "text": "(image omitted: model does not support images)"
                    }));
                }
                if parts.is_empty() {
                    continue;
                }
                contents.push(json!({"role": "user", "parts": parts}));
            }
            Message::Assistant {
                text,
                tool_calls,
                stop_reason,
                ..
            } => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();

                // Pi excludes incomplete assistant turns from provider replay.
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    continue;
                }

                let mut parts = Vec::new();
                if !text.trim().is_empty() {
                    parts.push(json!({"text": text}));
                }
                for call in tool_calls {
                    let wire_id = if include_tool_ids {
                        normalize_tool_call_id(&call.id)
                    } else {
                        call.id.clone()
                    };
                    normalized_ids.insert(call.id.clone(), wire_id.clone());
                    tool_names.insert(call.id.clone(), call.name.clone());
                    pending_tool_calls.push((call.id.clone(), call.name.clone()));
                    let args = if call.input.is_null() {
                        json!({})
                    } else {
                        call.input.clone()
                    };
                    let mut function_call = json!({"name": call.name, "args": args});
                    if include_tool_ids {
                        function_call["id"] = json!(wire_id);
                    }
                    parts.push(json!({"functionCall": function_call}));
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::ToolResult {
                id,
                content,
                is_error,
            } => {
                let name = tool_names.get(id).with_context(|| {
                    format!("Google function response {id:?} has no matching function call")
                })?;
                let wire_id = normalized_ids.get(id).unwrap_or(id);
                let mut response = json!({
                    "name": name,
                    "response": if *is_error {
                        json!({"error": google_vertex_tool_result_text(content)})
                    } else {
                        json!({"output": google_vertex_tool_result_text(content)})
                    },
                });
                if include_tool_ids {
                    response["id"] = json!(wire_id);
                }
                if pending_tool_calls.iter().any(|(call_id, _)| call_id == id) {
                    tool_results.insert(id.clone(), ());
                }
                let function_response = json!({"functionResponse": response});

                if let Some(last) = contents.last_mut().filter(|last| {
                    last.get("role").and_then(Value::as_str) == Some("user")
                        && last
                            .get("parts")
                            .and_then(Value::as_array)
                            .is_some_and(|parts| {
                                parts
                                    .iter()
                                    .any(|part| part.get("functionResponse").is_some())
                            })
                }) {
                    if let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
                        parts.push(function_response);
                    }
                } else {
                    contents.push(json!({"role": "user", "parts": [function_response]}));
                }
            }
        }
    }
    append_missing_vertex_tool_results(
        &mut contents,
        &pending_tool_calls,
        &tool_results,
        include_tool_ids,
        &normalized_ids,
    );
    Ok(contents)
}

fn google_vertex_tool_result_text(content: &str) -> &str {
    if content.trim().is_empty() {
        ""
    } else {
        content
    }
}

fn append_missing_vertex_tool_results(
    contents: &mut Vec<Value>,
    pending_tool_calls: &[(String, String)],
    tool_results: &HashMap<String, ()>,
    include_tool_ids: bool,
    normalized_ids: &HashMap<String, String>,
) {
    for (id, name) in pending_tool_calls {
        if !tool_results.contains_key(id) {
            append_vertex_function_response(
                contents,
                name,
                id,
                json!({"error": "No result provided"}),
                include_tool_ids,
                normalized_ids,
            );
        }
    }
}

fn append_vertex_function_response(
    contents: &mut Vec<Value>,
    name: &str,
    id: &str,
    response_value: Value,
    include_tool_ids: bool,
    normalized_ids: &HashMap<String, String>,
) {
    let mut response = json!({"name": name, "response": response_value});
    if include_tool_ids {
        let wire_id = normalized_ids
            .get(id)
            .cloned()
            .unwrap_or_else(|| normalize_tool_call_id(id));
        response["id"] = json!(wire_id);
    }
    let function_response = json!({"functionResponse": response});
    if let Some(last) = contents.last_mut().filter(|last| {
        last.get("role").and_then(Value::as_str) == Some("user")
            && last
                .get("parts")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part.get("functionResponse").is_some())
                })
    }) {
        if let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
            parts.push(function_response);
        }
    } else {
        contents.push(json!({"role": "user", "parts": [function_response]}));
    }
}

fn requires_tool_call_id(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    if model.starts_with("claude-") || model.starts_with("gpt-oss-") {
        return true;
    }
    model
        .strip_prefix("gemini-live-")
        .or_else(|| model.strip_prefix("gemini-"))
        .and_then(|rest| {
            let digits: String = rest
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            (!digits.is_empty()).then_some(digits)
        })
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 3)
}

fn normalize_tool_call_id(id: &str) -> String {
    // Pi's regex and subsequent slice operate on UTF-16 code units. Replacing
    // each unit before truncating keeps IDs consistent for non-BMP characters.
    id.encode_utf16()
        .take(64)
        .map(|unit| {
            if unit <= 0x7f {
                let character = unit as u8 as char;
                if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                    return character;
                }
            }
            '_'
        })
        .collect()
}

fn fresh_tool_call_id(name: &str) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let sequence = TOOL_CALL_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!("{name}_{timestamp}_{sequence}")
}

const JSON_SCHEMA_NAME_MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

const JSON_SCHEMA_SUBSCHEMAS: &[&str] = &[
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];

fn rewrite_const_as_enum(schema: &Value) -> Value {
    rewrite_schema(schema, false)
}

fn rewrite_schema(schema: &Value, is_name_map: bool) -> Value {
    match schema {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| rewrite_schema(item, false))
                .collect(),
        ),
        Value::Object(object) => {
            let mut result = Map::new();
            for (key, value) in object {
                let rewritten = if JSON_SCHEMA_SUBSCHEMAS.contains(&key.as_str()) {
                    rewrite_schema(value, false)
                } else if JSON_SCHEMA_NAME_MAPS.contains(&key.as_str()) {
                    rewrite_schema(value, true)
                } else if is_name_map {
                    rewrite_schema(value, false)
                } else {
                    value.clone()
                };
                result.insert(key.clone(), rewritten);
            }
            if !is_name_map && !result.contains_key("enum") {
                if let Some(constant @ (Value::String(_) | Value::Number(_))) =
                    result.remove("const")
                {
                    result.insert("enum".to_owned(), Value::Array(vec![constant]));
                }
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
}
