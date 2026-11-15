//! Anthropic Messages streaming adapter.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response};
use serde_json::{Value, json};

use crate::{
    CacheRetention, ProviderRequestOptions, ProviderUsage, ThinkingBudgets, ThinkingLevel,
    ToolChoice,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::check_response;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const CLAUDE_CODE_VERSION: &str = "2.1.322";
const UNKNOWN_MODEL_MAX_TOKENS: u64 = 8192;
const OAUTH_BETAS: &str = "claude-code-20250219,oauth-2025-04-20";
const ANTHROPIC_MESSAGE_EVENTS: &[&str] = &[
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

pub(crate) struct AnthropicProvider {
    pub client: Client,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub max_output_tokens: Option<u64>,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub compat: Option<Value>,
}

impl AnthropicProvider {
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
        let is_oauth_token = self.api_key.contains("sk-ant-oat");
        let mut request_messages = anthropic_messages(messages, is_oauth_token);
        let cache_control = prompt_cache_control(self.compat.as_ref(), options);
        add_conversation_cache_control(&mut request_messages, cache_control.as_ref());
        let mut tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": if is_oauth_token {
                        claude_code_tool_name(tool.name)
                    } else {
                        tool.name.to_owned()
                    },
                    "description": tool.description,
                    "input_schema": anthropic_tool_schema(&tool.input_schema)
                })
            })
            .collect::<Vec<_>>();
        let supports_cache_control_on_tools = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsCacheControlOnTools"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let (Some(last_tool), Some(cache_control)) = (
            tool_definitions
                .last_mut()
                .filter(|_| supports_cache_control_on_tools),
            &cache_control,
        ) {
            last_tool["cache_control"] = cache_control.clone();
        }
        let model_max_tokens = self.max_output_tokens.unwrap_or(UNKNOWN_MODEL_MAX_TOKENS);
        let mut request_body = json!({
            "model": self.model,
            "messages": request_messages,
            "max_tokens": options
                .max_tokens
                .map(|max_tokens| u64::from(max_tokens.max(1)))
                .unwrap_or(model_max_tokens),
            "stream": true
        });
        apply_generation_options(
            &mut request_body,
            model_max_tokens,
            self.compat.as_ref(),
            self.thinking_level_map.as_ref(),
            options,
        )?;
        if is_oauth_token || !system.is_empty() {
            let mut system_blocks = Vec::new();
            if is_oauth_token {
                let mut block = json!({
                    "type": "text",
                    "text": "You are Claude Code, Anthropic's official CLI for Claude."
                });
                if let Some(cache_control) = &cache_control {
                    block["cache_control"] = cache_control.clone();
                }
                system_blocks.push(block);
            }
            if !system.is_empty() {
                let mut block = json!({
                    "type": "text",
                    "text": system
                });
                if let Some(cache_control) = &cache_control {
                    block["cache_control"] = cache_control.clone();
                }
                system_blocks.push(block);
            }
            request_body["system"] = Value::Array(system_blocks);
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
        }
        if let Some(tool_choice) = &options.tool_choice {
            request_body["tool_choice"] = anthropic_tool_choice(tool_choice);
        }

        let endpoint = format!("{}/messages", self.base_url);
        let mut request = self
            .client
            .post(endpoint)
            .header("accept", "application/json")
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("anthropic-dangerous-direct-browser-access", "true");
        if is_oauth_token {
            request = request
                .bearer_auth(&self.api_key)
                .header("user-agent", format!("claude-cli/{CLAUDE_CODE_VERSION}"))
                .header("x-app", "cli")
                .header("anthropic-beta", OAUTH_BETAS);
        } else {
            request = request.header("x-api-key", &self.api_key);
        }
        let response = request
            .json(&request_body)
            .send()
            .await
            .context("send Anthropic request")?;
        let response = check_response(response).await?;
        let mut text = String::new();
        let mut calls = Vec::<PartialToolCall>::new();
        let mut open_blocks = BTreeMap::<usize, OpenBlock>::new();
        let mut usage: Option<ProviderUsage> = None;
        let mut stop_reason = None;
        let mut response_id = None;
        let mut saw_message_start = false;
        let mut saw_message_stop = false;
        let mut saw_output_content = false;
        stream_anthropic_sse(response, |sse_event, data| {
            if sse_event == "error" {
                let message = serde_json::from_str::<Value>(data)
                    .map(|payload| anthropic_error(&payload))
                    .unwrap_or_else(|_| data.to_owned());
                bail!("Anthropic stream error: {message}");
            }
            if sse_event.is_empty() || !ANTHROPIC_MESSAGE_EVENTS.contains(&sse_event) {
                return Ok(());
            }
            let payload: Value = serde_json::from_str(data)
                .with_context(|| format!("parse Anthropic {sse_event} stream event"))?;
            let event_type = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or(sse_event);
            if event_type == "error" {
                bail!("Anthropic stream error: {}", anthropic_error(&payload));
            }
            match event_type {
                "message_start" => {
                    saw_message_start = true;
                    usage = Some(ProviderUsage::default());
                    if let Some(message) = payload.get("message") {
                        response_id = message.get("id").and_then(Value::as_str).map(str::to_owned);
                        if let Some(raw_usage) = message.get("usage") {
                            update_usage(&mut usage, raw_usage);
                        }
                    }
                }
                "message_delta" => {
                    if let Some(raw_usage) = payload.get("usage") {
                        update_usage(&mut usage, raw_usage);
                    }
                    if let Some(raw_reason) = payload
                        .get("delta")
                        .and_then(|delta| delta.get("stop_reason"))
                        .and_then(Value::as_str)
                    {
                        let details = payload
                            .get("delta")
                            .and_then(|delta| delta.get("stop_details"));
                        stop_reason = Some(map_stop_reason(raw_reason, details)?);
                    }
                }
                "content_block_start" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block is missing its index")?
                        as usize;
                    if let Some(block) = payload.get("content_block") {
                        match block.get("type").and_then(Value::as_str) {
                            Some("fallback") => {
                                if saw_output_content {
                                    bail!("Anthropic performed an unsupported mid-output model fallback");
                                }
                            }
                            Some("tool_use") => {
                                let id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .context("Anthropic tool use is missing its ID")?;
                                let name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .context("Anthropic tool use is missing its name")?;
                                let initial = block
                                    .get("input")
                                    .filter(|value| value.is_object())
                                    .cloned()
                                    .unwrap_or_else(|| json!({}));
                                let call_index = calls.len();
                                calls.push(PartialToolCall {
                                    id: id.to_owned(),
                                    name: if is_oauth_token {
                                        local_tool_name(name, tools)
                                    } else {
                                        name.to_owned()
                                    },
                                    initial_input: initial,
                                    arguments: String::new(),
                                });
                                open_blocks.insert(index, OpenBlock::Tool(call_index));
                                saw_output_content = true;
                            }
                            Some("text") => {
                                open_blocks.insert(index, OpenBlock::Text);
                                saw_output_content = true;
                                if let Some(initial_text) =
                                    block.get("text").and_then(Value::as_str)
                                    && !initial_text.is_empty()
                                {
                                    text.push_str(initial_text);
                                    on_text(initial_text)?;
                                }
                            }
                            Some("thinking") | Some("redacted_thinking") => {
                                // Pi retains these blocks, but Completion currently has no
                                // representation for them. Track presence for fallback and
                                // index-aware delta handling.
                                open_blocks.insert(index, OpenBlock::Other);
                                saw_output_content = true;
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_delta" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block delta is missing its index")?
                        as usize;
                    let delta = payload
                        .get("delta")
                        .context("Anthropic content block delta is missing data")?;
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta")
                            if matches!(open_blocks.get(&index), Some(OpenBlock::Text)) =>
                        {
                            if let Some(content) = delta.get("text").and_then(Value::as_str) {
                                text.push_str(content);
                                on_text(content)?;
                            }
                        }
                        Some("input_json_delta") => {
                            let Some(OpenBlock::Tool(call_index)) = open_blocks.get(&index) else {
                                return Ok(());
                            };
                            let partial = calls
                                .get_mut(*call_index)
                                .context("Anthropic tool content block index is invalid")?;
                            let fragment = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .context("Anthropic tool delta is missing partial_json")?;
                            partial.arguments.push_str(fragment);
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block stop is missing its index")?
                        as usize;
                    open_blocks.remove(&index);
                }
                "message_stop" => saw_message_stop = true,
                _ => {}
            }
            Ok(())
        })
        .await?;
        if saw_message_start && !saw_message_stop {
            bail!("Anthropic stream ended before message_stop");
        }
        let tool_calls = calls
            .into_iter()
            .map(PartialToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        if let Some(usage) = &mut usage {
            update_total_tokens(usage);
        }
        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason,
            response_id,
        })
    }
}

fn anthropic_messages(messages: &[Message], is_oauth_token: bool) -> Vec<Value> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        match &messages[index] {
            Message::User(content) => {
                if !content.trim().is_empty() {
                    result.push(json!({"role": "user", "content": content}));
                }
                index += 1;
            }
            Message::UserWithImages { text, images } => {
                let mut content = Vec::new();
                if !text.trim().is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for image in images {
                    content.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": image.mime_type,
                            "data": image.data
                        }
                    }));
                }
                if !content.is_empty() {
                    result.push(json!({"role": "user", "content": content}));
                }
                index += 1;
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                let mut content = Vec::new();
                if !text.trim().is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in tool_calls {
                    let name = if is_oauth_token {
                        claude_code_tool_name(&call.name)
                    } else {
                        call.name.clone()
                    };
                    content.push(json!({
                        "type": "tool_use",
                        "id": normalize_tool_call_id(&call.id),
                        "name": name,
                        "input": call.input
                    }));
                }
                if !content.is_empty() {
                    result.push(json!({"role": "assistant", "content": content}));
                }
                index += 1;
            }
            Message::ToolResult { .. } => {
                let mut content = Vec::new();
                while let Some(Message::ToolResult {
                    id,
                    content: output,
                    is_error,
                    ..
                }) = messages.get(index)
                {
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": normalize_tool_call_id(id),
                        "content": output,
                        "is_error": is_error
                    }));
                    index += 1;
                }
                result.push(json!({"role": "user", "content": content}));
            }
        }
    }
    result
}

/// Pi narrows tool schemas to the subset accepted by Anthropic's legacy input_schema format.
/// Root combinators and other unrelated JSON Schema keywords are intentionally omitted.
fn anthropic_tool_schema(schema: &Value) -> Value {
    let mut converted = json!({
        "type": "object",
        "properties": schema
            .get("properties")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
        "required": schema
            .get("required")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!([]))
    });
    for key in ["additionalProperties", "$defs", "definitions"] {
        if let Some(value) = schema.get(key) {
            converted[key] = value.clone();
        }
    }
    converted
}

fn prompt_cache_control(compat: Option<&Value>, options: &ProviderRequestOptions) -> Option<Value> {
    let retention = options.cache_retention.unwrap_or_else(|| {
        let vanora_retention = provider_env_value(options, "VANORA_CACHE_RETENTION");
        let pi_retention = provider_env_value(options, "PI_CACHE_RETENTION");
        if vanora_retention.as_deref() == Some("none") {
            CacheRetention::None
        } else if vanora_retention.as_deref() == Some("long")
            || pi_retention.as_deref() == Some("long")
        {
            CacheRetention::Long
        } else {
            CacheRetention::Short
        }
    });
    if retention == CacheRetention::None {
        return None;
    }
    let supports_long_retention = compat
        .and_then(|compat| compat.get("supportsLongCacheRetention"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if retention == CacheRetention::Long && supports_long_retention {
        Some(json!({"type": "ephemeral", "ttl": "1h"}))
    } else {
        Some(json!({"type": "ephemeral"}))
    }
}

fn provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|env| env.get(name))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

fn apply_generation_options(
    request_body: &mut Value,
    model_max_tokens: u64,
    compat: Option<&Value>,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    options: &ProviderRequestOptions,
) -> Result<()> {
    let supports_temperature = compat
        .and_then(|compat| compat.get("supportsTemperature"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let supports_mid_conversation_effort = compat
        .and_then(|compat| compat.get("supportsMidConvoEffort"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let custom_thinking_budgets = options.thinking_budgets.as_ref().is_some_and(|budgets| {
        budgets.minimal.is_some()
            || budgets.low.is_some()
            || budgets.medium.is_some()
            || budgets.high.is_some()
    });

    if let Some(temperature) = options.temperature {
        if !temperature.is_finite() || !(0.0..=1.0).contains(&temperature) {
            bail!("Anthropic temperature must be a finite number between 0 and 1");
        }
        if !supports_temperature {
            bail!("Anthropic model does not support the temperature option");
        }
        if options.reasoning.is_some() || supports_mid_conversation_effort {
            bail!("Anthropic temperature cannot be combined with extended thinking");
        }
        request_body["temperature"] = json!(temperature);
    }

    let Some(reasoning) = options.reasoning else {
        if custom_thinking_budgets {
            bail!("Anthropic thinking_budgets requires a reasoning level");
        }
        return Ok(());
    };

    let force_adaptive = compat
        .and_then(|compat| compat.get("forceAdaptiveThinking"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if supports_mid_conversation_effort {
        bail!("Anthropic mid-conversation effort requires transcript message support");
    }
    if force_adaptive {
        if custom_thinking_budgets {
            bail!("Anthropic adaptive thinking does not accept token budgets");
        }
        request_body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        request_body["output_config"] =
            json!({"effort": anthropic_effort(reasoning, thinking_level_map)});
        return Ok(());
    }

    let budget = thinking_budget(reasoning, options.thinking_budgets.as_ref());
    let model_max_tokens = model_max_tokens.max(1);
    let mut max_tokens = if options.max_tokens.is_some() {
        u64::from(options.max_tokens.unwrap_or_default().max(1))
            .saturating_add(u64::from(budget))
            .min(model_max_tokens)
    } else {
        model_max_tokens
    };
    max_tokens = max_tokens.max(1);
    let budget = u64::from(budget);
    let budget = if max_tokens <= budget {
        budget.min(max_tokens.saturating_sub(1024))
    } else {
        budget
    };
    request_body["max_tokens"] = json!(max_tokens);
    request_body["thinking"] = json!({
        "type": "enabled",
        "budget_tokens": budget,
        "display": "summarized"
    });
    Ok(())
}

fn anthropic_effort(
    level: ThinkingLevel,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> String {
    let key = match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    };
    let default = match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    };
    thinking_level_map
        .and_then(|mapping| mapping.get(key))
        .and_then(Option::as_deref)
        .unwrap_or(default)
        .to_owned()
}

fn thinking_budget(level: ThinkingLevel, budgets: Option<&ThinkingBudgets>) -> u32 {
    let defaults = match level {
        ThinkingLevel::Minimal => 1024,
        ThinkingLevel::Low => 2048,
        ThinkingLevel::Medium => 8192,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16384,
    };
    let configured = budgets.and_then(|budgets| match level {
        ThinkingLevel::Minimal => budgets.minimal,
        ThinkingLevel::Low => budgets.low,
        ThinkingLevel::Medium => budgets.medium,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
    });
    configured.unwrap_or(defaults)
}

fn anthropic_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!({"type": "auto"}),
        ToolChoice::None => json!({"type": "none"}),
        ToolChoice::Required => json!({"type": "any"}),
        ToolChoice::Function { name } => json!({"type": "tool", "name": name}),
    }
}

fn add_conversation_cache_control(messages: &mut [Value], cache_control: Option<&Value>) {
    let Some(cache_control) = cache_control else {
        return;
    };
    let Some(last_message) = messages.last_mut() else {
        return;
    };
    if last_message.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(content) = last_message.get_mut("content") else {
        return;
    };
    match content {
        Value::String(text) => {
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": cache_control
            }]);
        }
        Value::Array(blocks) => {
            if let Some(last_block) = blocks.last_mut()
                && let Some(block) = last_block.as_object_mut()
            {
                block.insert("cache_control".into(), cache_control.clone());
            }
        }
        _ => {}
    }
}

fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn claude_code_tool_name(name: &str) -> String {
    const TOOLS: &[&str] = &[
        "Read",
        "Write",
        "Edit",
        "Bash",
        "Grep",
        "Glob",
        "AskUserQuestion",
        "EnterPlanMode",
        "ExitPlanMode",
        "KillShell",
        "NotebookEdit",
        "Skill",
        "Task",
        "TaskOutput",
        "TodoWrite",
        "WebFetch",
        "WebSearch",
    ];
    TOOLS
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
        .map(|candidate| (*candidate).to_owned())
        .unwrap_or_else(|| name.to_owned())
}

fn local_tool_name(name: &str, tools: &[ToolSpec]) -> String {
    tools
        .iter()
        .find(|tool| tool.name.eq_ignore_ascii_case(name))
        .map(|tool| tool.name.to_owned())
        .unwrap_or_else(|| name.to_owned())
}

fn update_usage(usage: &mut Option<ProviderUsage>, raw: &Value) {
    let current = usage.get_or_insert_with(ProviderUsage::default);
    if let Some(count) = raw.get("input_tokens").and_then(Value::as_u64) {
        current.input_tokens = count;
    }
    if let Some(count) = raw.get("output_tokens").and_then(Value::as_u64) {
        current.output_tokens = count;
    }
    if let Some(count) = raw.get("cache_read_input_tokens").and_then(Value::as_u64) {
        current.cache_read_tokens = count;
    }
    if let Some(count) = raw
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
    {
        current.cache_write_tokens = count;
    }
    update_total_tokens(current);
}

fn update_total_tokens(usage: &mut ProviderUsage) {
    usage.total_tokens = usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
}

fn map_stop_reason(reason: &str, _details: Option<&Value>) -> Result<String> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok("stop".to_owned()),
        "max_tokens" => Ok("length".to_owned()),
        "tool_use" => Ok("toolUse".to_owned()),
        // Pi represents both cases as an error stop and carries any explanation in
        // AssistantMessage.errorMessage, which Completion does not currently expose.
        "refusal" | "sensitive" => Ok("error".to_owned()),
        other => bail!("Unhandled Anthropic stop reason: {other}"),
    }
}

fn anthropic_error(payload: &Value) -> String {
    payload
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| payload.to_string())
}

async fn stream_anthropic_sse<F>(mut response: Response, mut on_event: F) -> Result<()>
where
    F: FnMut(&str, &str) -> Result<()>,
{
    let mut buffer = Vec::new();
    let mut event_name = None;
    let mut data_lines = Vec::new();
    while let Some(chunk) = response.chunk().await.context("read Anthropic stream")? {
        buffer.extend_from_slice(&chunk);
        while let Some(line) = take_sse_line(&mut buffer, false) {
            let line = String::from_utf8_lossy(&line);
            process_sse_line(&line, &mut event_name, &mut data_lines, &mut on_event)?;
        }
    }
    while let Some(line) = take_sse_line(&mut buffer, true) {
        let line = String::from_utf8_lossy(&line);
        process_sse_line(&line, &mut event_name, &mut data_lines, &mut on_event)?;
    }
    dispatch_sse_event(&mut event_name, &mut data_lines, &mut on_event)
}

fn take_sse_line(buffer: &mut Vec<u8>, eof: bool) -> Option<Vec<u8>> {
    for index in 0..buffer.len() {
        let byte = buffer[index];
        if byte == b'\n' {
            let line = buffer.drain(..index).collect();
            buffer.drain(..1);
            return Some(line);
        }
        if byte == b'\r' {
            if index + 1 == buffer.len() && !eof {
                return None;
            }
            let delimiter_len = usize::from(buffer.get(index + 1) == Some(&b'\n')) + 1;
            let line = buffer.drain(..index).collect();
            buffer.drain(..delimiter_len);
            return Some(line);
        }
    }
    if eof && !buffer.is_empty() {
        return Some(std::mem::take(buffer));
    }
    None
}

fn process_sse_line<F>(
    line: &str,
    event_name: &mut Option<String>,
    data_lines: &mut Vec<String>,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &str) -> Result<()>,
{
    if line.is_empty() {
        return dispatch_sse_event(event_name, data_lines, on_event);
    }
    if line.starts_with(':') {
        return Ok(());
    }
    let (field, value) = line.split_once(':').unwrap_or((line, ""));
    let value = value.strip_prefix(' ').unwrap_or(value);
    match field {
        "event" => *event_name = Some(value.to_owned()),
        "data" => data_lines.push(value.to_owned()),
        _ => {}
    }
    Ok(())
}

fn dispatch_sse_event<F>(
    event_name: &mut Option<String>,
    data_lines: &mut Vec<String>,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &str) -> Result<()>,
{
    if event_name.is_some() || !data_lines.is_empty() {
        let data = data_lines.join("\n");
        on_event(event_name.as_deref().unwrap_or(""), &data)?;
    }
    *event_name = None;
    data_lines.clear();
    Ok(())
}

enum OpenBlock {
    Text,
    Tool(usize),
    Other,
}

struct PartialToolCall {
    id: String,
    name: String,
    initial_input: Value,
    arguments: String,
}

impl PartialToolCall {
    fn finish(self) -> Result<ToolCall> {
        if self.id.is_empty() || self.name.is_empty() {
            bail!("Anthropic returned a tool use without an ID or name");
        }
        let input = if self.arguments.is_empty() {
            self.initial_input
        } else {
            parse_tool_input(&self.arguments).context("parse Anthropic tool input")?
        };
        if !input.is_object() {
            bail!("Anthropic tool input must be a JSON object");
        }
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
        })
    }
}

/// Match Pi's JSON repair for malformed string literals in streamed tool arguments:
/// escape raw control characters and preserve invalid backslashes as literal text.
fn parse_tool_input(raw: &str) -> Result<Value> {
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            let repaired = repair_json_strings(raw);
            if repaired == raw {
                return Err(original_error.into());
            }
            serde_json::from_str(&repaired).map_err(Into::into)
        }
    }
}

fn repair_json_strings(raw: &str) -> String {
    const VALID_ESCAPES: &str = "\"\\/bfnrt";

    fn is_hex(value: char) -> bool {
        value.is_ascii_hexdigit()
    }

    let chars = raw.chars().collect::<Vec<_>>();
    let mut repaired = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        if !in_string {
            repaired.push(character);
            if character == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        match character {
            '"' => {
                repaired.push(character);
                in_string = false;
            }
            '\\' => {
                let Some(next) = chars.get(index + 1).copied() else {
                    repaired.push_str("\\\\");
                    index += 1;
                    continue;
                };
                if next == 'u'
                    && chars.get(index + 2..index + 6).is_some_and(|digits| {
                        digits.len() == 4 && digits.iter().all(|digit| is_hex(*digit))
                    })
                {
                    repaired.push('\\');
                    repaired.push('u');
                    for digit in &chars[index + 2..index + 6] {
                        repaired.push(*digit);
                    }
                    index += 5;
                    continue;
                }
                if VALID_ESCAPES.contains(next) {
                    repaired.push('\\');
                    repaired.push(next);
                    index += 1;
                } else {
                    repaired.push_str("\\\\");
                }
            }
            control if (control as u32) <= 0x1f => match control {
                '\u{8}' => repaired.push_str("\\b"),
                '\u{c}' => repaired.push_str("\\f"),
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                other => repaired.push_str(&format!("\\u{:04x}", other as u32)),
            },
            other => repaired.push(other),
        }
        index += 1;
    }
    repaired
}
