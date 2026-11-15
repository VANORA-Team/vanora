//! OpenAI Chat Completions API streaming adapter.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};

use crate::{
    CacheRetention, ClientIdentity, ProviderRequestOptions, ProviderUsage, StandardUserAgent,
    ToolChoice, UserAgentMode,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::stream_sse;

/// Native adapter for providers that implement OpenAI Chat Completions.
///
/// This deliberately targets `/chat/completions`; it does not attempt to
/// translate other provider APIs into the Completions protocol.
pub(crate) struct OpenAiCompletionsProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub model_headers: reqwest::header::HeaderMap,
    pub compat: Option<Value>,
}

impl OpenAiCompletionsProvider {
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
        let transcript_messages = transform_transcript(messages);
        let mut transcript = Vec::with_capacity(transcript_messages.len() + 1);
        if !system.is_empty() {
            transcript.push(json!({"role": "system", "content": system}));
        }

        for message in &transcript_messages {
            match message {
                Message::User(content) => {
                    transcript.push(json!({"role": "user", "content": content}));
                }
                Message::UserWithImages { text, images } => {
                    let mut content =
                        Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    content.extend(images.iter().map(|image| {
                        json!({
                            "type": "image_url",
                            "image_url": {"url": image.data_url()}
                        })
                    }));
                    if content.is_empty() {
                        continue;
                    }
                    transcript.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    // Chat Completions accepts null assistant content when the
                    // message consists only of tool calls. Pi filters blank
                    // assistant text and drops records with neither text nor calls.
                    if text.trim().is_empty() && tool_calls.is_empty() {
                        continue;
                    }
                    let mut assistant = json!({
                        "role": "assistant",
                        "content": if text.trim().is_empty() { Value::Null } else { json!(text) }
                    });
                    if !tool_calls.is_empty() {
                        assistant["tool_calls"] = Value::Array(
                            tool_calls
                                .iter()
                                .map(|call| {
                                    json!({
                                        "id": call.id,
                                        "type": "function",
                                        "function": {
                                            "name": call.name,
                                            "arguments": call.input.to_string()
                                        }
                                    })
                                })
                                .collect(),
                        );
                    }
                    transcript.push(assistant);
                }
                Message::ToolResult { id, content, .. } => {
                    transcript.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": if content.trim().is_empty() {
                            "(no tool output)"
                        } else {
                            content.as_str()
                        }
                    }));
                }
            }
        }

        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema
                    }
                })
            })
            .collect::<Vec<_>>();

        let mut request_body = json!({
            "model": self.model,
            "messages": transcript,
            "stream": true,
            "stream_options": { "include_usage": true }
        });
        let cache_retention = resolve_cache_retention(options);
        let supports_long_cache_retention =
            supports_long_cache_retention(&self.provider, &self.base_url, self.compat.as_ref());
        let prompt_cache_key_mode = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("promptCacheKeyMode"))
            .and_then(Value::as_str);
        let supports_prompt_cache_key = match prompt_cache_key_mode {
            Some("enabled") => true,
            Some("disabled") => false,
            Some("auto") | None => {
                self.base_url.contains("api.openai.com")
                    || (cache_retention == CacheRetention::Long && supports_long_cache_retention)
            }
            Some(_) => false,
        };
        if cache_retention != CacheRetention::None {
            if supports_prompt_cache_key && let Some(session_id) = options.session_id.as_deref() {
                request_body["prompt_cache_key"] = json!(clamp_prompt_cache_key(session_id));
            }
            if cache_retention == CacheRetention::Long && supports_long_cache_retention {
                request_body["prompt_cache_retention"] = json!("24h");
            }
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
        }

        if let Some(temperature) = options.temperature {
            if !temperature.is_finite() {
                bail!("OpenAI Chat Completions temperature must be a finite number");
            }
            request_body["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = options.max_tokens.filter(|value| *value > 0) {
            // Pi allows a per-model compat override, then detects the field
            // from the provider and base URL when the override is absent.
            let field = if uses_legacy_max_tokens_field(
                &self.provider,
                &self.base_url,
                self.compat.as_ref(),
            ) {
                "max_tokens"
            } else {
                "max_completion_tokens"
            };
            request_body[field] = json!(max_tokens);
        }
        if let Some(tool_choice) = &options.tool_choice {
            request_body["tool_choice"] = completions_tool_choice(tool_choice);
        }
        if let Some(sampling_params) = &options.sampling_params {
            // Pi applies arbitrary request sampling values last, so they can
            // intentionally override the named fields above.
            for (name, value) in sampling_params {
                request_body[name] = value.clone();
            }
        }

        let api_key = options
            .api_key
            .as_ref()
            .map_or(self.api_key.as_str(), |value| value.expose_secret());
        let api_key = if api_key.is_empty() {
            if has_nonempty_auth_header(options) {
                // Pi initializes the OpenAI SDK with this fallback when a
                // caller supplies proxy authentication through custom headers.
                // A caller Authorization header overrides it; Cloudflare's
                // cf-aig-authorization header is sent alongside it.
                "unused"
            } else {
                bail!("No API key for provider: {}", self.provider);
            }
        } else {
            api_key
        };
        let headers = completions_headers(
            &self.provider,
            &self.base_url,
            &self.model_headers,
            options.identity.as_ref(),
            options,
            cache_retention,
            self.compat.as_ref(),
            api_key,
        )?;
        let mut request = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .headers(headers)
            .body(
                serde_json::to_vec(&request_body)
                    .context("encode OpenAI Chat Completions request")?,
            );
        if let Some(timeout_ms) = options.timeout_ms {
            request = request.timeout(Duration::from_millis(timeout_ms));
        }
        let response = request
            .send()
            .await
            .context("send OpenAI Chat Completions request")?;
        let response = check_completions_response(response).await?;

        let mut text = String::new();
        let mut streamed_calls = Vec::<StreamedToolCall>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }

            let payload: Value = serde_json::from_str(event)
                .context("parse OpenAI Chat Completions stream chunk")?;
            if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
                bail!(
                    "OpenAI Chat Completions stream error: {}",
                    provider_error_message(error)
                );
            }
            if let Some(reported_usage) = payload.get("usage").and_then(parse_chat_usage) {
                usage = Some(reported_usage);
            }
            if response_id.is_none() {
                response_id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }

            let Some(choice) = payload
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
            else {
                return Ok(());
            };

            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                finish_reason = Some(reason.to_owned());
            }
            if usage.is_none()
                && let Some(reported_usage) = choice.get("usage").and_then(parse_chat_usage)
            {
                // Some OpenAI-compatible providers put usage on each choice
                // instead of the final top-level chunk.
                usage = Some(reported_usage);
            }

            let Some(delta) = choice.get("delta") else {
                return Ok(());
            };
            if let Some(content) = delta.get("content") {
                match content {
                    Value::String(fragment) if !fragment.is_empty() => {
                        text.push_str(fragment);
                        on_text(fragment)?;
                    }
                    Value::Null => {}
                    Value::String(_) => {}
                    other => bail!("unsupported OpenAI Chat Completions content delta: {other}"),
                }
            }

            if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                for tool_delta in tool_deltas {
                    merge_tool_delta(&mut streamed_calls, tool_delta)?;
                }
            }
            Ok(())
        })
        .await?;

        let raw_reason = finish_reason
            .as_deref()
            .context("OpenAI Chat Completions stream ended without finish_reason")?;
        let reason = match raw_reason {
            "stop" | "end" => "stop",
            "length" => "length",
            "tool_calls" | "function_call" => "toolUse",
            "content_filter" | "network_error" => {
                bail!("OpenAI Chat Completions finished with reason {raw_reason:?}");
            }
            other => bail!("unknown OpenAI Chat Completions finish_reason {other:?}"),
        };

        // Tool deltas can be interleaved. The protocol's `index` defines their
        // order in the assistant message, independent of arrival order.
        streamed_calls.sort_by_key(|call| call.index.unwrap_or(call.order as u64));
        let tool_calls = streamed_calls
            .into_iter()
            .map(finish_tool_call)
            .collect::<Result<Vec<_>>>()?;

        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason: Some(reason.to_owned()),
            response_id,
        })
    }
}

fn has_nonempty_auth_header(options: &ProviderRequestOptions) -> bool {
    options.headers.as_ref().is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            (name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("cf-aig-authorization"))
                && value
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
        })
    })
}

fn completions_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({
            "type": "function",
            "function": {"name": name}
        }),
    }
}

fn uses_legacy_max_tokens_field(provider: &str, base_url: &str, compat: Option<&Value>) -> bool {
    match compat
        .and_then(|compat| compat.get("maxTokensField"))
        .and_then(Value::as_str)
    {
        Some("max_tokens") => return true,
        Some("max_completion_tokens") => return false,
        _ => {}
    }
    let provider = provider.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    let legacy_by_provider = matches!(
        provider.as_str(),
        "deepseek"
            | "moonshotai"
            | "moonshotai-cn"
            | "cloudflare-ai-gateway"
            | "together"
            | "nvidia"
            | "ant-ling"
            | "zai"
            | "zai-coding-cn"
    );
    legacy_by_provider
        || [
            "chutes.ai",
            "deepseek.com",
            "api.moonshot.",
            "gateway.ai.cloudflare.com",
            "api.together.ai",
            "api.together.xyz",
            "integrate.api.nvidia.com",
            "api.ant-ling.com",
            "api.z.ai",
            "open.bigmodel.cn",
        ]
        .iter()
        .any(|host| base_url.contains(host))
}

fn completions_headers(
    provider: &str,
    base_url: &str,
    model_headers: &HeaderMap,
    identity: Option<&ClientIdentity>,
    options: &ProviderRequestOptions,
    cache_retention: CacheRetention,
    compat: Option<&Value>,
    api_key: &str,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    insert_completions_header(
        &mut headers,
        USER_AGENT.as_str(),
        &format_user_agent(identity),
    )?;
    insert_completions_header(&mut headers, ACCEPT.as_str(), "text/event-stream")?;
    insert_completions_header(&mut headers, CONTENT_TYPE.as_str(), "application/json")?;
    if !api_key.is_empty() {
        insert_completions_header(
            &mut headers,
            AUTHORIZATION.as_str(),
            &format!("Bearer {api_key}"),
        )?;
    }

    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        if provider == "openrouter" || host.ends_with("openrouter.ai") {
            insert_completions_header(&mut headers, "HTTP-Referer", &attribution.url)?;
            insert_completions_header(&mut headers, "X-OpenRouter-Title", &attribution.name)?;
            if let Some(categories) = attribution
                .categories
                .as_ref()
                .filter(|values| !values.is_empty())
            {
                insert_completions_header(
                    &mut headers,
                    "X-OpenRouter-Categories",
                    &categories.join(","),
                )?;
            }
        } else if provider == "nvidia" || host == "integrate.api.nvidia.com" {
            let mut chars = attribution.name.chars();
            let origin = chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default();
            insert_completions_header(&mut headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
        } else if provider == "opencode" || host == "opencode.ai" || host.ends_with(".opencode.ai")
        {
            insert_completions_header(&mut headers, "x-opencode-client", &attribution.name)?;
        }
    }

    for (name, value) in model_headers {
        headers.insert(name.clone(), value.clone());
    }

    // Pi sends a stable affinity key only when caching remains enabled. The
    // default format is OpenRouter's for that provider and OpenAI-compatible
    // affinity headers for other providers that explicitly enable it.
    if cache_retention != CacheRetention::None
        && let Some(session_id) = options.session_id.as_deref()
        && sends_session_affinity_headers(provider, base_url, compat)
    {
        let format = session_affinity_format(provider, base_url, compat);
        if format == "openrouter" {
            insert_completions_header(&mut headers, "x-session-id", session_id)?;
        } else {
            if format == "openai" {
                insert_completions_header(&mut headers, "session_id", session_id)?;
            }
            insert_completions_header(&mut headers, "x-client-request-id", session_id)?;
            insert_completions_header(&mut headers, "x-session-affinity", session_id)?;
        }
    }

    // Caller headers have final precedence and a null value removes a default,
    // including the generated authorization and identity headers.
    if let Some(overrides) = &options.headers {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid OpenAI Chat Completions header name {name:?}"))?;
            if let Some(value) = value {
                let value = HeaderValue::from_str(value).with_context(|| {
                    format!("invalid value for OpenAI Chat Completions header {name}")
                })?;
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
    }
    Ok(headers)
}

fn resolve_cache_retention(options: &ProviderRequestOptions) -> CacheRetention {
    if let Some(retention) = options.cache_retention {
        return retention;
    }
    let env_retention = options
        .env
        .as_ref()
        .and_then(|env| env.get("PI_CACHE_RETENTION"))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| {
            std::env::var("PI_CACHE_RETENTION")
                .ok()
                .filter(|value| !value.is_empty())
        });
    if env_retention.as_deref() == Some("long") {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

fn supports_long_cache_retention(provider: &str, base_url: &str, compat: Option<&Value>) -> bool {
    if let Some(value) = compat
        .and_then(|compat| compat.get("supportsLongCacheRetention"))
        .and_then(Value::as_bool)
    {
        return value;
    }
    let provider = provider.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_cloudflare_workers_ai =
        provider == "cloudflare-workers-ai" || base_url.contains("api.cloudflare.com");
    let is_cloudflare_ai_gateway =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    !(is_together
        || is_cloudflare_workers_ai
        || is_cloudflare_ai_gateway
        || is_nvidia
        || is_ant_ling)
}

fn sends_session_affinity_headers(provider: &str, base_url: &str, compat: Option<&Value>) -> bool {
    compat
        .and_then(|compat| compat.get("sendSessionAffinityHeaders"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| is_openrouter(provider, base_url))
}

fn session_affinity_format(provider: &str, base_url: &str, compat: Option<&Value>) -> String {
    compat
        .and_then(|compat| compat.get("sessionAffinityFormat"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if is_openrouter(provider, base_url) {
                "openrouter".to_owned()
            } else {
                "openai".to_owned()
            }
        })
}

fn is_openrouter(provider: &str, base_url: &str) -> bool {
    provider == "openrouter" || base_url.to_ascii_lowercase().contains("openrouter.ai")
}

fn clamp_prompt_cache_key(value: &str) -> String {
    value.chars().take(64).collect()
}

fn insert_completions_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid OpenAI Chat Completions header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for OpenAI Chat Completions header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn format_user_agent(identity: Option<&ClientIdentity>) -> String {
    match identity.and_then(|identity| identity.user_agent.as_ref()) {
        Some(UserAgentMode::Custom { custom }) => custom.clone(),
        Some(UserAgentMode::Standard(StandardUserAgent::Short)) => "vanora".to_owned(),
        Some(UserAgentMode::Standard(StandardUserAgent::Detailed)) | None => {
            let version = identity
                .and_then(|identity| identity.version.as_deref())
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            format!(
                "vanora/{version} ({}; rust; {})",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        }
    }
}

/// Apply Pi's transcript repair rules that fit the current text-only message contract.
fn transform_transcript(messages: &[Message]) -> Vec<Message> {
    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<String>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();

    for message in messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                ..
            } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    continue;
                }
                if !tool_calls.is_empty() {
                    pending_tool_calls = tool_calls.iter().map(|call| call.id.clone()).collect();
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                existing_tool_result_ids.insert(id.clone());
                result.push(message.clone());
            }
            Message::User(_) | Message::UserWithImages { .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                result.push(message.clone());
            }
        }
    }
    close_pending_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    result
}

fn close_pending_tool_calls(
    result: &mut Vec<Message>,
    pending_tool_calls: &mut Vec<String>,
    existing_tool_result_ids: &mut HashSet<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }
    for id in pending_tool_calls.drain(..) {
        if !existing_tool_result_ids.contains(&id) {
            result.push(Message::ToolResult {
                id,
                content: "No result provided".to_owned(),
                is_error: true,
            });
        }
    }
    existing_tool_result_ids.clear();
}

#[derive(Default)]
struct StreamedToolCall {
    index: Option<u64>,
    order: usize,
    id: String,
    name: String,
    arguments: String,
}

fn merge_tool_delta(calls: &mut Vec<StreamedToolCall>, delta: &Value) -> Result<()> {
    let delta_object = delta
        .as_object()
        .context("OpenAI Chat Completions tool call delta is not an object")?;
    let index = delta.get("index").and_then(Value::as_u64);
    let id = delta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(kind) = delta.get("type").and_then(Value::as_str)
        && kind != "function"
    {
        bail!("unsupported OpenAI Chat Completions tool type {kind:?}");
    }
    if delta_object.contains_key("custom") {
        bail!("custom OpenAI Chat Completions tools are not supported by the shared tool format");
    }

    let by_index = index.and_then(|index| calls.iter().position(|call| call.index == Some(index)));
    let by_id = id.and_then(|id| calls.iter().position(|call| call.id == id));
    if let (Some(by_index), Some(by_id)) = (by_index, by_id)
        && by_index != by_id
    {
        bail!("OpenAI Chat Completions tool call index and id refer to different calls");
    }
    let position = by_index
        .or(by_id)
        .or_else(|| (index.is_none() && id.is_none() && calls.len() == 1).then_some(0));
    let position = match position {
        Some(position) => position,
        None if index.is_none() && id.is_none() => {
            bail!("OpenAI Chat Completions tool call delta is missing its index and id")
        }
        None => {
            let order = calls.len();
            calls.push(StreamedToolCall {
                index,
                order,
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            order
        }
    };

    let call = &mut calls[position];
    if let Some(index) = index {
        call.index = Some(index);
    }
    if let Some(id) = id {
        if !call.id.is_empty() && call.id != id {
            bail!("OpenAI Chat Completions tool call id changed during streaming");
        }
        call.id = id.to_owned();
    }
    if let Some(function) = delta.get("function") {
        if let Some(name) = function.get("name").and_then(Value::as_str)
            && !name.is_empty()
        {
            // Per Chat Completions, the name is normally sent in one delta;
            // retaining the first non-empty value also tolerates providers
            // that repeat it on subsequent argument chunks.
            if call.name.is_empty() {
                call.name = name.to_owned();
            }
        }
        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
            call.arguments.push_str(arguments);
        }
    }
    Ok(())
}

fn finish_tool_call(call: StreamedToolCall) -> Result<ToolCall> {
    if call.id.is_empty() {
        bail!(
            "OpenAI Chat Completions tool call {} is missing its id",
            call.order
        );
    }
    if call.name.is_empty() {
        bail!(
            "OpenAI Chat Completions tool call {} is missing its function name",
            call.order
        );
    }
    let arguments = if call.arguments.is_empty() {
        "{}"
    } else {
        &call.arguments
    };
    let input = serde_json::from_str::<Value>(arguments).with_context(|| {
        format!(
            "parse OpenAI Chat Completions tool call {} arguments",
            call.order
        )
    })?;
    if !input.is_object() {
        bail!(
            "OpenAI Chat Completions tool call {} arguments must be a JSON object",
            call.order
        );
    }
    Ok(ToolCall {
        id: call.id,
        name: call.name,
        input,
    })
}

async fn check_completions_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .filter(|error| !error.is_null())
                .or_else(|| value.get("message").filter(|message| !message.is_null()))
                .map(provider_error_message)
        })
        .filter(|message| !message.is_empty())
        .unwrap_or(body);
    bail!("OpenAI Chat Completions request failed with HTTP {status}: {detail}")
}

fn provider_error_message(error: &Value) -> String {
    let mut message = if let Some(message) = error.as_str() {
        message.to_owned()
    } else if let Some(message) = error.get("message").and_then(Value::as_str) {
        let kind = error
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| error.get("code").and_then(Value::as_str));
        match kind {
            Some(kind) if !kind.is_empty() => format!("{message} ({kind})"),
            _ => message.to_owned(),
        }
    } else {
        error.to_string()
    };
    if let Some(raw) = error
        .get("metadata")
        .and_then(|metadata| metadata.get("raw"))
        .and_then(Value::as_str)
        && !message.contains(raw)
    {
        message.push('\n');
        message.push_str(raw);
    }
    message
}

fn parse_chat_usage(value: &Value) -> Option<ProviderUsage> {
    // Pi keeps a usage record whenever a provider sends a usage object, even
    // when an OpenAI-compatible endpoint omits individual token fields.
    let value = value.as_object()?;
    let prompt_tokens = value
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = value
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let details = value.get("prompt_tokens_details");
    let cache_read_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| value.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or_default();
    let cache_write_tokens = details
        .and_then(|details| details.get("cache_write_tokens").and_then(Value::as_u64))
        .unwrap_or_default();
    let input_tokens = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);
    Some(ProviderUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens: input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens),
    })
}
