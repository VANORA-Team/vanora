//! Google Vertex AI's native Gemini `streamGenerateContent` adapter.
//!
//! Vertex has a different endpoint and authentication scheme from the Gemini
//! Developer API. API keys use Vertex Express at the global endpoint; normal
//! Vertex requests use Application Default Credentials and a project/location
//! resource path.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};
use reqwest::{Client, Response, Url};
use serde_json::{Map, Value, json};

use crate::model::{Completion, Message, ToolCall, ToolSpec};

use super::{google_usage, stream_sse};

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
    pub model: String,
    pub api_key: String,
    pub base_url: Option<String>,
    pub project: Option<String>,
    pub location: Option<String>,
    adc: Option<AccessTokenCredentials>,
}

impl GoogleVertexProvider {
    pub(crate) fn new(
        client: Client,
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

        let adc = if api_key.is_none() {
            if project.is_none() {
                bail!(
                    "Vertex AI requires a project ID; set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or configure a project"
                );
            }
            if location.is_none() {
                bail!(
                    "Vertex AI requires a location; set GOOGLE_CLOUD_LOCATION or configure a location"
                );
            }
            Some(
                Builder::default()
                    .build_access_token_credentials()
                    .context("load Google Application Default Credentials")?,
            )
        } else {
            None
        };

        Ok(Self {
            client,
            model,
            api_key: api_key.unwrap_or_default(),
            base_url,
            project,
            location,
            adc,
        })
    }

    pub(crate) async fn complete<F>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let contents = google_contents(messages, &self.model)?;
        let mut body = Map::new();
        body.insert("contents".to_owned(), json!(contents));
        if !system.is_empty() {
            body.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": system}]}),
            );
        }
        if !tools.is_empty() {
            body.insert(
                "tools".to_owned(),
                json!([{
                    "functionDeclarations": tools.iter().map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "parametersJsonSchema": rewrite_const_as_enum(&tool.input_schema),
                        })
                    }).collect::<Vec<_>>()
                }]),
            );
        }

        // Pi disables automatic continuation in the SDK. A direct REST request
        // performs one stream request and therefore has no hidden continuation.
        let endpoint = self.stream_endpoint()?;
        let request = self
            .client
            .post(endpoint)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&Value::Object(body));
        let request = if self.api_key.is_empty() {
            let credentials = self
                .adc
                .as_ref()
                .context("Vertex ADC credentials were not initialized")?;
            let token = credentials
                .access_token()
                .await
                .context("obtain Google Application Default Credentials access token")?;
            request.bearer_auth(token.token)
        } else {
            request.header("x-goog-api-key", &self.api_key)
        };
        let response = request
            .send()
            .await
            .context("send Google Vertex AI request")?;
        let response = check_vertex_response(response).await?;

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut seen_ids = HashMap::<String, ()>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse Google Vertex AI stream event")?;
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
                return Ok(());
            };

            if let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    // The core completion record currently has no reasoning
                    // block or thought-signature field to preserve.
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                        if !fragment.is_empty() {
                            text.push_str(fragment);
                            on_text(fragment)?;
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
                        let input = function_call
                            .get("args")
                            .filter(|args| !args.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        calls.push(ToolCall {
                            id,
                            name: name.to_owned(),
                            input,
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
            Ok(())
        })
        .await?;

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
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
        })
    }

    fn stream_endpoint(&self) -> Result<Url> {
        let (mut url, include_project_location) = match self.base_url.as_deref() {
            Some(base_url) => (
                Url::parse(base_url).context("parse Vertex AI base URL")?,
                false,
            ),
            None if self.api_key.is_empty() => {
                self.project
                    .as_deref()
                    .context("Vertex AI requires a project ID")?;
                let location = self
                    .location
                    .as_deref()
                    .context("Vertex AI requires a location")?;
                (Url::parse(&vertex_host(location))?, true)
            }
            None => (Url::parse("https://aiplatform.googleapis.com")?, false),
        };

        let has_version = url
            .path_segments()
            .is_some_and(|segments| segments.into_iter().any(is_api_version));
        {
            let method = format!("{}:streamGenerateContent", self.model);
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
                    .push(self.project.as_deref().expect("validated project"))
                    .push("locations")
                    .push(self.location.as_deref().expect("validated location"));
            }
            segments
                .push("publishers")
                .push("google")
                .push("models")
                .push(&method);
        }
        url.query_pairs_mut().append_pair("alt", "sse");
        Ok(url)
    }
}

async fn check_vertex_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read Google Vertex AI error response")?;
    match serde_json::from_str::<Value>(&body) {
        Ok(error) => bail!(
            "Google Vertex AI returned HTTP {status}: {}",
            google_vertex_error_message(&error)
        ),
        Err(_) => bail!("Google Vertex AI returned HTTP {status}: {body}"),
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
    let mut usage = google_usage(value)?;
    let thought_tokens = value
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    usage.output_tokens = usage.output_tokens.saturating_add(thought_tokens);
    if value
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .is_none()
    {
        usage.total_tokens = usage.total_tokens.saturating_add(thought_tokens);
    }
    Some(usage)
}

fn resolve_api_key(explicit: &str) -> Option<String> {
    valid_api_key(explicit)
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
fn google_contents(messages: &[Message], model: &str) -> Result<Vec<Value>> {
    let mut contents = Vec::new();
    let mut tool_names = HashMap::<String, String>::new();
    let include_tool_ids = requires_tool_call_id(model);
    let mut normalized_ids = HashMap::<String, String>::new();

    for message in messages {
        match message {
            Message::User(content) => {
                contents.push(json!({"role": "user", "parts": [{"text": content}]}));
            }
            Message::UserWithImages { text, images } => {
                let mut parts = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                parts.extend(images.iter().map(|image| {
                    json!({
                        "inlineData": {
                            "mimeType": image.mime_type,
                            "data": image.data
                        }
                    })
                }));
                contents.push(json!({"role": "user", "parts": parts}));
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                let mut parts = Vec::new();
                if !text.is_empty() {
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
                    let mut function_call = json!({"name": call.name, "args": call.input});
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
                    "response": if *is_error { json!({"error": content}) } else { json!({"output": content}) },
                });
                if include_tool_ids {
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
        }
    }
    Ok(contents)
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
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn fresh_tool_call_id(name: &str) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let sequence = TOOL_CALL_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!(
        "{}_{}_{}",
        normalize_tool_call_id(name),
        timestamp,
        sequence
    )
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
