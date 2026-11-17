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
    AssistantStreamEvent, GoogleThinkingLevel, ProviderCallContext, ProviderRequestOptions,
    ThinkingLevel, ToolChoice,
    model::{
        Completion, Message, PiAssistantContent, PiToolCall, ToolCall, ToolSpec,
        normalize_tool_call_arguments,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::google_genai::{
    GoogleRequestAuth, GoogleResponse, GoogleSseReader, append_google_function_response_part,
    append_google_text_content, check_google_response, check_google_stream_error,
    google_assistant_parts, google_params_to_rest_body, google_tool_result_content,
    google_tool_schema, response_metadata, send_google_request,
    supports_google_strict_tool_sampling, supports_multimodal_function_response,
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
        self.complete_with_stream_events(messages, system, tools, options, on_text, &mut |_| Ok(()))
            .await
    }

    pub(crate) async fn complete_with_stream_events<F, E>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
        on_stream_event: &mut E,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
        E: FnMut(AssistantStreamEvent) -> Result<()>,
    {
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
        let model_record = find_model("google-vertex", &self.model);
        let contents = json!(google_contents(
            messages,
            &self.provider,
            "google-vertex",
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
            &request_model_headers,
        )
        .await?;
        if let Some(hook) = options.on_response.as_ref() {
            let metadata = response_metadata(&response);
            hook(&metadata, &call_context).await?;
        }
        let response =
            check_google_response(response, options.signal.as_ref(), "Google Vertex AI").await?;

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
        let mut stream_started = false;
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
                if !stream_started {
                    on_stream_event(AssistantStreamEvent::Start)?;
                    stream_started = true;
                }
                if let Some(raw_usage) = payload.get("usageMetadata").and_then(google_vertex_usage)
                {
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
                            let open_index = vertex_open_stream_block(&content, is_thought);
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
                            emit_vertex_stream_block_end(&content, on_stream_event)?;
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
            return Ok(google_vertex_stream_error_completion(
                text,
                calls,
                usage,
                response_id,
                content,
                response_model,
                finish_reason,
                error,
                aborted,
            ));
        }

        // Pi reports the final text or thinking block once the stream ends.
        emit_vertex_stream_block_end(&content, on_stream_event)?;

        // The reader can already be marked finished after a terminal event or
        // EOF, in which case its next call returns without polling the signal.
        // Pi checks cancellation after consuming the stream before accepting
        // the final stop reason.
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            return Ok(google_vertex_stream_error_completion(
                text,
                calls,
                usage,
                response_id,
                content,
                response_model,
                finish_reason,
                anyhow::anyhow!("Request was aborted"),
                true,
            ));
        }

        let Some(reason) = finish_reason.as_deref() else {
            return Ok(google_vertex_stream_error_completion(
                text,
                calls,
                usage,
                response_id,
                content,
                response_model,
                finish_reason,
                anyhow::anyhow!("Google Vertex AI stream ended without a finish reason"),
                false,
            ));
        };
        let (stop_reason, error_message) = match reason {
            "STOP" if calls.is_empty() => ("stop", None),
            "STOP" => ("toolUse", None),
            // Pi maps both a per-request token limit and Gemini's continuation
            // marker to a completed turn at the length boundary. It does not
            // transparently resume the stream after CONTINUATION.
            "MAX_TOKENS" | "CONTINUATION" => ("length", None),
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
            | "NO_IMAGE" => ("error", Some(format!("Provider stopped with: {reason}"))),
            other => {
                return Ok(google_vertex_stream_error_completion(
                    text,
                    calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    finish_reason.clone(),
                    anyhow::anyhow!("Unhandled stop reason: {other}"),
                    false,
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

/// Return the index of the assistant content block an incoming text or thought
/// fragment belongs to when the stream's last block can still absorb it.
///
/// Vertex shares the Gemini block rules, but the Google GenAI adapter keeps this
/// helper private to its own module.
fn vertex_open_stream_block(content: &[PiAssistantContent], is_thought: bool) -> Option<usize> {
    match (content.last(), is_thought) {
        (Some(PiAssistantContent::Thinking(_)), true)
        | (Some(PiAssistantContent::Text(_)), false) => Some(content.len() - 1),
        _ => None,
    }
}

/// Close the text or thinking block a stream ended on, so its end event carries
/// the final content. Tool blocks are complete when they are pushed.
fn emit_vertex_stream_block_end<E>(
    content: &[PiAssistantContent],
    on_stream_event: &mut E,
) -> Result<()>
where
    E: FnMut(AssistantStreamEvent) -> Result<()>,
{
    let Some(content_index) = content.len().checked_sub(1) else {
        return Ok(());
    };
    match &content[content_index] {
        PiAssistantContent::Text(block) => on_stream_event(AssistantStreamEvent::TextEnd {
            content_index,
            content: block.text.clone(),
        }),
        PiAssistantContent::Thinking(block) => on_stream_event(AssistantStreamEvent::ThinkingEnd {
            content_index,
            content: block.thinking.clone(),
        }),
        _ => Ok(()),
    }
}

fn google_vertex_stream_error_completion(
    text: String,
    tool_calls: Vec<ToolCall>,
    usage: Option<crate::ProviderUsage>,
    response_id: Option<String>,
    content: Vec<PiAssistantContent>,
    response_model: Option<String>,
    raw_stop_reason: Option<String>,
    error: anyhow::Error,
    aborted: bool,
) -> Completion {
    Completion {
        text,
        tool_calls,
        usage,
        cost_multiplier: None,
        stop_reason: Some(if aborted { "aborted" } else { "error" }.to_owned()),
        response_id,
        content,
        response_model,
        raw_stop_reason,
        error_message: Some(error.to_string()),
        end_turn: None,
        ..Completion::default()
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
        Some(ToolChoice::Any | ToolChoice::Required) => Ok(Some("ANY")),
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

    let budget = google_thinking_budget(model_id, &wire_level, options);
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

async fn send_vertex_request(
    client: &Client,
    endpoint: Url,
    auth: GoogleRequestAuth<'_>,
    body: &Value,
    options: &ProviderRequestOptions,
    base_url: &str,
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
        if retries >= max_retries
            || !(matches!(metadata.status, 408 | 409 | 429) || metadata.status >= 500)
        {
            return Ok(response);
        }

        // Pi's @google/genai ApiError exposes the status but not the response
        // headers to retryGoogleRequest. Vertex therefore uses the same
        // exponential backoff as Google GenAI and ignores Retry-After and
        // x-should-retry headers here.
        let delay = vertex_default_retry_delay(retries);
        retries += 1;
        drop(response);
        sleep_vertex_retry(delay, options.signal.as_ref()).await?;
    }
}

fn vertex_default_retry_delay(retry_index: u32) -> Duration {
    let base_ms = (500.0 * 2_f64.powi(retry_index.min(4) as i32)).min(8_000.0);
    let clock_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter_fraction = f64::from(clock_nanos % 250_000_000) / 1_000_000_000.0;
    Duration::from_millis((base_ms * (1.0 - jitter_fraction)).ceil() as u64)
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
    supports_images: bool,
) -> Result<Vec<Value>> {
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
                    continue;
                }

                let parts = google_assistant_parts(
                    replay.as_ref(),
                    text,
                    tool_calls,
                    provider,
                    api,
                    model,
                    include_tool_ids,
                    &mut normalized_ids,
                    &mut tool_names,
                    &mut pending_tool_calls,
                );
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
                let name = replay
                    .as_ref()
                    .map(|replay| replay.tool_name.as_str())
                    .or_else(|| tool_names.get(id).map(String::as_str))
                    .with_context(|| {
                        format!("Google function response {id:?} has no matching function call")
                    })?;
                let (text_result, image_parts) =
                    google_tool_result_content(replay.as_ref(), content, supports_images);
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
                let multimodal_function_response = supports_multimodal_function_response(model);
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
            if !is_name_map
                && !result.contains_key("enum")
                && let Some(constant @ (Value::String(_) | Value::Number(_))) =
                    result.remove("const")
            {
                result.insert("enum".to_owned(), Value::Array(vec![constant]));
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
}
