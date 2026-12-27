//! Google Vertex AI's native Gemini `streamGenerateContent` adapter.
//!
//! Vertex has a different endpoint and authentication scheme from the Gemini
//! Developer API. API keys use Vertex Express at the global endpoint; normal
//! Vertex requests use Application Default Credentials and a project/location
//! resource path.

use std::{
    collections::HashMap,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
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

use crate::runtime::{
    AssistantStreamEvent, ProviderCallContext, ProviderRequestOptions, ThinkingLevel, ToolChoice,
    model::{
        Completion, Message, PiAssistantContent, PiToolCall, ToolCall, ToolSpec,
        normalize_tool_call_arguments,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::callbacks::{StreamEventCallback, TextCallback};
use super::google_genai::{
    GoogleAssistantPartsParams, GoogleGenaiStreamErrorCompletionParams, GoogleRequestAuth,
    GoogleResponse, GoogleSseReader, SendGoogleRequestParams, append_google_function_response_part,
    append_google_text_content, check_google_prompt_block, check_google_response,
    check_google_stream_error, emit_google_stream_block_end, google_assistant_parts,
    google_explicit_thinking_level, google_finish_reason, google_genai_stream_error_completion,
    google_genai_usage, google_open_stream_block, google_params_to_rest_body,
    google_tool_description, google_tool_result_content, google_tool_schema, requires_tool_call_id,
    response_metadata, send_google_request, sleep_before_retry,
    supports_google_strict_tool_sampling, supports_multimodal_function_response,
    thinking_level_name,
};
use super::request::apply_on_payload_hook;

const API_VERSION: &str = "v1";
const VERTEX_CREDENTIALS_MARKER: &str = "gcp-vertex-credentials";

static TOOL_CALL_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    adc: Arc<Mutex<Option<VertexCredentials>>>,
}

struct VertexCredentials {
    digest: Option<[u8; 32]>,
    credentials: AccessTokenCredentials,
}

pub(crate) struct GoogleVertexProviderParams {
    pub(crate) client: Client,
    pub(crate) model_headers: reqwest::header::HeaderMap,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) api_key: String,
    pub(crate) base_url: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) location: Option<String>,
}

impl GoogleVertexProvider {
    pub(crate) fn new(params: GoogleVertexProviderParams) -> Result<Self> {
        let GoogleVertexProviderParams {
            client,
            model_headers,
            provider,
            model,
            api_key,
            base_url,
            project,
            location,
        } = params;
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
        let project = project.filter(|value| !value.is_empty());
        let location = location.filter(|value| !value.is_empty());

        Ok(Self {
            client,
            model_headers,
            provider,
            model,
            api_key: api_key.unwrap_or_default(),
            base_url,
            project,
            location,
            adc: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Google Vertex request was aborted");
        }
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
            project.as_deref().context(
                "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options.",
            )?;
            location.as_deref().context(
                "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options.",
            )?;
        }
        validate_vertex_options(options, tools)?;
        let model_record = find_model(&self.provider, &self.model)
            .or_else(|| find_model("google-vertex", &self.model));
        let contents = json!(google_contents(
            messages,
            &self.provider,
            "google-vertex",
            &self.model,
            model_record
                .as_ref()
                .and_then(|model| model.compat.as_ref()),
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
            let supports_strict_sampling = model_record
                .as_ref()
                .and_then(|record| record.compat.as_ref())
                .and_then(|compat| compat.get("supportsStrictMode"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| supports_google_strict_tool_sampling(&self.model));
            let mut uses_strict_sampling = false;
            let function_declarations = tools
                .iter()
                .map(|tool| {
                    let (schema, strict) = google_tool_schema(tool, supports_strict_sampling)?;
                    uses_strict_sampling |= strict;
                    Ok(json!({
                        "name": tool.name,
                        "description": google_tool_description(tool),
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
        apply_on_payload_hook(options.on_payload.as_ref(), &mut payload, &call_context).await?;
        let (request_model, body) = google_params_to_rest_body(&payload, "Google Vertex AI")?;

        let endpoint = self.stream_endpoint(
            api_key.is_some(),
            project.as_deref(),
            location.as_deref(),
            &request_model,
        )?;
        let request_model_headers = self.model_headers.clone();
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
            &self.provider,
            &request_model_headers,
        )
        .await?;
        if let Some(hook) = options.on_response.as_ref() {
            let metadata = response_metadata(&response);
            hook(&metadata, &call_context).await?;
        }
        let response =
            check_google_response(response, options.signal.as_ref(), "Google Vertex AI").await?;
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut content = Vec::new();
        let mut seen_ids = HashMap::<String, ()>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut stream = GoogleSseReader::new(response);
        let mut text_callback_error = None;
        let stream_result: Result<()> = async {
            while let Some(event) = stream.next_event(options.signal.as_ref()).await? {
                if event == "[DONE]" {
                    continue;
                }
                let payload: Value =
                    serde_json::from_str(&event).context("parse Google Vertex AI stream event")?;
                check_google_stream_error(&payload)?;
                if let Some(hook) = options.on_provider_stream_event.as_ref() {
                    hook(&payload, &call_context).await?;
                }
                if let Some(raw_usage) = payload.get("usageMetadata").and_then(google_genai_usage) {
                    usage = Some(raw_usage);
                }
                if response_id.is_none() {
                    response_id = payload
                        .get("responseId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned);
                }
                if response_model.is_none() {
                    response_model = payload
                        .get("modelVersion")
                        .and_then(Value::as_str)
                        .filter(|model| !model.is_empty())
                        .map(str::to_owned);
                }

                let Some(candidate) = payload
                    .get("candidates")
                    .and_then(Value::as_array)
                    .and_then(|candidates| candidates.first())
                else {
                    check_google_prompt_block(&payload)?;
                    continue;
                };

                if let Some(parts) = candidate
                    .get("content")
                    .and_then(|content| content.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                        let thought_signature = part
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|signature| !signature.is_empty())
                            .map(str::to_owned);
                        if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                            let open_index = google_open_stream_block(&content, is_thought);
                            // Text and thought fragments share the adapter's own
                            // assistant content block list, so the content index is
                            // the index of the block the fragment belongs to.
                            let content_index = open_index.unwrap_or(content.len());
                            if open_index.is_none() {
                                on_stream_event(if is_thought {
                                    AssistantStreamEvent::ThinkingStart { content_index }
                                } else {
                                    AssistantStreamEvent::TextStart { content_index }
                                })?;
                            }
                            append_google_text_content(
                                &mut content,
                                is_thought,
                                fragment,
                                thought_signature.clone(),
                            );
                            if !is_thought && !fragment.is_empty() {
                                text.push_str(fragment);
                                if let Err(error) = on_text(fragment) {
                                    text_callback_error = Some(error);
                                    bail!("Google Vertex AI text callback failed");
                                }
                            }
                            on_stream_event(if is_thought {
                                AssistantStreamEvent::ThinkingDelta {
                                    content_index,
                                    delta: fragment.to_owned(),
                                }
                            } else {
                                AssistantStreamEvent::TextDelta {
                                    content_index,
                                    delta: fragment.to_owned(),
                                }
                            })?;
                        }

                        if let Some(function_call) = part
                            .get("functionCall")
                            .filter(|function_call| !function_call.is_null())
                        {
                            // Pi closes the open text or thinking block before it
                            // appends the function call block.
                            emit_google_stream_block_end(&content, on_stream_event)?;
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
                            let (input, arguments_error) = match function_call.get("args") {
                                None | Some(Value::Null) => {
                                    crate::runtime::model::missing_tool_arguments(name)
                                }
                                Some(value) => normalize_tool_call_arguments(value.clone()),
                            };
                            let arguments = input.as_object().cloned().unwrap_or_default();
                            let content_index = content.len();
                            content.push(PiAssistantContent::ToolCall(PiToolCall {
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments,
                                thought_signature,
                                namespace: None,
                                arguments_error: arguments_error.clone(),
                            }));
                            on_stream_event(AssistantStreamEvent::ToolCallStart {
                                content_index,
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments: String::new(),
                            })?;
                            // Google sends the whole argument object in one part, so
                            // the single delta carries the complete serialized object.
                            on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                content_index,
                                delta: input.to_string(),
                            })?;
                            on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                content_index,
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments: input.clone(),
                                arguments_error: arguments_error.clone(),
                            })?;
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
            Ok(())
        }
        .await;

        if let Some(error) = text_callback_error {
            return Err(error);
        }
        if let Err(error) = stream_result {
            let aborted = options
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled());
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error,
                    aborted,
                },
            ));
        }

        // Pi reports the final text or thinking block once the stream ends.
        emit_google_stream_block_end(&content, on_stream_event)?;

        // The reader can already be marked finished after a terminal event or
        // EOF, in which case its next call returns without polling the signal.
        // Pi checks cancellation after consuming the stream before accepting
        // the final stop reason.
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error: anyhow::anyhow!("Request was aborted"),
                    aborted: true,
                },
            ));
        }

        let Some(reason) = finish_reason.as_deref() else {
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error: anyhow::anyhow!("Google Vertex AI stream ended without a finish reason"),
                    aborted: false,
                },
            ));
        };
        let (stop_reason, error_message) = match google_finish_reason(reason, !calls.is_empty()) {
            Ok(outcome) => outcome,
            Err(error) => {
                return Ok(google_genai_stream_error_completion(
                    GoogleGenaiStreamErrorCompletionParams {
                        text,
                        tool_calls: calls,
                        usage,
                        response_id,
                        content,
                        response_model,
                        raw_stop_reason: finish_reason,
                        error,
                        aborted: false,
                    },
                ));
            }
        };

        Ok(Completion {
            text,
            tool_calls: calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
            content,
            response_model,
            raw_stop_reason: Some(reason.to_owned()),
            error_message,
            // Google reports candidate finishReason, not an explicit endTurn flag.
            end_turn: None,
            ..Completion::default()
        })
    }

    fn stream_endpoint(
        &self,
        use_api_key: bool,
        project: Option<&str>,
        location: Option<&str>,
        model: &str,
    ) -> Result<Url> {
        let model_path = vertex_model_path(model)?;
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
        // @google/genai omits the project/location prefix when the model path is
        // already a full `projects/...` resource name.
        let include_project_location =
            include_project_location && !model_path.starts_with("projects/");

        let has_version = url
            .path_segments()
            .is_some_and(|segments| segments.into_iter().any(is_api_version));
        {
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
            let mut model_segments = model_path.split('/').peekable();
            while let Some(segment) = model_segments.next() {
                if model_segments.peek().is_none() {
                    segments.push(&format!("{segment}:streamGenerateContent"));
                } else {
                    segments.push(segment);
                }
            }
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
        {
            let mut query = url.query_pairs_mut();
            query.clear();
            for (name, value) in updated_pairs {
                query.append_pair(&name, &value);
            }
        }
        Ok(url)
    }

    async fn adc_credentials(
        &self,
        options: &ProviderRequestOptions,
    ) -> Result<AccessTokenCredentials> {
        use sha2::{Digest, Sha256};

        let contents = match request_env_value(options, "GOOGLE_APPLICATION_CREDENTIALS") {
            Some(path) => Some(
                tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("read Google credentials file {path:?}"))?,
            ),
            None => None,
        };
        // Reuse the token only while the file that grants it is unchanged.
        let digest = contents
            .as_deref()
            .map(|bytes| Sha256::digest(bytes).into());
        let mut adc = self.adc.lock().await;
        if let Some(entry) = adc.as_ref()
            && entry.digest == digest
        {
            return Ok(entry.credentials.clone());
        }
        let credentials = build_vertex_adc(contents.as_deref())?;
        *adc = Some(VertexCredentials {
            digest,
            credentials: credentials.clone(),
        });
        Ok(credentials)
    }
}

fn build_vertex_adc(contents: Option<&[u8]>) -> Result<AccessTokenCredentials> {
    // google-cloud-auth is built without its aws-lc default provider, so it signs service-account
    // tokens and makes TLS calls with the process-wide rustls provider. `vanora` installs ring at
    // startup; this covers embedders and tests that never ran `main`.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Some(contents) = contents else {
        return AdcBuilder::default()
            .build_access_token_credentials()
            .context("load Google Application Default Credentials");
    };

    let credentials: Value =
        serde_json::from_slice(contents).context("parse Google credentials file")?;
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
        Some(ToolChoice::Any | ToolChoice::Required) => Ok(Some("ANY")),
        Some(ToolChoice::Function { .. }) => {
            bail!("Google Vertex does not support selecting a named function with tool_choice")
        }
    }
}

/// A boolean provider-behavior override from a model's catalog metadata.
fn compat_flag(compat: Option<&Value>, key: &str) -> Option<bool> {
    compat
        .and_then(|compat| compat.get(key))
        .and_then(Value::as_bool)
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
    // Catalog metadata decides for renamed and custom models; the id
    // heuristics only cover records that carry no metadata.
    let use_level = compat_flag(model.compat.as_ref(), "googleThinkingLevel")
        .unwrap_or_else(|| uses_google_thinking_level(model_id));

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

    if use_level {
        return Ok(Some(json!({
            "includeThoughts": true,
            "thinkingLevel": wire_level.to_ascii_uppercase(),
        })));
    }

    let budget = google_thinking_budget(model_id, &wire_level, options);
    Ok(Some(json!({
        "includeThoughts": true,
        "thinkingBudget": budget,
    })))
}

fn disabled_google_thinking_config(model_id: &str, model: &ModelRecord) -> Result<Value> {
    let use_level = compat_flag(model.compat.as_ref(), "googleThinkingLevel")
        .unwrap_or_else(|| uses_google_thinking_level(model_id));
    if !use_level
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
    if requested == ThinkingLevel::Persistent {
        if google_level_is_supported(model, ThinkingLevel::Persistent) {
            return Ok(ThinkingLevel::Persistent);
        }
        return clamp_google_thinking_level(model_id, model, ThinkingLevel::Medium);
    }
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
    let key = thinking_level_name(level);
    match model
        .thinking_level_map
        .as_ref()
        .and_then(|mapping| mapping.get(key))
    {
        Some(None) => false,
        Some(Some(_)) => true,
        None => !matches!(
            level,
            ThinkingLevel::Xhigh | ThinkingLevel::Max | ThinkingLevel::Persistent
        ),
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
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
        .unwrap_or(thinking_level_name(level));
    let normalized = mapped.to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "minimal" | "low" | "medium" | "high" | "xhigh"
    ) {
        return Ok(normalized);
    }
    bail!(
        "unsupported Google thinking level mapping for google-vertex/{model_id}: {level:?} -> {mapped}"
    )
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
            "high" | "xhigh" => budgets.high,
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
        matches!(
            (version.next(), version.next()),
            (Some('4'..='9'), _) | (Some('1'..='9'), Some('0'..='9'))
        )
    });
    gemini_three
        || gemini_four_or_later
        || id == "gemini-flash-latest"
        || id == "gemini-flash-lite-latest"
        || id.contains("gemma4")
        || id.contains("gemma-4")
}

#[allow(clippy::too_many_arguments)]
async fn send_vertex_request(
    client: &Client,
    endpoint: Url,
    auth: GoogleRequestAuth<'_>,
    body: &Value,
    options: &ProviderRequestOptions,
    base_url: &str,
    provider: &str,
    model_headers: &reqwest::header::HeaderMap,
) -> Result<GoogleResponse> {
    // Keep Vertex retries outside the shared sender so they match Pi's SDK
    // wrapper: Google ApiError exposes status but not response headers, so
    // retryGoogleRequest uses status-only retries and exponential backoff.
    let mut attempt_options = options.clone();
    attempt_options.max_retries = Some(0);
    let max_retries = options.max_retries.unwrap_or_default();
    let mut retries = 0;

    loop {
        let response = send_google_request(SendGoogleRequestParams {
            client,
            endpoint: endpoint.clone(),
            auth,
            body,
            options: &attempt_options,
            base_url,
            model_headers,
            provider,
            provider_label: "Google Vertex AI",
        })
        .await?;
        let metadata = response.metadata();
        if retries >= max_retries
            || !(matches!(metadata.status, 408 | 409 | 429) || metadata.status >= 500)
        {
            return Ok(response);
        }

        // Pi's @google/genai ApiError exposes the status but not the response
        // headers to retryGoogleRequest. Vertex therefore uses the same
        // exponential backoff as Google GenAI and ignores Retry-After and
        // x-should-retry headers here.
        let delay = super::retry::backoff_delay(retries);
        retries += 1;
        drop(response);
        sleep_before_retry(delay, options.signal.as_ref(), "Google Vertex AI").await?;
    }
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
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

fn request_option_value(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_owned)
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

/// Build the Vertex model resource path the way @google/genai's `tModel()` does:
/// an id may already be a `publishers/...` resource path, a `publisher/model`
/// shorthand, or a bare model id, and reserved delimiters are rejected.
fn vertex_model_path(model: &str) -> Result<String> {
    if model.is_empty() {
        bail!("model is required and must be a string");
    }
    if model.contains("..") || model.contains('?') || model.contains('&') {
        bail!("invalid model parameter");
    }
    if model.starts_with("publishers/")
        || model.starts_with("projects/")
        || model.starts_with("models/")
    {
        return Ok(model.to_owned());
    }
    if let Some((publisher, model_id)) = model.split_once('/') {
        return Ok(format!("publishers/{publisher}/models/{model_id}"));
    }
    Ok(format!("publishers/google/models/{model}"))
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
fn google_contents(
    messages: &[Message],
    provider: &str,
    api: &str,
    model: &str,
    compat: Option<&Value>,
    supports_images: bool,
) -> Result<Vec<Value>> {
    let mut contents = Vec::new();
    let mut tool_names = HashMap::<String, String>::new();
    let include_tool_ids =
        compat_flag(compat, "googleToolCallIds").unwrap_or_else(|| requires_tool_call_id(model));
    let mut normalized_ids = HashMap::<String, String>::new();
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut tool_results = HashMap::<String, ()>::new();
    let mut dropped_tool_call_ids = std::collections::HashSet::<String>::new();
    let mut after_dropped_assistant = false;

    for message in messages {
        match message {
            Message::Developer { text, .. } => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                contents.push(json!({
                    "role": "user",
                    "parts": [{"text": crate::runtime::model::developer_turn_text(text)}]
                }));
            }
            Message::User(content)
            | Message::UserAt { text: content, .. }
            | Message::Notification { text: content, .. } => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                contents.push(json!({"role": "user", "parts": [{"text": message.text_for_provider(content)}]}));
            }
            Message::UserWithImages { text, images, .. } => {
                append_missing_vertex_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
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
                replay,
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
                    for call in tool_calls {
                        dropped_tool_call_ids.insert(call.id.clone());
                    }
                    if let Some(replay) = replay {
                        for block in &replay.content {
                            if let PiAssistantContent::ToolCall(call) = block {
                                dropped_tool_call_ids.insert(call.id.clone());
                            }
                        }
                    }
                    after_dropped_assistant = true;
                    continue;
                }
                after_dropped_assistant = false;

                let parts = google_assistant_parts(GoogleAssistantPartsParams {
                    replay: replay.as_deref(),
                    text,
                    tool_calls,
                    provider,
                    api,
                    model,
                    include_tool_ids,
                    normalized_ids: &mut normalized_ids,
                    tool_names: &mut tool_names,
                    pending_tool_calls: &mut pending_tool_calls,
                });
                for (call_id, _) in &pending_tool_calls {
                    dropped_tool_call_ids.remove(call_id.as_str());
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => {
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                {
                    continue;
                }
                let name = replay
                    .as_ref()
                    .map(|replay| replay.tool_name.as_str())
                    .or_else(|| tool_names.get(id).map(String::as_str))
                    .with_context(|| {
                        format!("Google function response {id:?} has no matching function call")
                    })?;
                let (text_result, image_parts) =
                    google_tool_result_content(replay.as_deref(), content, supports_images);
                let has_text = !text_result.trim().is_empty();
                let has_images = !image_parts.is_empty();
                let response_value = if has_text {
                    text_result
                } else if has_images {
                    "(see attached image)".to_owned()
                } else {
                    String::new()
                };
                let response = if *is_error {
                    json!({"error": response_value})
                } else {
                    json!({"output": response_value})
                };
                let multimodal_function_response =
                    compat_flag(compat, "googleMultimodalFunctionResponse")
                        .unwrap_or_else(|| supports_multimodal_function_response(model));
                let mut function_response = json!({"name": name, "response": response});
                if has_images && multimodal_function_response {
                    function_response["parts"] = json!(image_parts);
                }
                if include_tool_ids {
                    let wire_id = normalized_ids
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.clone());
                    function_response["id"] = json!(wire_id);
                }
                if pending_tool_calls.iter().any(|(call_id, _)| call_id == id) {
                    tool_results.insert(id.clone(), ());
                }
                append_google_function_response_part(
                    &mut contents,
                    json!({"functionResponse": function_response}),
                );
                if has_images && !multimodal_function_response {
                    let mut parts = vec![json!({"text": "Tool result image:"})];
                    parts.extend(image_parts);
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Archived(_) => {}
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
            .unwrap_or_else(|| id.to_owned());
        response["id"] = json!(wire_id);
    }
    append_google_function_response_part(contents, json!({"functionResponse": response}));
}

fn fresh_tool_call_id(name: &str) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let sequence = TOOL_CALL_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!("{name}_{timestamp}_{sequence}")
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use super::*;
    use crate::runtime::{
        CacheRetention, ConstrainedSampling, ProviderHttpRequest, ProviderHttpResponse,
        ProviderResponse, ProviderResponseBody, ProviderTransport, StrictSampling,
    };

    struct ScriptedTransport {
        responses: Mutex<VecDeque<(u16, String)>>,
        requests: Mutex<Vec<ProviderHttpRequest>>,
    }

    impl ScriptedTransport {
        fn with_responses(responses: Vec<(u16, String)>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl ProviderTransport for ScriptedTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            self.requests.lock().unwrap().push(request);
            let (status, payload) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, String::new()));
            Box::pin(async move {
                let (sender, body) = ProviderResponseBody::channel(1);
                let _ = sender.send(Ok(payload.into_bytes())).await;
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status,
                        status_text: None,
                        headers: Default::default(),
                    },
                    body,
                })
            })
        }
    }

    fn provider() -> GoogleVertexProvider {
        GoogleVertexProvider::new(GoogleVertexProviderParams {
            client: Client::new(),
            model_headers: reqwest::header::HeaderMap::new(),
            provider: "google-vertex".to_owned(),
            model: "gemini-test".to_owned(),
            api_key: "test-key".to_owned(),
            base_url: Some("https://example.test".to_owned()),
            project: None,
            location: None,
        })
        .expect("Vertex provider")
    }

    fn sse(payload: Value) -> String {
        format!("data: {payload}\n\n")
    }

    fn stream_body(reason: &str) -> String {
        sse(json!({
            "responseId": "resp-1",
            "modelVersion": "gemini-test",
            "candidates": [{
                "content": {"parts": [{"text": "hello"}]},
                "finishReason": reason
            }],
            "usageMetadata": {
                "promptTokenCount": 12,
                "cachedContentTokenCount": 2,
                "candidatesTokenCount": 3,
                "thoughtsTokenCount": 1,
                "totalTokenCount": 18
            }
        }))
    }

    async fn complete(
        transport: Arc<ScriptedTransport>,
        options: ProviderRequestOptions,
    ) -> (Result<Completion>, Vec<AssistantStreamEvent>) {
        let mut events = Vec::new();
        let result = provider()
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "system",
                &[],
                &ProviderRequestOptions {
                    http_transport: Some(transport),
                    ..options
                },
                &mut |_| Ok(()),
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
            )
            .await;
        (result, events)
    }

    #[test]
    fn catalog_metadata_controls_vertex_thinking_level() {
        let model = |compat: Value| crate::runtime::ModelRecord {
            provider: "google-vertex".to_owned(),
            id: "renamed-vertex".to_owned(),
            name: "Renamed Vertex".to_owned(),
            api: "google-vertex".to_owned(),
            base_url: Some("https://example.test".to_owned()),
            context_window: 128_000,
            max_output_tokens: 8_192,
            capabilities: crate::runtime::ModelCapabilities {
                input_modalities: vec!["text".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning: true,
                tools: Some(true),
                structured_output: Some(true),
            },
            cost: crate::runtime::ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: Default::default(),
            compat: Some(compat),
            extra: Default::default(),
        };
        let options = ProviderRequestOptions {
            reasoning: Some(ThinkingLevel::Medium),
            ..Default::default()
        };

        // A renamed model keeps the thinking-level wire format through catalog
        // metadata instead of the id heuristic.
        let renamed = model(json!({"googleThinkingLevel": true}));
        let config = google_thinking_config("renamed-vertex", Some(&renamed), &options)
            .unwrap()
            .expect("thinking config");
        assert!(config.get("thinkingLevel").is_some(), "{config}");

        let revoked = model(json!({"googleThinkingLevel": false}));
        let config = google_thinking_config("renamed-vertex", Some(&revoked), &options)
            .unwrap()
            .expect("thinking config");
        assert!(config.get("thinkingBudget").is_some(), "{config}");
    }

    // The two native endpoints have independent thinking-level validation paths.
    // Confirm that the highest advertised level reaches both on the wire.
    #[tokio::test]
    async fn gemini_xhigh_reaches_both_native_endpoints() -> Result<()> {
        for provider in ["google", "google-vertex"] {
            let transport = Arc::new(ScriptedTransport::with_responses(vec![(
                200,
                stream_body("STOP"),
            )]));
            let client = crate::runtime::provider::ProviderClient::new(
                provider.parse()?,
                None,
                "gemini-4-hydrogen",
                "test-key".to_owned(),
                Some("https://example.test".to_owned()),
                None,
                None,
            )?;
            client
                .complete(
                    &[Message::User("go".to_owned())],
                    "",
                    &[],
                    &ProviderRequestOptions {
                        reasoning: Some(ThinkingLevel::Xhigh),
                        http_transport: Some(transport.clone()),
                        ..Default::default()
                    },
                    &mut |_| Ok(()),
                )
                .await?;
            let requests = transport.requests.lock().unwrap();
            let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap())?;
            assert_eq!(
                body["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH",
                "{provider}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_starts_before_payload_and_reports_usage_and_stop_reason() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            stream_body("STOP"),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Google Vertex completion");

        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AssistantStreamEvent::Start))
                .count(),
            1
        );
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        assert_eq!(completion.raw_stop_reason.as_deref(), Some("STOP"));
        let usage = completion.usage.expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 2);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.reasoning_tokens, Some(1));
        assert_eq!(usage.total_tokens, 18);
    }

    #[tokio::test]
    async fn maps_finish_reasons_to_stop_reasons() {
        for (reason, expected, error) in [
            ("STOP", "stop", false),
            ("MAX_TOKENS", "length", false),
            ("CONTINUATION", "length", false),
            ("SAFETY", "error", true),
        ] {
            let transport = Arc::new(ScriptedTransport::with_responses(vec![(
                200,
                stream_body(reason),
            )]));
            let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
            let completion = completion.expect("Google Vertex completion");
            assert_eq!(completion.stop_reason.as_deref(), Some(expected));
            assert_eq!(completion.error_message.is_some(), error);
            assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        }
    }

    #[tokio::test]
    async fn error_before_first_payload_still_emits_start() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            "data: not-json\n\n".to_owned(),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("stream failures become error completions");
        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn retries_transient_statuses_and_forwards_timeout() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (500, r#"{"error":{"message":"boom"}}"#.to_owned()),
            (200, stream_body("STOP")),
        ]));
        let (completion, _) = complete(
            transport.clone(),
            ProviderRequestOptions {
                max_retries: Some(1),
                timeout_ms: Some(4_321),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        )
        .await;
        let completion = completion.expect("retried Google Vertex completion");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.timeout_ms == Some(4_321))
        );
        let body: Value = serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
        // Vertex has no cache-retention request field; cached tokens only appear
        // in usage metadata.
        assert!(body.get("cacheRetention").is_none());
        assert!(body.get("cachedContent").is_none());
    }

    #[tokio::test]
    async fn compat_supports_strict_mode_overrides_model_name_heuristic() {
        let model_id = "custom-vertex-strict-model";
        crate::runtime::model_catalog::replace_dynamic_provider_models(
            "google-vertex",
            vec![crate::runtime::ModelRecord {
                provider: "google-vertex".to_owned(),
                id: model_id.to_owned(),
                name: "Custom Strict Vertex".to_owned(),
                api: "google-vertex".to_owned(),
                base_url: Some("https://example.test".to_owned()),
                context_window: 128_000,
                max_output_tokens: 8_192,
                capabilities: crate::runtime::ModelCapabilities {
                    input_modalities: vec!["text".to_owned()],
                    output_modalities: vec!["text".to_owned()],
                    reasoning: false,
                    tools: Some(true),
                    structured_output: Some(true),
                },
                cost: crate::runtime::ModelCost::default(),
                thinking_level_map: None,
                prompt_cache: None,
                input_limits: None,
                headers: Default::default(),
                compat: Some(json!({"supportsStrictMode": true})),
                extra: Default::default(),
            }],
        );
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            stream_body("STOP"),
        )]));
        let tool = ToolSpec {
            name: "lookup".to_owned(),
            description: "Look up a record".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Require,
            }),
            execution_mode: None,
        };
        let p = GoogleVertexProvider::new(GoogleVertexProviderParams {
            client: Client::new(),
            model_headers: reqwest::header::HeaderMap::new(),
            provider: "google-vertex".to_owned(),
            model: model_id.to_owned(),
            api_key: "test-key".to_owned(),
            base_url: Some("https://example.test".to_owned()),
            project: None,
            location: None,
        })
        .expect("Vertex provider");
        let completion = p
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "system",
                &[tool],
                &ProviderRequestOptions {
                    http_transport: Some(transport.clone()),
                    ..Default::default()
                },
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await
            .expect("compat.supportsStrictMode=true enables strict tool sampling");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        let requests = transport.requests.lock().unwrap();
        let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );
        crate::runtime::model_catalog::replace_dynamic_provider_models("google-vertex", Vec::new());
    }

    #[tokio::test]
    async fn explicit_adc_file_changes_take_effect_on_the_next_request() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("adc.json");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/token", listener.local_addr()?);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            let body = json!({"access_token":"local", "token_type":"Bearer", "expires_in":3600});
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.to_string().len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        std::fs::write(&path, json!({"type":"authorized_user","client_id":"local", "client_secret":"local", "refresh_token":"local", "token_uri":endpoint}).to_string())?;
        let mut provider = provider();
        provider.api_key.clear();
        let options = ProviderRequestOptions {
            project: Some("local".into()),
            location: Some("us-central1".into()),
            env: Some(
                [(
                    "GOOGLE_APPLICATION_CREDENTIALS".into(),
                    path.display().to_string(),
                )]
                .into(),
            ),
            http_transport: Some(Arc::new(ScriptedTransport::with_responses(vec![
                (
                    200,
                    stream_body("STOP")
                );
                2
            ]))),
            ..Default::default()
        };
        let request = async || {
            provider
                .complete_with_stream_events(
                    &[Message::User("go".into())],
                    "",
                    &[],
                    &options,
                    &mut |_| Ok(()),
                    &mut |_| Ok(()),
                )
                .await
        };
        request().await?;
        server.await?;
        std::fs::write(&path, "{}")?;
        let error = request()
            .await
            .err()
            .context("used the old credential after replacement")?;
        assert!(error.to_string().contains("credentials file"), "{error:#}");
        Ok(())
    }
}
