//! Azure OpenAI Responses API streaming adapter.
//!
//! Azure's Responses API has Azure-specific routing and authentication. It
//! uses `/openai/v1/responses`, sends the deployment name in the request's
//! `model` field, supplies `api-version` as a query parameter, and authenticates
//! with `api-key`; it is not the standard OpenAI `/v1/responses` endpoint.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::model::{Completion, Message, ToolCall, ToolSpec};

use super::{check_response, openai_responses_usage, stream_sse};

/// Azure OpenAI Responses API client.
///
/// `base_url` can be an Azure resource root or an already configured Azure
/// `/openai/v1` base URL. `deployment_name` is the Azure deployment to put in
/// the Responses request body; it may differ from the catalog model ID.
pub(crate) struct AzureOpenAiResponsesProvider {
    pub client: Client,
    pub model: String,
    pub deployment_name: String,
    pub base_url: String,
    pub api_version: String,
    pub api_key: String,
}

impl AzureOpenAiResponsesProvider {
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
        let mut input = vec![json!({"role": "system", "content": system})];
        for message in messages {
            match message {
                Message::User(content) => input.push(json!({"role": "user", "content": content})),
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    if !text.is_empty() {
                        input.push(json!({"role": "assistant", "content": text}));
                    }
                    for call in tool_calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": call.input.to_string()
                        }));
                    }
                }
                Message::ToolResult { id, content, .. } => input.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": content
                })),
            }
        }

        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": false
                })
            })
            .collect::<Vec<_>>();

        let deployment = if self.deployment_name.trim().is_empty() {
            &self.model
        } else {
            &self.deployment_name
        };
        let api_version = if self.api_version.trim().is_empty() {
            "v1"
        } else {
            &self.api_version
        };
        let endpoint = responses_endpoint(&self.base_url, api_version)?;
        let mut request_body = json!({
            "model": deployment,
            "input": input,
            "stream": true,
            "store": false
        });
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }

        let response = self
            .client
            .post(endpoint)
            // Azure OpenAI API keys use the `api-key` header. Sending a bearer
            // token here would silently turn this into the wrong auth scheme.
            .header("api-key", &self.api_key)
            .json(&request_body)
            .send()
            .await
            .context("send Azure OpenAI Responses request")?;
        let response = check_response(response).await?;

        let mut text = String::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut saw_terminal_response = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse Azure OpenAI Responses stream event")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("response.output_text.delta") | Some("response.refusal.delta") => {
                    if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                        text.push_str(delta);
                        on_text(delta)?;
                    }
                }
                Some("response.output_item.done") => {
                    let index = payload
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .context("Azure Responses output item is missing its index")?
                        as usize;
                    if let Some(item) = payload.get("item").filter(|item| {
                        item.get("type").and_then(Value::as_str) == Some("function_call")
                    }) {
                        calls.insert(index, response_tool_call(item)?);
                    }
                }
                Some("response.completed") | Some("response.incomplete") => {
                    let response = payload
                        .get("response")
                        .context("Azure Responses terminal event is missing its response")?;
                    let status = response.get("status").and_then(Value::as_str);
                    let incomplete_reason = response
                        .get("incomplete_details")
                        .and_then(|details| details.get("reason"))
                        .and_then(Value::as_str);
                    match status {
                        Some("completed") => {}
                        Some("incomplete") if incomplete_reason == Some("max_output_tokens") => {}
                        Some(other) => bail!(
                            "Azure OpenAI Responses ended with status {other:?}{}",
                            incomplete_reason
                                .map(|reason| format!(" ({reason})"))
                                .unwrap_or_default()
                        ),
                        None if payload.get("type").and_then(Value::as_str)
                            == Some("response.incomplete")
                            && incomplete_reason == Some("max_output_tokens") =>
                        {
                            // Some compatible Azure gateways omit response.status
                            // while still emitting the documented incomplete event.
                        }
                        None => bail!("Azure Responses terminal event is missing response.status"),
                    }
                    if let Some(output) = response.get("output").and_then(Value::as_array) {
                        for (index, item) in output.iter().enumerate() {
                            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                calls.insert(index, response_tool_call(item)?);
                            }
                        }
                    }
                    usage = response.get("usage").and_then(openai_responses_usage);
                    stop_reason = Some(if calls.is_empty() {
                        response
                            .get("incomplete_details")
                            .and_then(|details| details.get("reason"))
                            .and_then(Value::as_str)
                            .unwrap_or("stop")
                            .to_owned()
                    } else {
                        "tool_use".to_owned()
                    });
                    response_id = response
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    saw_terminal_response = true;
                }
                Some("response.failed") => {
                    let response = payload.get("response").unwrap_or(&payload);
                    if let Some(error) = response.get("error") {
                        let code = error
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("no message");
                        bail!("Azure OpenAI Responses stream failed ({code}): {message}");
                    }
                    if let Some(reason) = response
                        .get("incomplete_details")
                        .and_then(|details| details.get("reason"))
                        .and_then(Value::as_str)
                    {
                        bail!("Azure OpenAI Responses stream failed (incomplete: {reason})");
                    }
                    bail!("Azure OpenAI Responses stream failed (no error details in response)");
                }
                Some("error") => {
                    let code = payload
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let message = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message");
                    bail!("Azure OpenAI Responses stream error ({code}): {message}");
                }
                _ => {}
            }
            Ok(())
        })
        .await?;

        if !saw_terminal_response {
            bail!("Azure OpenAI Responses stream ended before a terminal response event");
        }
        Ok(Completion {
            text,
            tool_calls: calls.into_values().collect(),
            usage,
            stop_reason,
            response_id,
        })
    }
}

/// Resolve the Azure Responses endpoint and retain Azure's `api-version` query.
///
/// For Azure host roots, mirror Pi's URL normalization to `/openai/v1`. Custom
/// proxy paths and their query parameters are retained. The Azure SDK sends the
/// deployment name in the request body for Responses, rather than inserting it
/// into this endpoint path.
fn responses_endpoint(base_url: &str, api_version: &str) -> Result<Url> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let mut url = Url::parse(trimmed)
        .with_context(|| format!("invalid Azure OpenAI base URL: {base_url}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Azure OpenAI base URL must use http or https");
    }

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let azure_host = host.ends_with(".openai.azure.com")
        || host.ends_with(".cognitiveservices.azure.com")
        || host.ends_with(".ai.azure.com");
    let path = url.path().trim_end_matches('/');
    if azure_host
        && (path.is_empty() || path == "/" || path == "/openai" || path == "/openai/v1/responses")
    {
        url.set_path("/openai/v1");
        // Pi strips query parameters when normalizing Azure resource URLs.
        url.set_query(None);
    }

    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Azure OpenAI base URL cannot be a base"))?
        .pop_if_empty()
        .push("responses");

    let mut query = url
        .query_pairs()
        .filter(|(key, _)| key.as_ref() != "api-version")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    query.push(("api-version".to_owned(), api_version.to_owned()));
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(query);
    Ok(url)
}

fn response_tool_call(item: &Value) -> Result<ToolCall> {
    let id = item
        .get("call_id")
        .and_then(Value::as_str)
        .context("Azure Responses function call is missing call_id")?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .context("Azure Responses function call is missing name")?;
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .context("Azure Responses function call is missing arguments")?;
    let input = serde_json::from_str(arguments).context("parse Azure Responses tool arguments")?;
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    })
}
