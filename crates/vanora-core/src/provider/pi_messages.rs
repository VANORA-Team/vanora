//! Native Pi Messages streaming adapter, used by Radius and compatible gateways.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};

use crate::{
    AssistantStreamEvent, CacheRetention, ClientIdentity, ConstrainedSampling, ProviderCallContext,
    ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions,
    ProviderResponse, ProviderUsage, ProviderUsageCost, StandardUserAgent, StrictSampling,
    UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessage, PiAssistantMessageDiagnostic,
        PiDiagnosticErrorInfo, PiMessage, PiStopReason, PiTextContent, PiThinkingContent,
        PiToolCall, ToolCall, ToolSpec, normalize_tool_call_arguments, parse_tool_call_arguments,
    },
    provider::SecretString,
};

pub(crate) struct PiMessagesProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub model_headers: HeaderMap,
}

impl PiMessagesProvider {
    pub(crate) async fn complete_with_stream_events<F, E>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        request_options: &ProviderRequestOptions,
        on_text: &mut F,
        on_stream_event: &mut E,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
        E: FnMut(AssistantStreamEvent) -> Result<()>,
    {
        let api_key = request_options
            .api_key
            .as_ref()
            .map(SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key provided for provider \"{}\"", self.provider);
        }

        let context = pi_context(
            messages,
            system,
            tools,
            &self.provider,
            &self.model,
            request_options.mid_convo.as_deref(),
        )?;
        let mut endpoint_url =
            reqwest::Url::parse(&format!("{}/messages", self.base_url.trim_end_matches('/')))
                .context("invalid Pi Messages endpoint URL")?;
        if request_options.debug == Some(true) {
            let mut query_pairs = Vec::new();
            let mut debug_set = false;
            for (name, value) in endpoint_url.query_pairs() {
                let name = name.into_owned();
                let value = value.into_owned();
                if name == "debug" {
                    if !debug_set {
                        query_pairs.push((name, "1".to_owned()));
                        debug_set = true;
                    }
                } else {
                    query_pairs.push((name, value));
                }
            }
            if !debug_set {
                query_pairs.push(("debug".to_owned(), "1".to_owned()));
            }
            endpoint_url.set_query(None);
            let mut query = endpoint_url.query_pairs_mut();
            for (name, value) in query_pairs {
                query.append_pair(&name, &value);
            }
        }
        // Fetch never sends URL fragments, including through an injected transport.
        endpoint_url.set_fragment(None);
        let endpoint = endpoint_url.to_string();
        let mut backend_options = serde_json::Map::new();
        if let Some(temperature) = request_options.temperature {
            backend_options.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(max_tokens) = request_options.max_tokens {
            backend_options.insert("maxTokens".to_owned(), json!(max_tokens));
        }
        if let Some(reasoning) = request_options.reasoning {
            backend_options.insert("reasoning".to_owned(), json!(reasoning));
        }
        let cache_retention = request_options.cache_retention.or_else(|| {
            let configured = request_options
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
            (configured.as_deref() == Some("long")).then_some(CacheRetention::Long)
        });
        if let Some(cache_retention) = cache_retention {
            backend_options.insert("cacheRetention".to_owned(), json!(cache_retention));
        }
        if let Some(session_id) = &request_options.session_id {
            backend_options.insert("sessionId".to_owned(), json!(session_id));
        }
        if let Some(tool_choice) = &request_options.tool_choice {
            let value = match tool_choice {
                super::ToolChoice::Auto => json!("auto"),
                super::ToolChoice::None => json!("none"),
                super::ToolChoice::Any | super::ToolChoice::Required => json!("required"),
                super::ToolChoice::Function { name } => {
                    json!({"type": "function", "function": {"name": name}})
                }
            };
            backend_options.insert("toolChoice".to_owned(), value);
        }
        let mut request_body = json!({
            "model": self.model,
            "context": context,
            "options": backend_options
        });
        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "pi-messages".to_owned(),
            model: self.model.clone(),
        };
        super::request::apply_on_payload_hook(
            request_options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;
        let headers = pi_messages_headers(
            &self.provider,
            &self.base_url,
            &self.model_headers,
            request_options.identity.as_ref(),
            request_options.headers.as_ref(),
            api_key,
        )?;
        let body = serde_json::to_vec(&request_body).context("encode Pi Messages request")?;
        let mut response = if let Some(transport) = request_options.http_transport.as_ref() {
            let mut wire_headers = BTreeMap::new();
            for (name, value) in &headers {
                wire_headers.insert(
                    name.as_str().to_owned(),
                    value
                        .to_str()
                        .with_context(|| format!("invalid Pi Messages header value for {name}"))?
                        .to_owned(),
                );
            }
            let started_at = tokio::time::Instant::now();
            let deadline = request_options
                .timeout_ms
                .map(Duration::from_millis)
                .and_then(|timeout| started_at.checked_add(timeout));
            let send = transport.send(ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: endpoint.clone(),
                headers: wire_headers,
                body: Some(body),
                timeout_ms: request_options.timeout_ms,
            });
            let send = async {
                if let Some(deadline) = deadline {
                    tokio::time::timeout_at(deadline, send)
                        .await
                        .context("Pi Messages request timed out")?
                } else {
                    send.await
                }
            };
            let response = if let Some(signal) = request_options.signal.as_ref() {
                tokio::select! {
                    biased;
                    response = send => response?,
                    _ = signal.cancelled() => bail!("Pi Messages request was cancelled"),
                }
            } else {
                send.await?
            };
            PiMessagesResponse::Injected { response, deadline }
        } else {
            let mut request = self.client.post(&endpoint).headers(headers).body(body);
            if let Some(timeout_ms) = request_options.timeout_ms {
                request = request.timeout(Duration::from_millis(timeout_ms));
            }
            let send = request.send();
            let response = if let Some(signal) = request_options.signal.as_ref() {
                tokio::select! {
                    biased;
                    response = send => response.context("send Pi Messages request")?,
                    _ = signal.cancelled() => bail!("Pi Messages request was cancelled"),
                }
            } else {
                send.await.context("send Pi Messages request")?
            };
            PiMessagesResponse::Reqwest(response)
        };
        let response_metadata = response.metadata();
        if let Some(hook) = request_options.on_response.as_ref() {
            hook(&response_metadata, &call_context).await?;
        }
        if !(200..300).contains(&response_metadata.status) {
            let body = response
                .read_all_body(request_options.signal.as_ref())
                .await?;
            return Ok(pi_messages_http_error(
                &self.provider,
                &self.model,
                &endpoint,
                &response_metadata,
                &body,
            ));
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text_blocks = BTreeMap::<usize, String>::new();
        let mut tool_calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_tools = BTreeMap::<usize, PartialToolCall>::new();
        let mut rich_content = BTreeMap::<usize, PiAssistantContent>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut error_message = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut provider_thinking_level = None;
        let mut diagnostics = Vec::new();
        let mut content_indices = ContentIndexTracker::default();
        let mut event_stream = PiMessagesSseReader::new(response);
        while let Some(raw) = event_stream
            .next_event(request_options.signal.as_ref())
            .await?
        {
            if raw == "[DONE]" {
                continue;
            }
            let event: Value = serde_json::from_str(&raw).context("parse Pi Messages event")?;
            if let Some(hook) = request_options.on_provider_stream_event.as_ref() {
                hook(&event, &call_context).await?;
            }
            let kind = event
                .get("type")
                .and_then(Value::as_str)
                .context("Pi Messages event is missing type")?;
            if event.get("contentIndex").is_some() {
                let index = event_index(&event)?;
                content_indices.validate(index, kind.ends_with("_start"))?;
            }
            match kind {
                "start" => {}
                "text_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::Text)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.remove(&index);
                    text_blocks.insert(index, String::new());
                    rich_content.insert(
                        index,
                        PiAssistantContent::Text(PiTextContent {
                            text: String::new(),
                            text_signature: None,
                        }),
                    );
                    on_stream_event(AssistantStreamEvent::TextStart {
                        content_index: index,
                    })?;
                }
                "text_delta" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Text)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages text delta is missing delta")?;
                    text_blocks
                        .get_mut(&index)
                        .context("Pi Messages text delta arrived before its start")?
                        .push_str(delta);
                    let Some(PiAssistantContent::Text(block)) = rich_content.get_mut(&index) else {
                        bail!("Pi Messages text delta targets a non-text content block");
                    };
                    block.text.push_str(delta);
                    if !delta.is_empty() {
                        on_text(delta)?;
                    }
                    on_stream_event(AssistantStreamEvent::TextDelta {
                        content_index: index,
                        delta: delta.to_owned(),
                    })?;
                }
                "text_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Text)?;
                    let text = event
                        .get("content")
                        .and_then(Value::as_str)
                        .context("Pi Messages text end is missing content")?;
                    *text_blocks
                        .get_mut(&index)
                        .context("Pi Messages text end arrived before its start")? =
                        text.to_owned();
                    let Some(PiAssistantContent::Text(block)) = rich_content.get_mut(&index) else {
                        bail!("Pi Messages text end targets a non-text content block");
                    };
                    block.text = text.to_owned();
                    block.text_signature = event
                        .get("contentSignature")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    on_stream_event(AssistantStreamEvent::TextEnd {
                        content_index: index,
                        content: block.text.clone(),
                    })?;
                }
                "thinking_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::Thinking)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.remove(&index);
                    rich_content.insert(
                        index,
                        PiAssistantContent::Thinking(PiThinkingContent {
                            thinking: String::new(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                    );
                    on_stream_event(AssistantStreamEvent::ThinkingStart {
                        content_index: index,
                    })?;
                }
                "thinking_delta" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Thinking)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages thinking delta is missing delta")?;
                    let Some(PiAssistantContent::Thinking(block)) = rich_content.get_mut(&index)
                    else {
                        bail!("Pi Messages thinking delta targets a non-thinking content block");
                    };
                    block.thinking.push_str(delta);
                    on_stream_event(AssistantStreamEvent::ThinkingDelta {
                        content_index: index,
                        delta: delta.to_owned(),
                    })?;
                }
                "thinking_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Thinking)?;
                    let value = event
                        .get("content")
                        .and_then(Value::as_str)
                        .context("Pi Messages thinking end is missing content")?;
                    let Some(PiAssistantContent::Thinking(block)) = rich_content.get_mut(&index)
                    else {
                        bail!("Pi Messages thinking end targets a non-thinking content block");
                    };
                    block.thinking = value.to_owned();
                    block.thinking_signature = event
                        .get("contentSignature")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    block.redacted = event.get("redacted").and_then(Value::as_bool);
                    on_stream_event(AssistantStreamEvent::ThinkingEnd {
                        content_index: index,
                        content: block.thinking.clone(),
                    })?;
                }
                "toolcall_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::ToolCall)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.insert(index, PartialToolCall::from_start(&event)?);
                    let partial = partial_tools
                        .get(&index)
                        .context("Pi Messages tool-call start was not retained")?;
                    rich_content.insert(
                        index,
                        PiAssistantContent::ToolCall(PiToolCall {
                            id: partial.id.clone(),
                            name: partial.name.clone(),
                            arguments: serde_json::Map::new(),
                            thought_signature: None,
                            namespace: None,
                            arguments_error: None,
                        }),
                    );
                    on_stream_event(AssistantStreamEvent::ToolCallStart {
                        content_index: index,
                        id: partial.id.clone(),
                        name: partial.name.clone(),
                        arguments: partial.arguments.clone(),
                    })?;
                }
                "toolcall_delta" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::ToolCall)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages tool-call delta is missing delta")?;
                    partial_tools
                        .get_mut(&index)
                        .context("Pi Messages tool-call delta arrived before its start")?
                        .arguments
                        .push_str(delta);
                    on_stream_event(AssistantStreamEvent::ToolCallDelta {
                        content_index: index,
                        delta: delta.to_owned(),
                    })?;
                }
                "toolcall_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::ToolCall)?;
                    let call = event
                        .get("toolCall")
                        .context("Pi Messages tool-call end is missing toolCall")?;
                    let partial = partial_tools
                        .get(&index)
                        .context("Pi Messages tool-call end arrived before its start")?;
                    let parsed = parse_tool_call(call, Some(partial))?;
                    on_stream_event(AssistantStreamEvent::ToolCallEnd {
                        content_index: index,
                        id: parsed.id.clone(),
                        name: parsed.name.clone(),
                        arguments: parsed.input.clone(),
                        arguments_error: parsed.arguments_error.clone(),
                    })?;
                    tool_calls.insert(index, parsed.clone());
                    rich_content.insert(
                        index,
                        PiAssistantContent::ToolCall(PiToolCall {
                            id: parsed.id,
                            name: parsed.name,
                            arguments: parsed.input.as_object().cloned().unwrap_or_default(),
                            thought_signature: call
                                .get("thoughtSignature")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            namespace: call
                                .get("namespace")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            arguments_error: parsed.arguments_error,
                        }),
                    );
                    partial_tools.remove(&index);
                }
                "done" => {
                    let reason = event.get("reason").and_then(Value::as_str);
                    match reason {
                        Some("stop" | "length" | "toolUse") => {}
                        Some(other) => {
                            bail!("Pi Messages completed with unsupported reason {other:?}")
                        }
                        None => bail!("Pi Messages done event is missing its reason"),
                    }
                    stop_reason = reason.map(str::to_owned);
                    response_id = event
                        .get("responseId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    response_model = event
                        .get("responseModel")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    provider_thinking_level = event
                        .get("providerThinkingLevel")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(details) = event.get("rewrite").and_then(Value::as_object) {
                        diagnostics.push(PiAssistantMessageDiagnostic {
                            r#type: "pi_messages_rewrite".to_owned(),
                            timestamp: unix_time_ms(),
                            error: None,
                            details: Some(details.clone()),
                        });
                    }
                    usage = event.get("usage").and_then(pi_usage);
                    finish_partial_tool_calls(
                        &mut partial_tools,
                        &mut tool_calls,
                        &mut rich_content,
                    );
                    terminal = true;
                }
                "error" => {
                    let reason = event
                        .get("reason")
                        .and_then(Value::as_str)
                        .filter(|reason| matches!(*reason, "error" | "aborted"))
                        .unwrap_or("error");
                    stop_reason = Some(reason.to_owned());
                    error_message = event
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    response_id = event
                        .get("responseId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    response_model = event
                        .get("responseModel")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    provider_thinking_level = event
                        .get("providerThinkingLevel")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(details) = event.get("rewrite").and_then(Value::as_object) {
                        diagnostics.push(PiAssistantMessageDiagnostic {
                            r#type: "pi_messages_rewrite".to_owned(),
                            timestamp: unix_time_ms(),
                            error: None,
                            details: Some(details.clone()),
                        });
                    }
                    usage = event.get("usage").and_then(pi_usage);
                    finish_partial_tool_calls(
                        &mut partial_tools,
                        &mut tool_calls,
                        &mut rich_content,
                    );
                    terminal = true;
                }
                // Pi's TypeScript adapter forwards unrecognized event variants;
                // this completion adapter ignores metadata it cannot represent.
                _ => {}
            }
            if terminal {
                break;
            }
        }

        if !terminal {
            bail!("Pi Messages stream ended without a done event");
        }
        let text = text_blocks.into_values().collect::<String>();
        Ok(Completion {
            text,
            tool_calls: tool_calls.into_values().collect(),
            usage,
            cost_multiplier: None,
            stop_reason,
            response_id,
            error_message,
            content: rich_content.into_values().collect(),
            response_model,
            provider_thinking_level,
            diagnostics,
            ..Completion::default()
        })
    }
}

fn pi_messages_http_error(
    provider: &str,
    model: &str,
    endpoint: &str,
    response: &ProviderResponse,
    body: &str,
) -> Completion {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(body);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str);
    let status_text = response
        .status_text
        .as_deref()
        .or_else(|| {
            reqwest::StatusCode::from_u16(response.status)
                .ok()
                .and_then(|status| status.canonical_reason())
        })
        .unwrap_or_default();
    let code_suffix = code
        .filter(|code| !code.is_empty())
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    let error_message = format!("{} {status_text}: {message}{code_suffix}", response.status);

    let mut diagnostic_details = json!({
        "version": 1,
        "provider": provider,
        "model": model,
        "url": endpoint,
        "status": response.status,
        "statusText": status_text,
        "timestampMs": unix_time_ms()
    });
    if let Some(error) = error {
        diagnostic_details["error"] = Value::Object(error.clone());
    } else {
        diagnostic_details["body"] = json!(truncate_pi_messages_diagnostic_body(body));
    }

    let diagnostic = PiAssistantMessageDiagnostic {
        r#type: "pi_messages_response_failure".to_owned(),
        timestamp: unix_time_ms(),
        error: Some(PiDiagnosticErrorInfo {
            name: Some("PiMessagesResponseError".to_owned()),
            message: error_message.clone(),
            stack: None,
            code: code.map(|code| Value::String(code.to_owned())),
        }),
        details: diagnostic_details.as_object().cloned(),
    };

    Completion {
        usage: Some(ProviderUsage {
            cost: Some(ProviderUsageCost::default()),
            ..ProviderUsage::default()
        }),
        stop_reason: Some("error".to_owned()),
        error_message: Some(error_message),
        diagnostics: vec![diagnostic],
        ..Completion::default()
    }
}

fn truncate_pi_messages_diagnostic_body(body: &str) -> String {
    let mut units = body.encode_utf16();
    let prefix = units.by_ref().take(8192).collect::<Vec<_>>();
    if units.next().is_none() {
        body.to_owned()
    } else {
        let mut truncated = String::from_utf16_lossy(&prefix);
        truncated.push('…');
        truncated
    }
}

/// Pi finalizes any still-open tool call when it receives a terminal event,
/// including an error event. Preserve the best-effort parsed arguments and the
/// raw-argument error in the completion's ordered content.
fn finish_partial_tool_calls(
    partial_tools: &mut BTreeMap<usize, PartialToolCall>,
    tool_calls: &mut BTreeMap<usize, ToolCall>,
    rich_content: &mut BTreeMap<usize, PiAssistantContent>,
) {
    for (index, partial) in std::mem::take(partial_tools) {
        let (input, arguments_error) = parse_tool_call_arguments(&partial.arguments);
        let arguments = input.as_object().cloned().unwrap_or_default();
        let id = partial.id;
        let name = partial.name;
        tool_calls.insert(
            index,
            ToolCall {
                id: id.clone(),
                name: name.clone(),
                input,
                arguments_error: arguments_error.clone(),
            },
        );
        rich_content.insert(
            index,
            PiAssistantContent::ToolCall(PiToolCall {
                id,
                name,
                arguments,
                thought_signature: None,
                namespace: None,
                arguments_error,
            }),
        );
    }
}

enum PiMessagesResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: Option<tokio::time::Instant>,
    },
}

impl PiMessagesResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Injected { response, .. } => response.metadata.clone(),
            Self::Reqwest(response) => {
                let mut headers: BTreeMap<String, String> = BTreeMap::new();
                for (name, value) in response.headers() {
                    let Ok(value) = value.to_str() else {
                        continue;
                    };
                    let name = name.as_str().to_owned();
                    if let Some(existing) = headers.get_mut(&name) {
                        existing.push_str(", ");
                        existing.push_str(value);
                    } else {
                        headers.insert(name, value.to_owned());
                    }
                }
                ProviderResponse {
                    status: response.status().as_u16(),
                    status_text: response.status().canonical_reason().map(str::to_owned),
                    headers,
                }
            }
        }
    }

    async fn next_chunk(
        &mut self,
        signal: Option<&crate::CancellationToken>,
    ) -> Result<Option<Vec<u8>>> {
        let next = async {
            match self {
                Self::Reqwest(response) => response
                    .chunk()
                    .await
                    .context("read Pi Messages stream")
                    .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
                Self::Injected { response, deadline } => {
                    let next = response.body.next_chunk();
                    let chunk = if let Some(deadline) = deadline {
                        tokio::time::timeout_at(*deadline, next)
                            .await
                            .context("Pi Messages request timed out")?
                    } else {
                        next.await
                    };
                    chunk.transpose().context("read Pi Messages stream")
                }
            }
        };
        if let Some(signal) = signal {
            tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Pi Messages request was cancelled"),
                chunk = next => chunk,
            }
        } else {
            next.await
        }
    }

    async fn read_all_body(&mut self, signal: Option<&crate::CancellationToken>) -> Result<String> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk(signal).await? {
            body.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&body);
        Ok(body.strip_prefix('\u{feff}').unwrap_or(&body).to_owned())
    }
}

struct PiMessagesSseReader {
    response: PiMessagesResponse,
    buffer: Vec<u8>,
    finished: bool,
    first_frame: bool,
}

impl PiMessagesSseReader {
    fn new(response: PiMessagesResponse) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            finished: false,
            first_frame: true,
        }
    }

    fn parse_frame(&mut self, frame: &str) -> Option<String> {
        let frame = if self.first_frame {
            self.first_frame = false;
            frame.strip_prefix('\u{feff}').unwrap_or(frame)
        } else {
            frame
        };
        sse_frame_data(frame)
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::CancellationToken>,
    ) -> Result<Option<String>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            if let Some((frame_end, delimiter_len)) = find_sse_frame_end(&self.buffer) {
                let frame = self.buffer.drain(..frame_end).collect::<Vec<_>>();
                self.buffer.drain(..delimiter_len);
                if let Some(data) = self.parse_frame(&String::from_utf8_lossy(&frame)) {
                    return Ok(Some(data));
                }
                continue;
            }
            match self.response.next_chunk(signal).await? {
                Some(chunk) => self.buffer.extend_from_slice(&chunk),
                None => {
                    self.finished = true;
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    let frame = String::from_utf8_lossy(&self.buffer).into_owned();
                    self.buffer.clear();
                    return Ok(self.parse_frame(&frame));
                }
            }
        }
    }
}

fn find_sse_frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    for index in 0..buffer.len() {
        let Some(first_line_ending_len) = sse_line_ending_len(buffer, index) else {
            continue;
        };
        let next_line_ending = index + first_line_ending_len;
        if let Some(second_line_ending_len) = sse_line_ending_len(buffer, next_line_ending) {
            return Some((index, first_line_ending_len + second_line_ending_len));
        }
    }
    None
}

fn sse_line_ending_len(buffer: &[u8], index: usize) -> Option<usize> {
    match buffer.get(index..) {
        Some([b'\n', ..]) => Some(1),
        Some([b'\r', b'\n', ..]) => Some(2),
        _ => None,
    }
}

fn sse_frame_data(frame: &str) -> Option<String> {
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))?
        .trim_matches(is_ecmascript_whitespace);
    (!data.is_empty()).then(|| data.to_owned())
}

/// Pi parses pi-messages SSE data and JSON argument strings with JavaScript trim semantics.
fn is_ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentKind {
    Text,
    Thinking,
    ToolCall,
}

#[derive(Default)]
struct ContentIndexTracker {
    kinds: Vec<ContentKind>,
}

impl ContentIndexTracker {
    fn validate(&self, index: usize, allow_append: bool) -> Result<()> {
        if (allow_append && index <= self.kinds.len())
            || (!allow_append && index < self.kinds.len())
        {
            Ok(())
        } else {
            bail!("Invalid contentIndex {index} in Pi Messages event");
        }
    }

    fn start(&mut self, index: usize, kind: ContentKind) -> Result<()> {
        self.validate(index, true)?;
        if index == self.kinds.len() {
            self.kinds.push(kind);
        } else {
            // Pi's event converter allows a *_start event to replace an existing
            // content slot (contentIndex <= current content length).
            self.kinds[index] = kind;
        }
        Ok(())
    }

    fn require(&self, index: usize, kind: ContentKind) -> Result<()> {
        match self.kinds.get(index) {
            Some(actual) if *actual == kind => Ok(()),
            Some(actual) => bail!(
                "Pi Messages {kind:?} event at contentIndex {index} targets a {actual:?} block"
            ),
            None => bail!("Pi Messages {kind:?} event arrived before its start"),
        }
    }
}

fn pi_context(
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
    provider: &str,
    model: &str,
    updates: Option<&[super::request::MidConvoUpdate]>,
) -> Result<Value> {
    let tool_definitions = tools.iter().map(pi_tool_definition).collect::<Vec<_>>();
    let mut transcript = Vec::new();
    if !system.is_empty() || !tool_definitions.is_empty() {
        let mut initial_system = json!({
            "role": "system",
            "content": system,
            "timestamp": 0
        });
        if !tool_definitions.is_empty() {
            initial_system["toolsAdded"] = json!(tool_definitions);
        }
        transcript.push(initial_system);
    }
    let mut tool_names = BTreeMap::<String, String>::new();
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut existing_tool_result_ids = BTreeSet::<String>::new();

    for message in messages {
        match message {
            Message::Developer { text, timestamp } => {
                close_pending_tool_calls(
                    &mut transcript,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                transcript.push(json!({
                    "role": "user",
                    "content": crate::model::developer_turn_text(text),
                    "timestamp": timestamp
                }));
            }
            Message::User(content) => {
                close_pending_tool_calls(
                    &mut transcript,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                transcript.push(json!({
                    "role": "user",
                    "content": content,
                    "timestamp": 0
                }));
            }
            Message::UserAt { text, timestamp } => {
                close_pending_tool_calls(
                    &mut transcript,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                transcript.push(json!({
                    "role": "user",
                    "content": text,
                    "timestamp": timestamp
                }));
            }
            Message::UserWithImages {
                text,
                images,
                timestamp,
            } => {
                close_pending_tool_calls(
                    &mut transcript,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                let content = if images.is_empty() {
                    json!(text)
                } else {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    for image in images {
                        content.push(json!({
                            "type": "image",
                            "data": image.data,
                            "mimeType": image.mime_type
                        }));
                    }
                    json!(content)
                };
                transcript.push(json!({
                    "role": "user",
                    "content": content,
                    "timestamp": timestamp
                }));
            }
            Message::Assistant {
                text,
                tool_calls,
                usage,
                stop_reason,
                response_id,
                replay,
            } => {
                close_pending_tool_calls(
                    &mut transcript,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );

                let (assistant, assistant_stop_reason, calls) = match replay {
                    Some(replay) => {
                        let assistant = replay_message_value(replay, provider, model)?;
                        let calls = replay_tool_calls(replay);
                        (assistant, stop_reason_value(replay.stop_reason), calls)
                    }
                    None => {
                        let assistant = legacy_assistant_value(
                            text,
                            tool_calls,
                            usage.as_ref(),
                            stop_reason.as_deref(),
                            response_id.as_deref(),
                            provider,
                            model,
                        );
                        let calls = tool_calls
                            .iter()
                            .map(|call| (call.id.clone(), call.name.clone()))
                            .collect();
                        (
                            assistant,
                            stop_reason
                                .as_deref()
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    if tool_calls.is_empty() {
                                        "stop".to_owned()
                                    } else {
                                        "toolUse".to_owned()
                                    }
                                }),
                            calls,
                        )
                    }
                };

                // Pi's transformMessages excludes incomplete failed turns before they
                // are sent back as conversation history.
                if matches!(assistant_stop_reason.as_str(), "error" | "aborted") {
                    continue;
                }

                for (id, name) in &calls {
                    tool_names.insert(id.clone(), name.clone());
                }
                pending_tool_calls = calls;
                existing_tool_result_ids.clear();
                transcript.push(assistant);
            }
            Message::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => {
                existing_tool_result_ids.insert(id.clone());
                if let Some(replay) = replay {
                    transcript.push(
                        serde_json::to_value(PiMessage::ToolResult((*replay).clone()))
                            .context("encode Pi Messages tool-result replay")?,
                    );
                } else {
                    transcript.push(json!({
                        "role": "toolResult",
                        "toolCallId": id,
                        "toolName": tool_names.get(id).cloned().unwrap_or_default(),
                        "content": [{"type": "text", "text": content}],
                        "isError": is_error,
                        "timestamp": 0
                    }));
                }
            }
        }
    }
    close_pending_tool_calls(
        &mut transcript,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    // This API forwards the transcript as-is, so later system messages keep their
    // instruction text, named sections, and tool changes instead of being folded.
    for update in updates.unwrap_or_default() {
        let mut message = json!({
            "role": "system",
            "content": update.text,
            "timestamp": 0
        });
        if !update.sections.is_empty() {
            message["sections"] = json!(update.sections);
        }
        if !update.tools_added.is_empty() {
            message["toolsAdded"] = json!(update.tools_added);
        }
        if !update.tools_removed.is_empty() {
            message["toolsRemoved"] = json!(
                update
                    .tools_removed
                    .iter()
                    .map(|name| json!({"name": name}))
                    .collect::<Vec<_>>()
            );
        }
        transcript.push(message);
    }
    Ok(json!({"messages": transcript}))
}

pub(crate) fn pi_tool_definition(tool: &ToolSpec) -> Value {
    let mut definition = json!({
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema
    });
    match tool.constrained_sampling.as_ref() {
        Some(ConstrainedSampling::JsonSchema { strict }) => {
            definition["constrainedSampling"] = json!({
                "type": "json_schema",
                "strict": match strict {
                    StrictSampling::Prefer => "prefer",
                    StrictSampling::Require => "require",
                }
            });
        }
        Some(ConstrainedSampling::Grammar {
            openai_lark,
            openai_regex,
        }) => {
            let mut variants = serde_json::Map::new();
            if let Some(lark) = openai_lark {
                variants.insert("openai_lark".to_owned(), json!(lark));
            }
            if let Some(regex) = openai_regex {
                variants.insert("openai_regex".to_owned(), json!(regex));
            }
            definition["constrainedSampling"] = json!({
                "type": "grammar",
                "variants": variants
            });
        }
        None => {}
    }
    definition
}

fn replay_message_value(replay: &PiAssistantMessage, provider: &str, model: &str) -> Result<Value> {
    let same_source =
        replay.provider == provider && replay.api == "pi-messages" && replay.model == model;
    let mut replay = replay.clone();
    if !same_source {
        replay.content = replay
            .content
            .into_iter()
            .filter_map(|block| match block {
                PiAssistantContent::Text(mut text) => {
                    text.text_signature = None;
                    Some(PiAssistantContent::Text(text))
                }
                PiAssistantContent::Thinking(_) => None,
                PiAssistantContent::ToolCall(mut call) => {
                    call.thought_signature = None;
                    Some(PiAssistantContent::ToolCall(call))
                }
            })
            .collect();
    }
    serde_json::to_value(PiMessage::Assistant(replay))
        .context("encode Pi Messages assistant replay")
}

fn replay_tool_calls(replay: &PiAssistantMessage) -> Vec<(String, String)> {
    replay
        .content
        .iter()
        .filter_map(|block| match block {
            PiAssistantContent::ToolCall(call) => Some((call.id.clone(), call.name.clone())),
            PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => None,
        })
        .collect()
}

fn stop_reason_value(reason: PiStopReason) -> String {
    match reason {
        PiStopReason::Pending => "pending",
        PiStopReason::Stop => "stop",
        PiStopReason::Length => "length",
        PiStopReason::ToolUse => "toolUse",
        PiStopReason::Error => "error",
        PiStopReason::Aborted => "aborted",
        PiStopReason::Deferred => "deferred",
    }
    .to_owned()
}

fn legacy_assistant_value(
    text: &str,
    tool_calls: &[ToolCall],
    usage: Option<&ProviderUsage>,
    stop_reason: Option<&str>,
    response_id: Option<&str>,
    provider: &str,
    model: &str,
) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for call in tool_calls {
        content.push(json!({
            "type": "toolCall",
            "id": call.id,
            "name": call.name,
            "arguments": call.input
        }));
    }
    let usage = usage.map_or_else(empty_usage, |usage| {
        let mut value = json!({
            "input": usage.input_tokens,
            "output": usage.output_tokens,
            "cacheRead": usage.cache_read_tokens,
            "cacheWrite": usage.cache_write_tokens,
            "totalTokens": usage.total_tokens,
            "cost": pi_cost_value(usage.cost.as_ref())
        });
        if let Some(tokens) = usage.cache_write_1h_tokens {
            value["cacheWrite1h"] = json!(tokens);
        }
        if let Some(tokens) = usage.reasoning_tokens {
            value["reasoning"] = json!(tokens);
        }
        value
    });
    let mut assistant = json!({
        "role": "assistant",
        "content": content,
        "api": "pi-messages",
        "provider": provider,
        "model": model,
        "usage": usage,
        "stopReason": stop_reason.unwrap_or(if tool_calls.is_empty() { "stop" } else { "toolUse" }),
        // The legacy projection carries no timestamp; replay records keep theirs.
        "timestamp": 0
    });
    if let Some(response_id) = response_id {
        assistant["responseId"] = json!(response_id);
    }
    assistant
}

fn close_pending_tool_calls(
    transcript: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<(String, String)>,
    existing_tool_result_ids: &mut BTreeSet<String>,
) {
    for (id, name) in pending_tool_calls.drain(..) {
        if existing_tool_result_ids.contains(&id) {
            continue;
        }
        transcript.push(json!({
            "role": "toolResult",
            "toolCallId": id,
            "toolName": name,
            "content": [{"type": "text", "text": "No result provided"}],
            "isError": true,
            "timestamp": unix_time_ms()
        }));
    }
    existing_tool_result_ids.clear();
}

fn empty_usage() -> Value {
    json!({
        "input": 0,
        "output": 0,
        "cacheRead": 0,
        "cacheWrite": 0,
        "totalTokens": 0,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
    })
}

fn pi_cost_value(cost: Option<&ProviderUsageCost>) -> Value {
    let cost = cost.cloned().unwrap_or_default();
    let mut value = json!({
        "input": cost.input,
        "output": cost.output,
        "cacheRead": cost.cache_read,
        "cacheWrite": cost.cache_write,
        "total": cost.total
    });
    if let Some(total_from_provider) = cost.total_from_provider {
        value["totalFromProvider"] = json!(total_from_provider);
    }
    value
}

fn pi_messages_headers(
    provider: &str,
    base_url: &str,
    _model_headers: &HeaderMap,
    identity: Option<&ClientIdentity>,
    overrides: Option<&BTreeMap<String, Option<String>>>,
    api_key: &str,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    insert_pi_messages_header(&mut headers, USER_AGENT.as_str(), &user_agent(identity))?;
    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        if provider == "openrouter" || base_url.contains("openrouter.ai") {
            insert_pi_messages_header(&mut headers, "HTTP-Referer", &attribution.url)?;
            insert_pi_messages_header(&mut headers, "X-OpenRouter-Title", &attribution.name)?;
            if let Some(categories) = attribution
                .categories
                .as_ref()
                .filter(|categories| !categories.is_empty())
            {
                insert_pi_messages_header(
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
            insert_pi_messages_header(&mut headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
        } else if provider == "opencode" || provider == "opencode-go" || host == "opencode.ai" {
            insert_pi_messages_header(&mut headers, "x-opencode-client", &attribution.name)?;
        }
    }
    if !api_key.is_empty() {
        insert_pi_messages_header(
            &mut headers,
            AUTHORIZATION.as_str(),
            &format!("Bearer {api_key}"),
        )?;
    }
    insert_pi_messages_header(&mut headers, ACCEPT.as_str(), "text/event-stream")?;
    insert_pi_messages_header(&mut headers, CONTENT_TYPE.as_str(), "application/json")?;
    // Match pi-ai's pi-messages adapter: unlike its other providers, it does
    // not merge model.headers into the fetch request.
    if let Some(overrides) = overrides {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid Pi Messages header name {name:?}"))?;
            if let Some(value) = value {
                let value = HeaderValue::from_str(value)
                    .with_context(|| format!("invalid value for Pi Messages header {name}"))?;
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
    }
    Ok(headers)
}

fn insert_pi_messages_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid Pi Messages header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for Pi Messages header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn user_agent(identity: Option<&ClientIdentity>) -> String {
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

fn pi_usage(value: &Value) -> Option<ProviderUsage> {
    Some(ProviderUsage {
        input_tokens: value.get("input")?.as_u64()?,
        output_tokens: value
            .get("output")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cache_read_tokens: value
            .get("cacheRead")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cache_write_tokens: value
            .get("cacheWrite")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cost: pi_usage_cost(value),
        cache_write_1h_tokens: value.get("cacheWrite1h").and_then(Value::as_u64),
        reasoning_tokens: value.get("reasoning").and_then(Value::as_u64),
        total_tokens: value
            .get("totalTokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

fn pi_usage_cost(value: &Value) -> Option<ProviderUsageCost> {
    let cost = value.get("cost")?;
    Some(ProviderUsageCost {
        input: cost
            .get("input")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        output: cost
            .get("output")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        cache_read: cost
            .get("cacheRead")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        cache_write: cost
            .get("cacheWrite")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        total: cost
            .get("total")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
        total_from_provider: cost.get("totalFromProvider").and_then(Value::as_bool),
    })
}

fn event_index(event: &Value) -> Result<usize> {
    let value = event
        .get("contentIndex")
        .context("Pi Messages event has an invalid contentIndex")?;
    value
        .as_u64()
        .and_then(|index| usize::try_from(index).ok())
        .or_else(|| {
            let index = value.as_f64()?;
            (index.is_finite()
                && index >= 0.0
                && index.fract() == 0.0
                && index <= usize::MAX as f64)
                .then_some(index as usize)
        })
        .context("Pi Messages event has an invalid contentIndex")
}

fn parse_tool_call(value: &Value, partial: Option<&PartialToolCall>) -> Result<ToolCall> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.id.as_str())
                .filter(|id| !id.is_empty())
        })
        .context("Pi Messages tool call is missing id")?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .context("Pi Messages tool call is missing name")?;
    let (input, arguments_error) = match value
        .get("arguments")
        .filter(|arguments| !arguments.is_null())
    {
        Some(arguments) => normalize_tool_call_arguments(arguments.clone()),
        None => partial
            .map(|call| call.arguments.as_str())
            .filter(|arguments| !arguments.trim_matches(is_ecmascript_whitespace).is_empty())
            .map(parse_tool_call_arguments)
            .unwrap_or_else(|| (json!({}), None)),
    };
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
        arguments_error,
    })
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn from_start(event: &Value) -> Result<Self> {
        let id = event
            .get("id")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing id")?;
        let name = event
            .get("toolName")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing toolName")?;
        Ok(Self {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: String::new(),
        })
    }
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
    use crate::{ProviderResponseBody, ProviderTransport};

    #[derive(Default)]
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

    fn provider() -> PiMessagesProvider {
        PiMessagesProvider {
            client: Client::new(),
            provider: "radius".to_owned(),
            model: "pi-test".to_owned(),
            base_url: "https://radius.pi.dev".to_owned(),
            api_key: "test-key".to_owned(),
            model_headers: HeaderMap::new(),
        }
    }

    fn sse(payload: Value) -> String {
        format!("data: {payload}\n\n")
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

    #[tokio::test]
    async fn stream_starts_before_payload_and_reports_usage_and_stop_reason() {
        let body = [
            sse(json!({"type": "text_start", "contentIndex": 0})),
            sse(json!({"type": "text_delta", "contentIndex": 0, "delta": "hello"})),
            sse(json!({"type": "text_end", "contentIndex": 0, "content": "hello"})),
            sse(json!({
                "type": "done",
                "reason": "stop",
                "responseId": "resp-1",
                "usage": {
                    "input": 10,
                    "output": 2,
                    "cacheRead": 3,
                    "cacheWrite": 1,
                    "totalTokens": 16
                }
            })),
        ]
        .concat();
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(200, body)]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Pi Messages completion");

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
        let usage = completion.usage.expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(usage.cache_write_tokens, 1);
        assert_eq!(usage.total_tokens, 16);
    }

    #[tokio::test]
    async fn maps_done_and_error_stop_reasons() {
        for (reason, expected) in [
            ("stop", "stop"),
            ("length", "length"),
            ("toolUse", "toolUse"),
        ] {
            let transport = Arc::new(ScriptedTransport::with_responses(vec![(
                200,
                sse(json!({"type": "done", "reason": reason, "usage": {"input": 1}})),
            )]));
            let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
            let completion = completion.expect("Pi Messages completion");
            assert_eq!(completion.stop_reason.as_deref(), Some(expected));
            assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        }

        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            sse(json!({
                "type": "error",
                "reason": "aborted",
                "errorMessage": "cancelled",
                "usage": {"input": 4, "output": 1, "totalTokens": 5}
            })),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Pi Messages error completion");
        assert_eq!(completion.stop_reason.as_deref(), Some("aborted"));
        assert_eq!(completion.error_message.as_deref(), Some("cancelled"));
        assert_eq!(completion.usage.expect("usage").total_tokens, 5);
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));

        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            sse(json!({"type": "done", "reason": "mystery"})),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        assert!(completion.is_err());
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn error_before_first_typed_event_still_emits_start() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            sse(json!({})),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        assert!(completion.is_err());
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn ignores_retry_options_and_forwards_timeout_and_cache_retention() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (500, r#"{"error":{"message":"boom"}}"#.to_owned()),
            (
                200,
                sse(json!({"type": "done", "reason": "stop", "usage": {"input": 1}})),
            ),
        ]));
        let (completion, events) = complete(
            transport.clone(),
            ProviderRequestOptions {
                max_retries: Some(3),
                timeout_ms: Some(1_234),
                cache_retention: Some(CacheRetention::Long),
                session_id: Some("session-1".to_owned()),
                ..Default::default()
            },
        )
        .await;
        let completion = completion.expect("HTTP failures are returned as completions");
        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        // Pi Messages does not implement automatic retries.
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].timeout_ms, Some(1_234));
        let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["options"]["cacheRetention"], "long");
        assert_eq!(body["options"]["sessionId"], "session-1");
        assert!(events.is_empty(), "HTTP errors must not start the stream");
    }
}
