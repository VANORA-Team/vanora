//! OpenAI Chat Completions API streaming adapter.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};

use super::callbacks::{StreamEventCallback, TextCallback};
use super::http_client::await_streaming_response;
use super::retry;
use super::sse::{SseFramer, SseFraming, data_line_values, join_data_lines};

const COMPLETIONS_ABORTED: &str = "OpenAI Chat Completions request was aborted";
use crate::runtime::{
    AssistantStreamEvent, CacheRetention, ClientIdentity, ProviderCallContext, ProviderHttpMethod,
    ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions, ProviderResponse,
    ProviderUsage, StandardUserAgent, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiTextContent, PiThinkingContent, PiToolCall,
        ToolCall, ToolSpec, parse_tool_call_arguments,
    },
};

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
    pub model_record: Option<crate::runtime::model_catalog::ModelRecord>,
}

impl OpenAiCompletionsProvider {
    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        // Pi validates credentials before resolving compatibility, building
        // request parameters, or invoking the payload hook.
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

        let request_base_url =
            resolve_completions_base_url(&self.provider, &self.base_url, options)?;
        let is_openrouter_model = is_openrouter(&self.provider, &request_base_url);
        let request_model = if self.provider == "azure" {
            resolve_azure_completions_deployment(&self.model, options)
        } else {
            self.model.clone()
        };
        let transcript_messages = transform_transcript(messages, &self.provider, &self.model);
        let supports_grammar_tools = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsOpenAIGrammarTools"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut grammar_tools = HashMap::new();
        for tool in tools {
            if let Some(grammar) =
                crate::runtime::tool_sampling::resolve_grammar_constrained_sampling(
                    tool,
                    supports_grammar_tools,
                )?
            {
                grammar_tools.insert(tool.name.to_owned(), grammar);
            }
        }
        let model_record = self.model_record.as_ref();
        let supports_reasoning = model_record.is_some_and(|record| record.capabilities.reasoning);
        let supports_images = model_record.is_some_and(|record| {
            record
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let instruction_role = if supports_reasoning
            && supports_developer_role(&self.provider, &request_base_url, self.compat.as_ref())
        {
            "developer"
        } else {
            "system"
        };
        let requires_assistant_after_tool_result = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresAssistantAfterToolResult"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requires_non_null_assistant_content = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresNonNullAssistantContent"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requires_reasoning_content_on_assistant_messages = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresReasoningContentOnAssistantMessages"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requires_tool_result_name = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresToolResultName"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut transcript = Vec::with_capacity(transcript_messages.len() + 1);
        if !system.is_empty() {
            transcript.push(json!({"role": instruction_role, "content": system}));
        }

        let mut last_was_tool_result = false;
        let mut tool_names_by_id = HashMap::<String, String>::new();
        let mut message_index = 0;
        while message_index < transcript_messages.len() {
            let message = &transcript_messages[message_index];
            match message {
                Message::Archived(_) => {}
                Message::Developer { text, .. } => {
                    if requires_assistant_after_tool_result && last_was_tool_result {
                        transcript.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results."
                        }));
                    }
                    transcript.push(json!({
                        "role": "user",
                        "content": crate::runtime::model::developer_turn_text(text)
                    }));
                    last_was_tool_result = false;
                }
                Message::User(content)
                | Message::UserAt { text: content, .. }
                | Message::Notification { text: content, .. } => {
                    if requires_assistant_after_tool_result && last_was_tool_result {
                        transcript.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results."
                        }));
                    }
                    transcript.push(
                        json!({"role": "user", "content": message.text_for_provider(content)}),
                    );
                    last_was_tool_result = false;
                }
                Message::UserWithImages { text, images, .. } => {
                    if requires_assistant_after_tool_result && last_was_tool_result {
                        transcript.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results."
                        }));
                    }
                    let mut content = Vec::with_capacity(
                        images.len()
                            + usize::from(
                                !text.is_empty() || (!supports_images && !images.is_empty()),
                            ),
                    );
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    if supports_images {
                        content.extend(images.iter().map(|image| {
                            json!({
                                "type": "image_url",
                                "image_url": {"url": image.data_url()}
                            })
                        }));
                    } else if !images.is_empty() {
                        content.push(json!({
                            "type": "text",
                            "text": "(image omitted: model does not support images)"
                        }));
                    }
                    if content.is_empty() {
                        message_index += 1;
                        continue;
                    }
                    transcript.push(json!({"role": "user", "content": content}));
                    last_was_tool_result = false;
                }
                Message::Assistant {
                    text,
                    tool_calls,
                    replay,
                    ..
                } => {
                    let blocks = replay_assistant_content(
                        text,
                        tool_calls,
                        replay.as_deref(),
                        &self.provider,
                        "openai-completions",
                        &self.model,
                    );
                    let assistant_text_parts = blocks
                        .iter()
                        .filter_map(|block| match block {
                            PiAssistantContent::Text(text)
                                if !text.text.trim_matches(is_ecmascript_whitespace).is_empty() =>
                            {
                                Some(text.text.clone())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let assistant_text = assistant_text_parts.concat();
                    let thinking_blocks = blocks
                        .iter()
                        .filter_map(|block| match block {
                            PiAssistantContent::Thinking(thinking) => Some(thinking),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let replay_tool_calls = blocks
                        .iter()
                        .filter_map(|block| match block {
                            PiAssistantContent::ToolCall(call) => Some(call),
                            _ => None,
                        })
                        .collect::<Vec<_>>();

                    // Chat Completions accepts null assistant content when the
                    // message consists only of tool calls. Pi filters blank
                    // assistant text and drops records with neither text nor calls.
                    if assistant_text.is_empty() && replay_tool_calls.is_empty() {
                        message_index += 1;
                        continue;
                    }
                    let mut assistant = json!({
                        "role": "assistant",
                        "content": if assistant_text.is_empty() {
                            if requires_non_null_assistant_content || requires_assistant_after_tool_result { json!("") } else { Value::Null }
                        } else {
                            json!(assistant_text)
                        }
                    });

                    let signed_reasoning_details = thinking_blocks.iter().find_map(|block| {
                        parse_openai_reasoning_details(block.thinking_signature.as_deref())
                    });
                    let legacy_reasoning_details = replay_tool_calls
                        .iter()
                        .filter_map(|call| {
                            parse_legacy_encrypted_reasoning_detail(
                                call.thought_signature.as_deref(),
                            )
                        })
                        .collect::<Vec<_>>();
                    let preserved_reasoning_details = signed_reasoning_details.or_else(|| {
                        (!legacy_reasoning_details.is_empty()).then_some(legacy_reasoning_details)
                    });
                    let nonempty_thinking_blocks = thinking_blocks
                        .iter()
                        .filter(|block| {
                            !block
                                .thinking
                                .trim_matches(is_ecmascript_whitespace)
                                .is_empty()
                        })
                        .collect::<Vec<_>>();
                    if !nonempty_thinking_blocks.is_empty() {
                        if self
                            .compat
                            .as_ref()
                            .and_then(|compat| compat.get("requiresThinkingAsText"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            let thinking_text = nonempty_thinking_blocks
                                .iter()
                                .map(|block| block.thinking.as_str())
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            let mut thinking_as_text = vec![json!({
                                "type": "text",
                                "text": thinking_text
                            })];
                            thinking_as_text.extend(
                                assistant_text_parts
                                    .iter()
                                    .map(|text| json!({"type": "text", "text": text})),
                            );
                            assistant["content"] = Value::Array(thinking_as_text);
                        } else if preserved_reasoning_details.is_none()
                            && let Some(signature) = nonempty_thinking_blocks
                                .first()
                                .and_then(|block| block.thinking_signature.as_deref())
                                .filter(|signature| !signature.is_empty())
                        {
                            let signature =
                                if self.provider == "opencode-go" && signature == "reasoning" {
                                    "reasoning_content"
                                } else {
                                    signature
                                };
                            let thinking_text = nonempty_thinking_blocks
                                .iter()
                                .map(|block| block.thinking.as_str())
                                .collect::<Vec<_>>()
                                .join("\n");
                            if matches!(
                                signature,
                                "reasoning" | "reasoning_content" | "reasoning_text"
                            ) {
                                assistant[signature] = json!(thinking_text);
                            } else {
                                // Opaque signatures such as GitHub Copilot's `reasoning_opaque`
                                // are replayed alongside `reasoning_text` so downstream proxies
                                // can verify the sealed thinking block across turns.
                                assistant["reasoning_text"] = json!(thinking_text);
                                assistant["reasoning_opaque"] = json!(signature);
                            }
                        }
                    } else if preserved_reasoning_details.is_none()
                        && let Some(signature) = thinking_blocks
                            .iter()
                            .find_map(|block| block.thinking_signature.as_deref())
                            .filter(|signature| {
                                !signature.is_empty()
                                    && !matches!(
                                        *signature,
                                        "reasoning" | "reasoning_content" | "reasoning_text"
                                    )
                            })
                    {
                        assistant["reasoning_opaque"] = json!(signature);
                    }
                    if let Some(reasoning_details) = preserved_reasoning_details {
                        assistant["reasoning_details"] = Value::Array(reasoning_details);
                    }
                    if supports_reasoning
                        && requires_reasoning_content_on_assistant_messages
                        && assistant.get("reasoning_content").is_none()
                    {
                        assistant["reasoning_content"] = json!("");
                    }
                    if !replay_tool_calls.is_empty() {
                        if requires_tool_result_name {
                            for call in &replay_tool_calls {
                                tool_names_by_id.insert(call.id.clone(), call.name.clone());
                            }
                        }
                        assistant["tool_calls"] = Value::Array(
                            replay_tool_calls
                                .iter()
                                .map(|call| {
                                    if let Some(grammar) = grammar_tools.get(&call.name) {
                                        let input = call
                                            .arguments
                                            .get(grammar.input_property.as_str())
                                            .and_then(Value::as_str)
                                            .with_context(|| {
                                                format!(
                                                    "Grammar tool call \"{}\" requires argument \"{}\" to be a string.",
                                                    call.name, grammar.input_property
                                                )
                                            })?;
                                        Ok(json!({
                                            "id": call.id,
                                            "type": "custom",
                                            "custom": {
                                                "name": call.name,
                                                "input": input
                                            }
                                        }))
                                    } else {
                                        Ok(json!({
                                            "id": call.id,
                                            "type": "function",
                                            "function": {
                                                "name": call.name,
                                                "arguments": Value::Object(call.arguments.clone()).to_string()
                                            }
                                        }))
                                    }
                                })
                                .collect::<Result<Vec<_>>>()?,
                        );
                    }
                    transcript.push(assistant);
                    last_was_tool_result = false;
                }
                Message::ToolResult { .. } => {
                    let mut image_blocks = Vec::<Value>::new();
                    let mut next_index = message_index;
                    while let Some(Message::ToolResult {
                        id,
                        content,
                        replay,
                        ..
                    }) = transcript_messages.get(next_index)
                    {
                        let text = replay.as_ref().map_or_else(
                            || content.clone(),
                            |message| {
                                let mut parts = Vec::with_capacity(message.content.len());
                                for block in &message.content {
                                    match block {
                                        crate::runtime::model::PiInputContent::Text(text) => {
                                            parts.push(text.text.as_str());
                                        }
                                        crate::runtime::model::PiInputContent::Image(_) if supports_images => {}
                                        crate::runtime::model::PiInputContent::Image(_) => {
                                            // Pi replaces each tool-result image with this text
                                            // before conversion (transform-messages.ts:13).
                                            let placeholder =
                                                "(tool image omitted: model does not support images)";
                                            if parts.last().copied() != Some(placeholder) {
                                                parts.push(placeholder);
                                            }
                                        }
                                    }
                                }
                                parts.join("\n")
                            },
                        );
                        let has_images = supports_images
                            && replay.as_ref().is_some_and(|message| {
                                message.content.iter().any(|block| {
                                    matches!(block, crate::runtime::model::PiInputContent::Image(_))
                                })
                            });
                        let has_text = !text.trim().is_empty();
                        let mut tool_result = json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": if has_text {
                                text.as_str()
                            } else if has_images {
                                "(see attached image)"
                            } else {
                                "(no tool output)"
                            }
                        });
                        if requires_tool_result_name {
                            let replay_name = replay
                                .as_ref()
                                .map(|message| message.tool_name.as_str())
                                .filter(|name| !name.is_empty());
                            if let Some(name) =
                                replay_name.or_else(|| tool_names_by_id.get(id).map(String::as_str))
                            {
                                tool_result["name"] = json!(name);
                            }
                        }
                        transcript.push(tool_result);

                        if supports_images && let Some(replay) = replay {
                            image_blocks.extend(replay.content.iter().filter_map(|block| match block {
                                    crate::runtime::model::PiInputContent::Image(image) => Some(json!({
                                        "type": "image_url",
                                        "image_url": {
                                            "url": format!("data:{};base64,{}", image.mime_type, image.data)
                                        }
                                    })),
                                    crate::runtime::model::PiInputContent::Text(_) => None,
                                }));
                        }
                        next_index += 1;
                    }

                    if !image_blocks.is_empty() {
                        if requires_assistant_after_tool_result {
                            transcript.push(json!({
                                "role": "assistant",
                                "content": "I have processed the tool results."
                            }));
                        }
                        let mut content = vec![json!({
                            "type": "text",
                            "text": "Attached image(s) from tool result:"
                        })];
                        content.extend(image_blocks);
                        transcript.push(json!({"role": "user", "content": content}));
                        last_was_tool_result = false;
                    } else {
                        last_was_tool_result = true;
                    }
                    message_index = next_index;
                    continue;
                }
            }
            message_index += 1;
        }

        let supports_strict_mode = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // OpenAI's Chat Completions rejects `oneOf` and similar at the top level of
        // function parameters; both initial and later tool declarations are rewritten.
        let accepts_top_level_combinators = super::openai_parameters::accepts_top_level_combinators(
            &self.provider,
            &request_base_url,
        );
        let parameters_for_endpoint = |parameters: Value| {
            if accepts_top_level_combinators {
                parameters
            } else {
                super::openai_parameters::without_top_level_combinators(parameters)
            }
        };
        let tool_definitions = tools
            .iter()
            .map(|tool| {
                if let Some(grammar) = grammar_tools.get(&tool.name) {
                    return Ok(json!({
                        "type": "custom",
                        "custom": {
                            "name": tool.name,
                            "description": tool.description,
                            "format": {
                                "type": "grammar",
                                "grammar": {
                                    "syntax": grammar.syntax,
                                    "definition": grammar.definition
                                }
                            }
                        }
                    }));
                }
                let (parameters, strict) = super::openai::resolve_json_schema_tool_sampling(
                    tool,
                    supports_strict_mode,
                    supports_strict_mode.then_some(json!(false)),
                )?;
                let mut function = json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": parameters_for_endpoint(parameters)
                });
                if let Some(strict) = strict {
                    function["strict"] = strict;
                }
                Ok(json!({
                    "type": "function",
                    "function": function
                }))
            })
            .collect::<Result<Vec<_>>>()?;

        let supports_usage_in_streaming = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsUsageInStreaming"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        // pi-ai renders later system messages in transcript order and sends added
        // tools as their own system message for models that accept mid-conversation
        // updates (openai-completions.ts:1184-1262).
        if let Some(updates) = options.mid_convo.as_ref() {
            let sends_tool_additions = self
                .compat
                .as_ref()
                .and_then(|compat| compat.get("supportsMidConvoToolAdditions"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            for update in updates {
                if sends_tool_additions && !update.tools_added.is_empty() {
                    let definitions = update
                        .tools_added
                        .iter()
                        .map(|declaration| {
                            json!({
                                "type": "function",
                                "function": {
                                    "name": declaration.get("name").cloned().unwrap_or(Value::Null),
                                    "description": declaration.get("description").cloned().unwrap_or(Value::Null),
                                    "parameters": declaration.get("parameters").cloned().map_or(Value::Null, parameters_for_endpoint)
                                }
                            })
                        })
                        .collect::<Vec<_>>();
                    transcript.push(json!({"role": "system", "tools": definitions}));
                }
                let text = super::render_mid_convo_update(update);
                if !text.is_empty() {
                    transcript.push(json!({"role": instruction_role, "content": text}));
                }
            }
        }
        let mut request_body = json!({
            "model": request_model,
            "messages": transcript,
            "stream": true
        });
        if supports_usage_in_streaming {
            request_body["stream_options"] = json!({"include_usage": true});
        }
        if supports_store(&self.provider, &request_base_url, self.compat.as_ref()) {
            request_body["store"] = json!(false);
        }
        let cache_retention = resolve_cache_retention(options);
        let supports_long_cache_retention =
            supports_long_cache_retention(&self.provider, &request_base_url, self.compat.as_ref());
        let prompt_cache_key_mode = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("promptCacheKeyMode"))
            .and_then(Value::as_str);
        let supports_prompt_cache_key = match prompt_cache_key_mode {
            Some("enabled") => true,
            Some("disabled") => false,
            Some("auto") | None => {
                request_base_url.contains("api.openai.com")
                    || (cache_retention == CacheRetention::Long && supports_long_cache_retention)
            }
            Some(_) => false,
        };
        if cache_retention != CacheRetention::None {
            if supports_prompt_cache_key
                && let Some(session_id) = options.cache_key(self.compat.as_ref())
            {
                request_body["prompt_cache_key"] = json!(clamp_prompt_cache_key(session_id));
            }
            if cache_retention == CacheRetention::Long && supports_long_cache_retention {
                request_body["prompt_cache_retention"] = json!("24h");
            }
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
            if self
                .compat
                .as_ref()
                .and_then(|compat| compat.get("zaiToolStream"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                request_body["tool_stream"] = json!(true);
            }
        } else if self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresToolsWithToolHistory"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && has_tool_history(messages)
        {
            request_body["tools"] = json!([]);
        }

        apply_completions_cache_control(
            &mut request_body,
            cache_retention,
            supports_long_cache_retention,
            completions_uses_anthropic_cache_control(
                &self.provider,
                &self.model,
                self.compat.as_ref(),
            ),
        );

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
                &request_base_url,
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
        if let Some(priority) = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("vllmPriority"))
        {
            request_body["priority"] = priority.clone();
        }

        let thinking_level_map = model_record.and_then(|record| record.thinking_level_map.as_ref());
        let reasoning_level = options.reasoning.and_then(|requested| {
            clamp_completions_reasoning(requested, supports_reasoning, thinking_level_map)
        });
        let max_output_tokens = model_record.map(|record| record.max_output_tokens);
        apply_completions_reasoning_options(ApplyCompletionsReasoningOptionsParams {
            request_body: &mut request_body,
            provider: &self.provider,
            base_url: &request_base_url,
            compat: self.compat.as_ref(),
            supports_reasoning,
            thinking_level_map,
            reasoning_level,
            options,
            model_max_output_tokens: max_output_tokens,
        });

        if let Some(routing) = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("openRouterRouting"))
            .filter(|routing| is_truthy_json(routing))
        {
            request_body["provider"] = routing.clone();
        }
        if let Some(routing) = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("vercelGatewayRouting"))
            .and_then(Value::as_object)
        {
            let mut gateway = serde_json::Map::new();
            for key in ["only", "order"] {
                if let Some(value) = routing.get(key).filter(|value| is_truthy_json(value)) {
                    gateway.insert(key.to_owned(), value.clone());
                }
            }
            if !gateway.is_empty() {
                request_body["providerOptions"] = json!({"gateway": Value::Object(gateway)});
            }
        }

        if let Some(sampling_params) = &options.sampling_params {
            // Pi applies arbitrary request sampling values last, so they can
            // intentionally override the named fields above.
            for (name, value) in sampling_params {
                request_body[name] = value.clone();
            }
        }

        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "openai-completions".to_owned(),
            model: self.model.clone(),
        };
        crate::runtime::provider::request::apply_on_payload_hook(
            options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;
        super::cache_trace::request(options, &call_context, &request_body);

        let headers = completions_headers(CompletionsHeadersParams {
            provider: &self.provider,
            base_url: &request_base_url,
            model_headers: &self.model_headers,
            identity: options.identity.as_ref(),
            options,
            cache_retention,
            compat: self.compat.as_ref(),
            api_key,
            messages,
        })?;
        let body =
            serde_json::to_vec(&request_body).context("encode OpenAI Chat Completions request")?;
        let response = send_completions_request(
            &self.client,
            &format!("{request_base_url}/chat/completions"),
            &headers,
            &body,
            options,
        )
        .await?;
        let response = check_completions_response(response, options.signal.as_ref()).await?;
        if let Some(hook) = options.on_response.as_ref() {
            let metadata = response.metadata();
            hook(&metadata, &call_context).await?;
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text = String::new();
        let mut streamed_calls = Vec::<StreamedToolCall>::new();
        let mut finish_reason: Option<String> = None;
        let mut response_model = None;
        let mut content_order = Vec::<CompletionBlockOrder>::new();
        let mut rich_text: Option<String> = None;
        let mut rich_thinking: Option<String> = None;
        let mut active_reasoning_field: Option<&'static str> = None;
        let mut thinking_signature = None;
        let mut reasoning_opaque: Option<String> = None;
        let mut reasoning_details = Vec::<Value>::new();
        // Pi starts every assistant message with a zeroed usage record and
        // replaces it only when the provider emits usage data.
        let mut usage = Some(ProviderUsage::default());
        let mut response_id = None;
        let mut event_stream = CompletionsSseReader::new(response);
        let mut text_sink_error = false;
        let stream_result: Result<()> = async {
            while let Some(event) = event_stream.next_event(options.signal.as_ref()).await? {
                if event == "[DONE]" {
                    // The pinned OpenAI SDK ends iteration at the completion
                    // sentinel and ignores any frames the server sends afterward.
                    break;
                }

                let payload: Value = serde_json::from_str(&event)
                    .context("parse OpenAI Chat Completions stream chunk")?;
                if let Some(hook) = options.on_provider_stream_event.as_ref() {
                    hook(&payload, &call_context).await?;
                }
                if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
                    bail!("{}", provider_error_message(error));
                }
                let has_top_level_usage = payload.get("usage").is_some_and(is_truthy_json);
                if let Some(reported_usage) = payload
                    .get("usage")
                    .and_then(|usage| parse_chat_usage(usage, is_openrouter_model))
                {
                    usage = Some(reported_usage);
                }
                if response_id.is_none() {
                    response_id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned);
                }
                if response_model.is_none() {
                    response_model = payload
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|reported_model| {
                            !reported_model.is_empty() && *reported_model != self.model
                        })
                        .map(str::to_owned);
                }

                let Some(choice) = payload
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|choices| choices.first())
                else {
                    continue;
                };

                if let Some(reason) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                {
                    finish_reason = Some(reason.to_owned());
                }
                if !has_top_level_usage
                    && let Some(reported_usage) = choice
                        .get("usage")
                        .and_then(|usage| parse_chat_usage(usage, is_openrouter_model))
                {
                    // Some OpenAI-compatible providers put usage on each choice
                    // instead of the final top-level chunk.
                    usage = Some(reported_usage);
                }

                let Some(delta) = choice.get("delta") else {
                    continue;
                };

                // Pi processes reasoning before text, so a combined delta produces
                // the same ordered assistant blocks as its OpenAI adapter. Lock onto
                // the first non-empty reasoning field so gateways that emit alias
                // compatibility frames (`reasoning` alongside `reasoning_content`)
                // do not double the streamed thinking chain.
                const REASONING_FIELDS: [&str; 3] =
                    ["reasoning_content", "reasoning", "reasoning_text"];
                let candidate_fields: &[&'static str] = match active_reasoning_field {
                    Some(ref field) => std::slice::from_ref(field),
                    None => &REASONING_FIELDS,
                };
                for &field in candidate_fields {
                    let Some(fragment) = delta
                        .get(field)
                        .and_then(Value::as_str)
                        .filter(|fragment| !fragment.is_empty())
                    else {
                        continue;
                    };
                    if active_reasoning_field.is_none() {
                        active_reasoning_field = Some(field);
                        thinking_signature =
                            Some(if self.provider == "opencode-go" && field == "reasoning" {
                                "reasoning_content".to_owned()
                            } else {
                                field.to_owned()
                            });
                    }
                    if rich_thinking.is_none() {
                        rich_thinking = Some(String::new());
                        content_order.push(CompletionBlockOrder::Thinking);
                        on_stream_event(AssistantStreamEvent::ThinkingStart {
                            content_index: block_content_index(
                                &content_order,
                                &CompletionBlockOrder::Thinking,
                            )
                            .expect("thinking block was created before its first delta"),
                        })?;
                    }
                    rich_thinking
                        .as_mut()
                        .expect("thinking block was initialized")
                        .push_str(fragment);
                    on_stream_event(AssistantStreamEvent::ThinkingDelta {
                        content_index: block_content_index(
                            &content_order,
                            &CompletionBlockOrder::Thinking,
                        )
                        .expect("thinking block was created before its first delta"),
                        delta: fragment.to_owned(),
                    })?;
                    break;
                }

                if let Some(opaque) = delta
                    .get("reasoning_opaque")
                    .and_then(Value::as_str)
                    .filter(|opaque| !opaque.is_empty())
                {
                    if rich_thinking.is_none() {
                        rich_thinking = Some(String::new());
                        content_order.push(CompletionBlockOrder::Thinking);
                        on_stream_event(AssistantStreamEvent::ThinkingStart {
                            content_index: block_content_index(
                                &content_order,
                                &CompletionBlockOrder::Thinking,
                            )
                            .expect("thinking block was created before its first delta"),
                        })?;
                    }
                    reasoning_opaque = Some(opaque.to_owned());
                }

                if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                    for detail in details {
                        if append_openai_reasoning_detail(&mut reasoning_details, detail)
                            && rich_thinking.is_none()
                        {
                            rich_thinking = Some(String::new());
                            content_order.push(CompletionBlockOrder::Thinking);
                            on_stream_event(AssistantStreamEvent::ThinkingStart {
                                content_index: block_content_index(
                                    &content_order,
                                    &CompletionBlockOrder::Thinking,
                                )
                                .expect("thinking block was created before its first delta"),
                            })?;
                        }
                    }
                }

                if let Some(content) = delta.get("content") {
                    match content {
                        Value::String(fragment) if !fragment.is_empty() => {
                            text.push_str(fragment);
                            if rich_text.is_none() {
                                rich_text = Some(String::new());
                                content_order.push(CompletionBlockOrder::Text);
                                on_stream_event(AssistantStreamEvent::TextStart {
                                    content_index: block_content_index(
                                        &content_order,
                                        &CompletionBlockOrder::Text,
                                    )
                                    .expect("text block was created before its first delta"),
                                })?;
                            }
                            rich_text
                                .as_mut()
                                .expect("text block was initialized")
                                .push_str(fragment);
                            if let Err(error) = on_text(fragment) {
                                text_sink_error = true;
                                return Err(error);
                            }
                            on_stream_event(AssistantStreamEvent::TextDelta {
                                content_index: block_content_index(
                                    &content_order,
                                    &CompletionBlockOrder::Text,
                                )
                                .expect("text block was created before its first delta"),
                                delta: fragment.to_owned(),
                            })?;
                        }
                        Value::Null => {}
                        Value::String(_) => {}
                        other => {
                            bail!("unsupported OpenAI Chat Completions content delta: {other}");
                        }
                    }
                }

                if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tool_delta in tool_deltas {
                        let previous_call_count = streamed_calls.len();
                        let (call_position, appended_arguments) =
                            merge_tool_delta(&mut streamed_calls, tool_delta, &grammar_tools)?;
                        if streamed_calls.len() > previous_call_count {
                            content_order.push(CompletionBlockOrder::Tool(call_position));
                            // The block starts empty and receives this delta afterward,
                            // which is the argument state Pi reports with `toolcall_start`.
                            let call = &streamed_calls[call_position];
                            on_stream_event(AssistantStreamEvent::ToolCallStart {
                                content_index: block_content_index(
                                    &content_order,
                                    &CompletionBlockOrder::Tool(call_position),
                                )
                                .expect("tool block was created before its first delta"),
                                id: call.id.clone(),
                                name: call.name.clone(),
                                arguments: String::new(),
                            })?;
                        }
                        on_stream_event(AssistantStreamEvent::ToolCallDelta {
                            content_index: block_content_index(
                                &content_order,
                                &CompletionBlockOrder::Tool(call_position),
                            )
                            .expect("tool block was created before its first delta"),
                            delta: appended_arguments,
                        })?;
                    }
                }
            }
            Ok(())
        }
        .await;
        let stream_error = match stream_result {
            Ok(()) => None,
            Err(error) if text_sink_error => return Err(error),
            Err(error) => Some(error),
        };
        let mut error_message = stream_error.as_ref().map(|error| format!("{error:#}"));
        let aborted = options
            .signal
            .as_ref()
            .is_some_and(crate::runtime::CancellationToken::is_cancelled);
        if aborted {
            error_message = Some("OpenAI Chat Completions request was aborted".to_owned());
        }

        let supports_finish_reason = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsFinishReason"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut reason = if aborted {
            "aborted"
        } else if error_message.is_some() {
            "error"
        } else {
            match finish_reason.as_deref() {
                Some("stop" | "end") => "stop",
                Some("length") => "length",
                Some("tool_calls" | "function_call") => "toolUse",
                Some("content_filter") => {
                    error_message = Some("Provider finish_reason: content_filter".to_owned());
                    "error"
                }
                Some("network_error") => {
                    error_message = Some("Provider finish_reason: network_error".to_owned());
                    "error"
                }
                Some(other) => {
                    error_message = Some(format!("Provider finish_reason: {other}"));
                    "error"
                }
                None if !supports_finish_reason => {
                    if streamed_calls.is_empty() {
                        "stop"
                    } else {
                        "toolUse"
                    }
                }
                None => {
                    error_message = Some("Stream ended without finish_reason".to_owned());
                    "error"
                }
            }
        };

        // Pi creates each content block when its first delta arrives and keeps
        // that order, even when deltas for calls are interleaved.
        let mut tool_calls = Vec::with_capacity(streamed_calls.len());
        for call in streamed_calls {
            let (tool_call, error) = finish_tool_call_partial(call);
            if let Some(error) = error {
                error_message.get_or_insert(error);
                if !aborted {
                    reason = "error";
                }
            }
            tool_calls.push(tool_call);
        }
        let thinking_signature = if reasoning_details.is_empty() {
            reasoning_opaque.or(thinking_signature)
        } else {
            match serde_json::to_string(&reasoning_details) {
                Ok(signature) => Some(signature),
                Err(error) => {
                    error_message.get_or_insert_with(|| {
                        format!("serialize OpenAI reasoning details: {error}")
                    });
                    if !aborted {
                        reason = "error";
                    }
                    Some(String::new())
                }
            }
        };
        let mut content = Vec::with_capacity(content_order.len());
        for (content_index, part) in content_order.into_iter().enumerate() {
            match part {
                CompletionBlockOrder::Thinking => {
                    let final_thinking = rich_thinking.take().unwrap_or_default();
                    on_stream_event(AssistantStreamEvent::ThinkingEnd {
                        content_index,
                        content: final_thinking.clone(),
                    })?;
                    content.push(PiAssistantContent::Thinking(PiThinkingContent {
                        thinking: final_thinking,
                        thinking_signature: thinking_signature.clone(),
                        redacted: None,
                    }));
                }
                CompletionBlockOrder::Text => {
                    let final_text = rich_text.take().unwrap_or_default();
                    on_stream_event(AssistantStreamEvent::TextEnd {
                        content_index,
                        content: final_text.clone(),
                    })?;
                    content.push(PiAssistantContent::Text(PiTextContent {
                        text: final_text,
                        text_signature: None,
                    }));
                }
                CompletionBlockOrder::Tool(index) => {
                    let Some(call) = tool_calls.get(index) else {
                        error_message.get_or_insert_with(|| {
                            "OpenAI Chat Completions tool content index is invalid".to_owned()
                        });
                        if !aborted {
                            reason = "error";
                        }
                        continue;
                    };
                    on_stream_event(AssistantStreamEvent::ToolCallEnd {
                        content_index,
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.input.clone(),
                        arguments_error: call.arguments_error.clone(),
                    })?;
                    content.push(PiAssistantContent::ToolCall(PiToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.input.as_object().cloned().unwrap_or_default(),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: call.arguments_error.clone(),
                    }));
                }
            }
        }

        Ok(Completion {
            text,
            tool_calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(reason.to_owned()),
            response_id,
            content,
            response_model,
            raw_stop_reason: finish_reason,
            error_message,
            stream_error,
            ..Completion::default()
        })
    }
}

const OPENAI_SDK_DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 60_000;

enum CompletionsResponse {
    Reqwest(Response),
    Injected(ProviderHttpResponse),
}

impl CompletionsResponse {
    fn status(&self) -> u16 {
        match self {
            Self::Reqwest(response) => response.status().as_u16(),
            Self::Injected(response) => response.metadata.status,
        }
    }

    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Reqwest(response) => ProviderResponse {
                status: response.status().as_u16(),
                status_text: response.status().canonical_reason().map(str::to_owned),
                headers: response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
                    })
                    .collect(),
            },
            Self::Injected(response) => ProviderResponse {
                status: response.metadata.status,
                status_text: response.metadata.status_text.clone(),
                headers: response
                    .metadata
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect(),
            },
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            Self::Injected(response) => response
                .metadata
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone()),
        }
    }

    async fn next_chunk(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<Vec<u8>>> {
        let next = async {
            match self {
                Self::Reqwest(response) => response
                    .chunk()
                    .await
                    .context("read OpenAI Chat Completions stream")
                    .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
                Self::Injected(response) => {
                    response
                        .body
                        .next_streamed_chunk("OpenAI Chat Completions")
                        .await
                }
            }
        };
        match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("OpenAI Chat Completions request was aborted"),
                chunk = next => chunk,
            },
            None => next.await,
        }
    }

    async fn read_body_text(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<String> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk(signal).await? {
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

struct CompletionsRetryDelay {
    delay: Duration,
    requested_ms: Option<f64>,
}

async fn send_completions_request(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    body: &[u8],
    options: &ProviderRequestOptions,
) -> Result<CompletionsResponse> {
    let max_retries = options.max_retries.unwrap_or_default();
    let timeout = options
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(OPENAI_SDK_DEFAULT_TIMEOUT);
    let timeout_ms = options
        .timeout_ms
        .unwrap_or(OPENAI_SDK_DEFAULT_TIMEOUT.as_millis() as u64);
    let mut retry_index = 0;

    loop {
        if options
            .signal
            .as_ref()
            .is_some_and(crate::runtime::CancellationToken::is_cancelled)
        {
            bail!("OpenAI Chat Completions request was aborted");
        }

        let (attempt, retryable_send_error) = if let Some(transport) =
            options.http_transport.as_ref()
        {
            let mut wire_headers = std::collections::BTreeMap::new();
            for (name, value) in headers {
                wire_headers.insert(
                    name.as_str().to_owned(),
                    value
                        .to_str()
                        .with_context(|| format!("invalid OpenAI Chat Completions header {name}"))?
                        .to_owned(),
                );
            }
            let request = ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: url.to_owned(),
                headers: wire_headers,
                body: Some(body.to_vec()),
                timeout_ms: Some(timeout_ms),
            };
            let send = transport.send(request);
            let send_result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("OpenAI Chat Completions request was aborted"),
                    result = tokio::time::timeout(timeout, send) => match result {
                        Ok(result) => result,
                        Err(_) => Err(anyhow::anyhow!("OpenAI Chat Completions request timed out")),
                    },
                },
                None => match tokio::time::timeout(timeout, send).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("OpenAI Chat Completions request timed out")),
                },
            };
            (send_result.map(CompletionsResponse::Injected), true)
        } else {
            let send = client
                .post(url)
                .headers(headers.clone())
                .body(body.to_vec())
                .send();
            let send = await_streaming_response(send, Some(timeout), "OpenAI Chat Completions");
            let send_result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("OpenAI Chat Completions request was aborted"),
                    result = send => result,
                },
                None => send.await,
            };
            match send_result {
                Ok(response) => (Ok(CompletionsResponse::Reqwest(response)), false),
                Err((error, retryable)) => (Err(error), retryable),
            }
        };

        match attempt {
            Ok(mut response) => {
                if is_retryable_completions_response(&response) && retry_index < max_retries {
                    let retry_delay = completions_retry_delay(&response, retry_index);
                    if let Some(requested_ms) = retry_delay.requested_ms {
                        let max_delay_ms = options
                            .max_retry_delay_ms
                            .unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
                        if max_delay_ms > 0 && requested_ms > max_delay_ms as f64 {
                            let status = response.status();
                            let body = response.read_body_text(options.signal.as_ref()).await?;
                            let provider_error = format_completions_http_error(status, &body);
                            bail!(
                                "Server requested {}s retry delay (max: {}s). {provider_error}",
                                (requested_ms / 1000.0).ceil() as u64,
                                max_delay_ms.div_ceil(1000)
                            );
                        }
                    }
                    retry_index += 1;
                    retry::sleep_unless_aborted(
                        retry_delay.delay,
                        options.signal.as_ref(),
                        COMPLETIONS_ABORTED,
                    )
                    .await?;
                    continue;
                }
                return Ok(response);
            }
            Err(_) if retryable_send_error && retry_index < max_retries => {
                let delay = retry::backoff_delay(retry_index);
                retry_index += 1;
                retry::sleep_unless_aborted(delay, options.signal.as_ref(), COMPLETIONS_ABORTED)
                    .await?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_retryable_completions_response(response: &CompletionsResponse) -> bool {
    // The OpenAI SDK only retries API errors. A successful response remains
    // successful even if a proxy adds an x-should-retry header.
    if (200..300).contains(&response.status()) {
        return false;
    }
    match response.header("x-should-retry").as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => matches!(response.status(), 408 | 409 | 429) || response.status() >= 500,
    }
}

fn completions_retry_delay(
    response: &CompletionsResponse,
    retry_index: u32,
) -> CompletionsRetryDelay {
    let requested_ms = response
        .header("retry-after-ms")
        .and_then(|value| parse_float_prefix(&value))
        .filter(|value| value.is_finite())
        .or_else(|| {
            response.header("retry-after").and_then(|value| {
                let seconds = parse_float_prefix(&value);
                let delay_ms = match seconds {
                    Some(seconds) => seconds * 1000.0,
                    None => retry::http_date_delay_ms(value.trim())?,
                };
                delay_ms.is_finite().then_some(delay_ms)
            })
        });
    if let Some(requested_ms) = requested_ms {
        CompletionsRetryDelay {
            delay: Duration::from_millis(requested_ms.max(0.0).ceil() as u64),
            requested_ms: Some(requested_ms),
        }
    } else {
        CompletionsRetryDelay {
            delay: retry::backoff_delay(retry_index),
            requested_ms: None,
        }
    }
}

/// Match JavaScript `Number.parseFloat` prefix parsing from Pi's retry helper.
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

struct CompletionsSseReader {
    response: CompletionsResponse,
    framer: SseFramer,
}

impl CompletionsSseReader {
    fn new(response: CompletionsResponse) -> Self {
        Self {
            response,
            framer: SseFramer::new(SseFraming::AnyLineEndingDeferredCr),
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<String>> {
        loop {
            if let Some(frame) = self.framer.next_frame() {
                if let Some(data) = completions_sse_frame_data(&frame) {
                    return Ok(Some(data));
                }
                continue;
            }
            if self.framer.is_finished() {
                // A final event may arrive without its closing blank line.
                return Ok(self
                    .framer
                    .take_remaining()
                    .and_then(|frame| completions_sse_frame_data(&frame)));
            }
            match self.response.next_chunk(signal).await? {
                Some(chunk) => self.framer.push(&chunk)?,
                None => self.framer.finish(),
            }
        }
    }
}

fn completions_sse_frame_data(frame: &str) -> Option<String> {
    join_data_lines(
        data_line_values(frame.strip_prefix('\u{feff}').unwrap_or(frame))
            .map(|line| line.strip_prefix(' ').unwrap_or(line)),
    )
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
        ToolChoice::Any | ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({
            "type": "function",
            "function": {"name": name}
        }),
    }
}

struct ApplyCompletionsReasoningOptionsParams<'a> {
    request_body: &'a mut Value,
    provider: &'a str,
    base_url: &'a str,
    compat: Option<&'a Value>,
    supports_reasoning: bool,
    thinking_level_map: Option<&'a BTreeMap<String, Option<String>>>,
    reasoning_level: Option<&'static str>,
    options: &'a ProviderRequestOptions,
    model_max_output_tokens: Option<u64>,
}

fn apply_completions_reasoning_options(params: ApplyCompletionsReasoningOptionsParams<'_>) {
    let ApplyCompletionsReasoningOptionsParams {
        request_body,
        provider,
        base_url,
        compat,
        supports_reasoning,
        thinking_level_map,
        reasoning_level,
        options,
        model_max_output_tokens,
    } = params;
    let thinking_format = compat
        .and_then(|compat| compat.get("thinkingFormat"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| detected_thinking_format(provider, base_url));
    let supports_reasoning_effort = compat
        .and_then(|compat| compat.get("supportsReasoningEffort"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| detected_reasoning_effort_support(provider, base_url));
    let mapped_effort = reasoning_level.and_then(|level| {
        thinking_level_map
            .and_then(|map| map.get(level))
            .and_then(Option::as_deref)
            .or(Some(level))
    });
    let thinking_budget = reasoning_level
        .and_then(|level| {
            let requested_budget =
                thinking_budget_for_level(level, options.thinking_budgets.as_ref());
            let ceiling = request_body
                .get("max_tokens")
                .or_else(|| request_body.get("max_completion_tokens"))
                .and_then(Value::as_u64)
                .or(model_max_output_tokens)?;
            Some(requested_budget.min(ceiling.saturating_sub(1024).min(u64::from(u32::MAX)) as u32))
        })
        .filter(|budget| *budget > 0);

    if supports_reasoning {
        match thinking_format {
            "zai" => {
                request_body["thinking"] = if reasoning_level.is_some() {
                    json!({"type": "enabled", "clear_thinking": false})
                } else {
                    json!({"type": "disabled"})
                };
                if reasoning_level.is_some()
                    && supports_reasoning_effort
                    && let Some(effort) = mapped_effort
                {
                    request_body["reasoning_effort"] = json!(effort);
                }
            }
            "qwen" => {
                request_body["enable_thinking"] = json!(reasoning_level.is_some());
                if reasoning_level.is_some()
                    && supports_reasoning_effort
                    && let Some(effort) = mapped_effort
                {
                    request_body["reasoning_effort"] = json!(effort);
                }
            }
            "qwen-chat-template" => {
                request_body["chat_template_kwargs"] = json!({
                    "enable_thinking": reasoning_level.is_some(),
                    "preserve_thinking": true
                });
            }
            "chat-template" => {
                if let Some(values) = resolve_chat_template_values(
                    compat.and_then(|compat| compat.get("chatTemplateKwargs")),
                    reasoning_level,
                    thinking_level_map,
                    thinking_budget,
                ) {
                    request_body["chat_template_kwargs"] = values;
                }
            }
            "baseten" => {
                if let Some(values) = resolve_chat_template_values(
                    compat.and_then(|compat| compat.get("chatTemplateArgs")),
                    reasoning_level,
                    thinking_level_map,
                    thinking_budget,
                ) {
                    request_body["chat_template_args"] = values;
                }
                if supports_reasoning_effort
                    && let Some(effort) =
                        resolve_template_effort(reasoning_level, thinking_level_map)
                {
                    request_body["reasoning_effort"] = json!(effort);
                }
            }
            // `ant-ling` is a deprecated alias for the `deepseek` thinking format.
            "deepseek" | "ant-ling" => {
                if reasoning_level.is_some() {
                    request_body["thinking"] = json!({"type": "enabled"});
                } else if !thinking_level_map
                    .and_then(|map| map.get("off"))
                    .is_some_and(Option::is_none)
                {
                    request_body["thinking"] = json!({"type": "disabled"});
                }
                if reasoning_level.is_some()
                    && supports_reasoning_effort
                    && let Some(effort) = mapped_effort
                {
                    request_body["reasoning_effort"] = json!(effort);
                }
            }
            "openrouter" => {
                if let Some(effort) = mapped_effort {
                    request_body["reasoning"] = json!({"effort": effort});
                } else if !thinking_level_map
                    .and_then(|map| map.get("off"))
                    .is_some_and(Option::is_none)
                {
                    let off = thinking_level_map
                        .and_then(|map| map.get("off"))
                        .and_then(Option::as_deref)
                        .unwrap_or("none");
                    request_body["reasoning"] = json!({"effort": off});
                }
            }
            "together" => {
                request_body["reasoning"] = json!({"enabled": reasoning_level.is_some()});
                if reasoning_level.is_some()
                    && supports_reasoning_effort
                    && let Some(effort) = mapped_effort
                {
                    request_body["reasoning_effort"] = json!(effort);
                }
            }
            "string-thinking" => {
                if let Some(effort) = mapped_effort {
                    request_body["thinking"] = json!(effort);
                } else if !thinking_level_map
                    .and_then(|map| map.get("off"))
                    .is_some_and(Option::is_none)
                {
                    let off = thinking_level_map
                        .and_then(|map| map.get("off"))
                        .and_then(Option::as_deref)
                        .unwrap_or("none");
                    request_body["thinking"] = json!(off);
                }
            }
            // The default and explicit "openai" formats use reasoning_effort.
            _ => {
                if let Some(effort) = mapped_effort.filter(|_| supports_reasoning_effort) {
                    request_body["reasoning_effort"] = json!(effort);
                } else if supports_reasoning_effort
                    && let Some(off) = thinking_level_map
                        .and_then(|map| map.get("off"))
                        .and_then(Option::as_deref)
                {
                    request_body["reasoning_effort"] = json!(off);
                }
            }
        }
    }

    let thinking_token_budget_field = compat
        .and_then(|compat| compat.get("thinkingTokenBudgetField"))
        .and_then(Value::as_str)
        .or_else(|| {
            compat
                .and_then(|compat| compat.get("supportsThinkingTokenBudget"))
                .and_then(Value::as_bool)
                .filter(|enabled| *enabled)
                .map(|_| "thinking_token_budget")
        });
    if let (Some(field), Some(budget)) = (thinking_token_budget_field, thinking_budget)
        && budget > 0
    {
        request_body[field] = json!(budget);
    }
}

fn clamp_completions_reasoning(
    requested: ThinkingLevel,
    model_supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> Option<&'static str> {
    if !model_supports_reasoning {
        return None;
    }
    if requested == ThinkingLevel::Persistent {
        if matches!(
            thinking_level_map.and_then(|map| map.get("persistent")),
            Some(Some(_))
        ) {
            return Some("persistent");
        }
        return clamp_completions_reasoning(
            ThinkingLevel::Medium,
            model_supports_reasoning,
            thinking_level_map,
        );
    }
    let levels = ["minimal", "low", "medium", "high", "xhigh", "max"];
    let requested_key = thinking_level_key(requested);
    let requested_index = levels.iter().position(|level| *level == requested_key)?;
    let is_supported = |level: &str| match thinking_level_map.and_then(|map| map.get(level)) {
        Some(None) => false,
        Some(Some(_)) => true,
        None => !matches!(level, "xhigh" | "max"),
    };
    levels
        .iter()
        .skip(requested_index)
        .copied()
        .find(|level| is_supported(level))
        .or_else(|| {
            levels[..requested_index]
                .iter()
                .rev()
                .copied()
                .find(|level| is_supported(level))
        })
}

fn thinking_level_key(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

fn thinking_budget_for_level(
    level: &str,
    budgets: Option<&crate::runtime::ThinkingBudgets>,
) -> u32 {
    let (level, default) = match level {
        "minimal" => ("minimal", 1_024),
        "low" => ("low", 2_048),
        "medium" => ("medium", 8_192),
        "high" | "xhigh" | "max" => ("high", 16_384),
        _ => return 0,
    };
    budgets
        .and_then(|budgets| match level {
            "minimal" => budgets.minimal,
            "low" => budgets.low,
            "medium" => budgets.medium,
            "high" => budgets.high,
            _ => None,
        })
        .unwrap_or(default)
}

fn resolve_template_effort<'a>(
    reasoning_level: Option<&'static str>,
    thinking_level_map: Option<&'a BTreeMap<String, Option<String>>>,
) -> Option<&'a str> {
    match reasoning_level {
        Some(level) => thinking_level_map
            .and_then(|map| map.get(level))
            .and_then(Option::as_deref)
            .or(Some(level)),
        None => thinking_level_map
            .and_then(|map| map.get("off"))
            .and_then(Option::as_deref),
    }
}

fn resolve_chat_template_values(
    configured: Option<&Value>,
    reasoning_level: Option<&str>,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    thinking_budget: Option<u32>,
) -> Option<Value> {
    let configured = configured?.as_object()?;
    let mut resolved = serde_json::Map::new();
    for (name, value) in configured {
        if let Some(template) = value.as_object() {
            if reasoning_level.is_none()
                && template
                    .get("omitWhenOff")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                continue;
            }
            let variable = template.get("$var").and_then(Value::as_str);
            let resolved_value = match variable {
                Some("thinking.enabled") => Some(json!(reasoning_level.is_some())),
                Some("thinking.effort") => {
                    resolve_chat_template_effort(reasoning_level, thinking_level_map)
                        .map(|effort| json!(effort))
                }
                Some("thinking.budget") => thinking_budget.map(|budget| json!(budget)),
                // Pi treats any object without a recognized $var as an
                // effort template too. An explicit null mapping suppresses
                // the field; only a missing mapping falls back to the level.
                _ => resolve_chat_template_effort(reasoning_level, thinking_level_map)
                    .map(|effort| json!(effort)),
            };
            if let Some(value) = resolved_value {
                resolved.insert(name.clone(), value);
            }
        } else {
            resolved.insert(name.clone(), value.clone());
        }
    }
    (!resolved.is_empty()).then_some(Value::Object(resolved))
}

fn resolve_chat_template_effort<'a>(
    reasoning_level: Option<&'a str>,
    thinking_level_map: Option<&'a BTreeMap<String, Option<String>>>,
) -> Option<&'a str> {
    match reasoning_level {
        Some(level) => match thinking_level_map.and_then(|map| map.get(level)) {
            Some(Some(effort)) => Some(effort),
            Some(None) => None,
            None => Some(level),
        },
        None => thinking_level_map
            .and_then(|map| map.get("off"))
            .and_then(Option::as_deref),
    }
}

fn detected_thinking_format(provider: &str, base_url: &str) -> &'static str {
    let original_provider = provider;
    let original_base_url = base_url;
    let provider = provider.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    let is_zai = provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    if provider == "deepseek" || base_url.contains("deepseek.com") {
        "deepseek"
    } else if is_zai {
        "zai"
    } else if provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz")
    {
        "together"
    } else if provider == "ant-ling" || base_url.contains("api.ant-ling.com") {
        "deepseek"
    } else if original_provider == "openrouter" || original_base_url.contains("openrouter.ai") {
        "openrouter"
    } else {
        "openai"
    }
}

fn detected_reasoning_effort_support(provider: &str, base_url: &str) -> bool {
    let provider = provider.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    let is_grok = provider == "xai" || base_url.contains("api.x.ai");
    let is_zai = provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    let is_moonshot = provider == "moonshotai"
        || provider == "moonshotai-cn"
        || base_url.contains("api.moonshot.");
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_cloudflare_ai_gateway =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    !(is_grok
        || is_zai
        || is_moonshot
        || is_together
        || is_cloudflare_ai_gateway
        || is_nvidia
        || is_ant_ling)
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

fn resolve_completions_base_url(
    provider: &str,
    base_url: &str,
    options: &ProviderRequestOptions,
) -> Result<String> {
    match provider {
        "azure" => resolve_azure_completions_base_url(base_url, options),
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
            // Pi's cloudflareStreams wrapper substitutes only resolved provider
            // env values and leaves unresolved placeholders intact.
            let mut resolved = base_url.to_owned();
            if let Some(env) = options.env.as_ref() {
                for name in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
                    if let Some(value) = env.get(name) {
                        resolved = resolved.replace(&format!("{{{name}}}"), value);
                    }
                }
            }
            Ok(resolved)
        }
        _ => Ok(base_url.to_owned()),
    }
}

fn resolve_azure_completions_base_url(
    model_base_url: &str,
    options: &ProviderRequestOptions,
) -> Result<String> {
    let configured_base_url = completions_provider_env_value(options, "AZURE_OPENAI_BASE_URL");
    let resource_base_url = completions_provider_env_value(options, "AZURE_OPENAI_RESOURCE_NAME")
        .map(|resource| format!("https://{resource}.openai.azure.com/openai/v1"));
    // Provider construction assigns the ordinary OpenAI default endpoint when
    // Azure has no catalog endpoint. Pi instead leaves model.baseUrl undefined
    // and errors until the request supplies an Azure endpoint.
    let model_base_url =
        (!is_openai_default_base_url(model_base_url)).then(|| model_base_url.to_owned());
    let base_url = configured_base_url
        .or(resource_base_url)
        .or(model_base_url)
        .context("Azure OpenAI base URL is required. Set AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME, or provide a model base URL.")?;
    normalize_azure_completions_base_url(&base_url)
}

fn completions_provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|env| env.get(name))
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .or_else(|| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

fn is_openai_default_base_url(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        url.host_str() == Some("api.openai.com") && url.path().trim_end_matches('/') == "/v1"
    })
}

fn normalize_azure_completions_base_url(base_url: &str) -> Result<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let mut url = reqwest::Url::parse(trimmed)
        .with_context(|| format!("Invalid Azure OpenAI base URL: {base_url}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Azure OpenAI base URL must use http or https");
    }

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = url.path().trim_end_matches('/');
    let is_azure_host = host.ends_with(".openai.azure.com")
        || host.ends_with(".cognitiveservices.azure.com")
        || host.ends_with(".ai.azure.com");
    if is_azure_host
        && (path.is_empty() || path == "/" || path == "/openai" || path == "/openai/v1/responses")
    {
        url.set_path("/openai/v1");
        url.set_query(None);
    }
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

fn resolve_azure_completions_deployment(model: &str, options: &ProviderRequestOptions) -> String {
    let Some(deployment_map) =
        completions_provider_env_value(options, "AZURE_OPENAI_DEPLOYMENT_NAME_MAP")
    else {
        return model.to_owned();
    };
    let mut deployment = None;
    for entry in deployment_map.split(',') {
        let Some((model_id, deployment_name)) = entry.trim().split_once('=') else {
            continue;
        };
        if model_id.trim() == model && !deployment_name.trim().is_empty() {
            // Pi applies the map in order, so a later duplicate wins.
            deployment = Some(deployment_name.trim().to_owned());
        }
    }
    deployment.unwrap_or_else(|| model.to_owned())
}

struct CompletionsHeadersParams<'a> {
    provider: &'a str,
    base_url: &'a str,
    model_headers: &'a HeaderMap,
    identity: Option<&'a ClientIdentity>,
    options: &'a ProviderRequestOptions,
    cache_retention: CacheRetention,
    compat: Option<&'a Value>,
    api_key: &'a str,
    messages: &'a [Message],
}

fn completions_headers(params: CompletionsHeadersParams<'_>) -> Result<HeaderMap> {
    let CompletionsHeadersParams {
        provider,
        base_url,
        model_headers,
        identity,
        options,
        cache_retention,
        compat,
        api_key,
        messages,
    } = params;
    let mut headers = HeaderMap::new();
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let is_opencode = matches!(provider, "opencode" | "opencode-go") || host == "opencode.ai";
    insert_completions_header(
        &mut headers,
        USER_AGENT.as_str(),
        &format_user_agent(identity),
    )?;
    insert_completions_header(&mut headers, ACCEPT.as_str(), "text/event-stream")?;
    insert_completions_header(&mut headers, CONTENT_TYPE.as_str(), "application/json")?;
    if !api_key.is_empty() {
        // Azure Chat Completions is dispatched through Pi's OpenAI-compatible
        // adapter, whose OpenAI client sends Bearer auth. Pi reserves Azure's
        // `api-key` header for the Azure Responses adapter.
        insert_completions_header(
            &mut headers,
            AUTHORIZATION.as_str(),
            &format!("Bearer {api_key}"),
        )?;
    }

    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        if is_openrouter(provider, base_url) {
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
        } else if is_opencode {
            insert_completions_header(&mut headers, "x-opencode-client", &attribution.name)?;
        }
    }

    for (name, value) in model_headers {
        headers.insert(name.clone(), value.clone());
    }

    // Pi's OpenCode provider wrapper adds this routing header for both
    // OpenCode APIs. A request-level override takes precedence, including an
    // explicit removal; otherwise the session ID replaces any model default.
    let has_opencode_session_override = options.headers.as_ref().is_some_and(|overrides| {
        overrides
            .keys()
            .any(|name| name.eq_ignore_ascii_case("x-opencode-session"))
    });
    if is_opencode
        && !has_opencode_session_override
        && let Some(session_id) = options.session_id.as_deref()
    {
        insert_completions_header(&mut headers, "x-opencode-session", session_id)?;
    }

    if provider == "github-copilot" {
        let initiator = match messages.last() {
            Some(
                Message::User(_)
                | Message::UserAt { .. }
                | Message::UserWithImages { .. }
                | Message::Developer { .. }
                | Message::Notification { .. }
                | Message::Archived(_),
            )
            | None => "user",
            Some(Message::Assistant { .. } | Message::ToolResult { .. }) => "agent",
        };
        insert_completions_header(&mut headers, "X-Initiator", initiator)?;
        insert_completions_header(&mut headers, "Openai-Intent", "conversation-edits")?;
        if messages
            .iter()
            .any(|message| matches!(message, Message::UserWithImages { images, .. } if !images.is_empty()))
        {
            insert_completions_header(&mut headers, "Copilot-Vision-Request", "true")?;
        }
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
    let vanora_retention = options
        .env
        .as_ref()
        .and_then(|env| env.get("VANORA_CACHE_RETENTION"))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| {
            std::env::var("VANORA_CACHE_RETENTION")
                .ok()
                .filter(|value| !value.is_empty())
        });
    if let Some(retention) = vanora_retention.as_deref() {
        return match retention {
            "none" => CacheRetention::None,
            "long" => CacheRetention::Long,
            _ => CacheRetention::Short,
        };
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
    provider == "openrouter" || base_url.contains("openrouter.ai")
}

fn has_tool_history(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::ToolResult { .. } => true,
        Message::Assistant { tool_calls, .. } => !tool_calls.is_empty(),
        Message::User(_)
        | Message::UserAt { .. }
        | Message::UserWithImages { .. }
        | Message::Developer { .. }
        | Message::Notification { .. }
        | Message::Archived(_) => false,
    })
}

fn supports_store(provider: &str, base_url: &str, compat: Option<&Value>) -> bool {
    if let Some(value) = compat
        .and_then(|compat| compat.get("supportsStore"))
        .and_then(Value::as_bool)
    {
        return value;
    }
    !is_nonstandard_completions_provider(provider, base_url)
}

fn supports_developer_role(provider: &str, base_url: &str, compat: Option<&Value>) -> bool {
    if let Some(value) = compat
        .and_then(|compat| compat.get("supportsDeveloperRole"))
        .and_then(Value::as_bool)
    {
        return value;
    }
    // The developer role is OpenAI's. Other hosts' chat templates often reject
    // it, and every host accepts system.
    provider.eq_ignore_ascii_case("openai")
        || base_url.to_ascii_lowercase().contains("api.openai.com")
}

fn is_nonstandard_completions_provider(provider: &str, base_url: &str) -> bool {
    let provider = provider.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    provider == "nvidia"
        || base_url.contains("integrate.api.nvidia.com")
        || provider == "cerebras"
        || base_url.contains("cerebras.ai")
        || provider == "xai"
        || base_url.contains("api.x.ai")
        || provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz")
        || base_url.contains("chutes.ai")
        || provider == "deepseek"
        || base_url.contains("deepseek.com")
        || provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn")
        || provider == "moonshotai"
        || provider == "moonshotai-cn"
        || base_url.contains("api.moonshot.")
        || provider == "opencode"
        || base_url.contains("opencode.ai")
        || provider == "cloudflare-workers-ai"
        || base_url.contains("api.cloudflare.com")
        || provider == "cloudflare-ai-gateway"
        || base_url.contains("gateway.ai.cloudflare.com")
        || provider == "ant-ling"
        || base_url.contains("api.ant-ling.com")
}

fn completions_uses_anthropic_cache_control(
    provider: &str,
    model: &str,
    compat: Option<&Value>,
) -> bool {
    if let Some(format) = compat
        .and_then(|compat| compat.get("cacheControlFormat"))
        .and_then(Value::as_str)
    {
        return format == "anthropic";
    }
    provider == "openrouter" && model.starts_with("anthropic/")
}

fn apply_completions_cache_control(
    request_body: &mut Value,
    retention: CacheRetention,
    supports_long_retention: bool,
    enabled: bool,
) {
    if !enabled || retention == CacheRetention::None {
        return;
    }
    let cache_control = if retention == CacheRetention::Long && supports_long_retention {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    };

    if let Some(messages) = request_body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
    {
        if let Some(system_message) = messages.iter_mut().find(|message| {
            matches!(
                message.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
        }) {
            let _ = add_completions_cache_control_to_message(system_message, &cache_control);
        }
        for message in messages.iter_mut().rev() {
            if matches!(
                message.get("role").and_then(Value::as_str),
                Some("user" | "assistant" | "tool")
            ) && add_completions_cache_control_to_message(message, &cache_control)
            {
                break;
            }
        }
    }
    if let Some(last_tool) = request_body
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .and_then(|tools| tools.last_mut())
    {
        last_tool["cache_control"] = cache_control;
    }
}

fn add_completions_cache_control_to_message(message: &mut Value, cache_control: &Value) -> bool {
    let Some(content) = message.get_mut("content") else {
        return false;
    };
    match content {
        Value::String(text) if !text.is_empty() => {
            *content = json!([{
                "type": "text",
                "text": std::mem::take(text),
                "cache_control": cache_control
            }]);
            true
        }
        Value::Array(parts) => {
            let Some(text_part) = parts
                .iter_mut()
                .rev()
                .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            else {
                return false;
            };
            text_part["cache_control"] = cache_control.clone();
            true
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {
            false
        }
    }
}

fn is_truthy_json(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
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

/// Match the whitespace set used by JavaScript `String.trim` in pi-ai.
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

fn replay_assistant_content(
    text: &str,
    tool_calls: &[ToolCall],
    replay: Option<&crate::runtime::model::PiAssistantMessage>,
    provider: &str,
    api: &str,
    model: &str,
) -> Vec<PiAssistantContent> {
    let Some(replay) = replay.filter(|replay| !replay.content.is_empty()) else {
        let mut content = Vec::with_capacity(tool_calls.len() + usize::from(!text.is_empty()));
        if !text.is_empty() {
            content.push(PiAssistantContent::Text(PiTextContent {
                text: text.to_owned(),
                text_signature: None,
            }));
        }
        content.extend(tool_calls.iter().map(|call| {
            PiAssistantContent::ToolCall(PiToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.input.as_object().cloned().unwrap_or_default(),
                thought_signature: None,
                namespace: None,
                arguments_error: call.arguments_error.clone(),
            })
        }));
        return content;
    };

    let same_source = replay.provider == provider && replay.api == api && replay.model == model;
    replay
        .content
        .iter()
        .filter_map(|block| match block {
            PiAssistantContent::Thinking(thinking) => {
                if !same_source
                    || (thinking.redacted != Some(true)
                        && thinking.thinking_signature.is_none()
                        && thinking
                            .thinking
                            .trim_matches(is_ecmascript_whitespace)
                            .is_empty())
                {
                    None
                } else {
                    Some(PiAssistantContent::Thinking(thinking.clone()))
                }
            }
            PiAssistantContent::Text(text) => {
                let mut text = text.clone();
                if !same_source {
                    text.text_signature = None;
                }
                Some(PiAssistantContent::Text(text))
            }
            PiAssistantContent::ToolCall(call) => {
                let mut call = call.clone();
                if !same_source {
                    call.thought_signature = None;
                }
                Some(PiAssistantContent::ToolCall(call))
            }
        })
        .collect()
}

fn assistant_turn_is_incomplete(
    stop_reason: Option<&str>,
    replay: Option<&crate::runtime::model::PiAssistantMessage>,
) -> bool {
    matches!(stop_reason, Some("error" | "aborted"))
        || replay.is_some_and(|replay| {
            matches!(
                replay.stop_reason,
                crate::runtime::model::PiStopReason::Error
                    | crate::runtime::model::PiStopReason::Aborted
            )
        })
}

fn parse_openai_reasoning_details(signature: Option<&str>) -> Option<Vec<Value>> {
    let details = serde_json::from_str::<Value>(signature?).ok()?;
    let details = details.as_array()?;
    if details.is_empty() || !details.iter().all(is_openai_reasoning_detail) {
        return None;
    }
    Some(details.clone())
}

fn parse_legacy_encrypted_reasoning_detail(signature: Option<&str>) -> Option<Value> {
    let detail = serde_json::from_str::<Value>(signature?).ok()?;
    (is_openai_reasoning_detail(&detail)
        && detail.get("type").and_then(Value::as_str) == Some("reasoning.encrypted")
        && detail
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
        && detail
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|data| !data.is_empty()))
    .then_some(detail)
}

fn is_openai_reasoning_detail(detail: &Value) -> bool {
    let Some(object) = detail.as_object() else {
        return false;
    };
    if object
        .get("id")
        .is_some_and(|id| !id.is_null() && !id.is_string())
        || object
            .get("format")
            .is_some_and(|format| !format.is_string())
        || object.get("index").is_some_and(|index| !index.is_number())
    {
        return false;
    }
    match object.get("type").and_then(Value::as_str) {
        Some("reasoning.summary") => object.get("summary").is_some_and(Value::is_string),
        Some("reasoning.encrypted") => object.get("data").is_some_and(Value::is_string),
        Some("reasoning.text") => object.get("text").is_some_and(Value::is_string),
        _ => false,
    }
}

/// Apply Pi's transcript repair rules that fit the current text-only message contract.
fn transform_transcript(messages: &[Message], provider: &str, model: &str) -> Vec<Message> {
    // Pi normalizes Responses API tool-call IDs before replaying them through
    // Chat Completions. The matching tool-result ID must use the same mapping.
    let mut normalized_messages = messages.to_vec();
    let mut normalized_tool_call_ids = HashMap::<String, String>::new();
    for message in &mut normalized_messages {
        if let Message::Assistant {
            tool_calls, replay, ..
        } = message
        {
            // Pi rewrites tool-call IDs only for turns produced by another model
            // (packages/ai/src/api/transform-messages.ts:157).
            let same_source = replay.as_ref().is_some_and(|replay| {
                replay.provider == provider
                    && replay.api == "openai-completions"
                    && replay.model == model
            });
            if !same_source {
                for call in tool_calls {
                    let normalized_id = normalize_completions_tool_call_id(&call.id, provider);
                    if normalized_id != call.id {
                        normalized_tool_call_ids.insert(call.id.clone(), normalized_id.clone());
                        call.id = normalized_id;
                    }
                }
                if let Some(replay) = replay {
                    for block in &mut replay.content {
                        if let PiAssistantContent::ToolCall(call) = block {
                            let normalized_id =
                                normalize_completions_tool_call_id(&call.id, provider);
                            if normalized_id != call.id {
                                normalized_tool_call_ids
                                    .insert(call.id.clone(), normalized_id.clone());
                                call.id = normalized_id;
                            }
                        }
                    }
                }
            }
        }
    }
    if !normalized_tool_call_ids.is_empty() {
        for message in &mut normalized_messages {
            if let Message::ToolResult { id, .. } = message
                && let Some(normalized_id) = normalized_tool_call_ids.get(id)
            {
                *id = normalized_id.clone();
            }
        }
    }

    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<String>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();
    let mut dropped_tool_call_ids = HashSet::<String>::new();
    let mut after_dropped_assistant = false;

    for message in &normalized_messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                replay,
                text,
                ..
            } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if assistant_turn_is_incomplete(stop_reason.as_deref(), replay.as_deref()) {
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
                let calls = replay_assistant_content(
                    text,
                    tool_calls,
                    replay.as_deref(),
                    provider,
                    "openai-completions",
                    model,
                );
                let call_ids = calls
                    .iter()
                    .filter_map(|block| match block {
                        PiAssistantContent::ToolCall(call) => Some(call.id.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if !call_ids.is_empty() {
                    for id in &call_ids {
                        dropped_tool_call_ids.remove(id.as_str());
                    }
                    pending_tool_calls = call_ids;
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                {
                    continue;
                }
                existing_tool_result_ids.insert(id.clone());
                result.push(message.clone());
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. }
            | Message::Notification { .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                result.push(message.clone());
            }
            Message::Archived(_) => {}
        }
    }
    close_pending_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    result
}

fn normalize_completions_tool_call_id(id: &str, provider: &str) -> String {
    if let Some((call_id, item_id)) = id.split_once('|') {
        let call_id = sanitize_completions_tool_call_id_part(call_id);
        let item_id = sanitize_completions_tool_call_id_part(item_id);
        let combined = if item_id.is_empty() {
            call_id.clone()
        } else {
            format!("{call_id}_{item_id}")
        };
        if combined.len() <= 40 {
            return combined;
        }
        let hash = completions_short_hash(id)
            .chars()
            .take(8)
            .collect::<String>();
        let prefix_length = 40_usize.saturating_sub(hash.len() + 1).max(1);
        return format!(
            "{}_{}",
            call_id.chars().take(prefix_length).collect::<String>(),
            hash
        );
    }

    if provider == "openai" && id.encode_utf16().count() > 40 {
        // OpenAI tool call IDs are ASCII in practice. Count UTF-16 units to
        // match Pi's JavaScript slice behavior for valid non-ASCII IDs too.
        let mut units = Vec::with_capacity(40);
        for unit in id.encode_utf16().take(40) {
            units.push(unit);
        }
        return String::from_utf16_lossy(&units);
    }
    id.to_owned()
}

fn sanitize_completions_tool_call_id_part(value: &str) -> String {
    value
        .encode_utf16()
        .map(|unit| {
            let byte = unit as u8;
            if unit <= 0x7f && (byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect()
}

fn completions_short_hash(input: &str) -> String {
    let mut h1 = 0xdead_beefu32;
    let mut h2 = 0x41c6_ce57u32;
    for unit in input.encode_utf16() {
        h1 = (h1 ^ u32::from(unit)).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ u32::from(unit)).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", completions_base36(h2), completions_base36(h1))
}

fn completions_base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        digits.push(if digit < 10 {
            char::from(b'0' + digit)
        } else {
            char::from(b'a' + digit - 10)
        });
        value /= 36;
    }
    digits.iter().rev().collect()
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
                replay: None,
            });
        }
    }
    existing_tool_result_ids.clear();
}

enum StreamedToolInput {
    Function,
    Custom {
        property: String,
        buffer: GrammarToolInputBuffer,
    },
}

struct GrammarToolInputBuffer {
    input: String,
    started: bool,
    closed: bool,
}

struct StreamedToolCall {
    index: Option<f64>,
    id: String,
    ids: Vec<String>,
    name: String,
    arguments: String,
    input: StreamedToolInput,
}

#[derive(PartialEq)]
enum CompletionBlockOrder {
    Thinking,
    Text,
    Tool(usize),
}

/// Position of a block in `content_order`, which is its assistant content index.
fn block_content_index(
    content_order: &[CompletionBlockOrder],
    block: &CompletionBlockOrder,
) -> Option<usize> {
    content_order
        .iter()
        .position(|candidate| candidate == block)
}

fn append_openai_reasoning_detail(details: &mut Vec<Value>, detail: &Value) -> bool {
    let Some(object) = detail.as_object() else {
        return false;
    };
    if object
        .get("id")
        .is_some_and(|value| !value.is_null() && !value.is_string())
        || object.get("format").is_some_and(|value| !value.is_string())
        || object.get("index").is_some_and(|value| !value.is_number())
    {
        return false;
    }
    let Some(kind) = detail.get("type").and_then(Value::as_str) else {
        return false;
    };
    let value_key = match kind {
        "reasoning.text" => "text",
        "reasoning.summary" => "summary",
        "reasoning.encrypted" => "data",
        _ => return false,
    };
    // Some streams send a final signature without a text delta. Keep it on
    // the corresponding block even if the provider only returns a signature.
    let signature_only = kind == "reasoning.text"
        && detail.get("text").is_none_or(Value::is_null)
        && detail
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
    if !signature_only && detail.get(value_key).and_then(Value::as_str).is_none() {
        return false;
    }
    if kind == "reasoning.text"
        && object
            .get("signature")
            .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return false;
    }

    if kind != "reasoning.encrypted"
        && let Some(Value::Object(previous)) = details.last_mut()
        && previous.get("type").and_then(Value::as_str) == Some(kind)
        && !matches!((previous.get("index"), detail.get("index")), (Some(a), Some(b)) if a != b)
    {
        if let (Some(previous_text), Some(next_text)) = (
            previous.get(value_key).and_then(Value::as_str),
            detail.get(value_key).and_then(Value::as_str),
        ) {
            let mut merged = String::with_capacity(previous_text.len() + next_text.len());
            merged.push_str(previous_text);
            merged.push_str(next_text);
            previous.insert(value_key.to_owned(), Value::String(merged));
        }
        if let Some(next) = detail.as_object() {
            for key in ["id", "format", "index"] {
                let should_fill = match previous.get(key) {
                    None | Some(Value::Null) => true,
                    Some(Value::String(value)) if key == "format" && value.is_empty() => true,
                    _ => false,
                };
                if should_fill {
                    match next.get(key) {
                        Some(value) if key == "id" || !value.is_null() => {
                            previous.insert(key.to_owned(), value.clone());
                        }
                        Some(_) | None => {
                            previous.remove(key);
                        }
                    }
                }
            }
            if kind == "reasoning.text" {
                let should_fill_signature = match previous.get("signature") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(value)) => value.is_empty(),
                    _ => false,
                };
                if should_fill_signature {
                    if let Some(signature) = next.get("signature") {
                        previous.insert("signature".to_owned(), signature.clone());
                    } else {
                        previous.remove("signature");
                    }
                }
            }
        }
        return true;
    }

    let mut entry = detail.clone();
    if signature_only {
        entry["text"] = Value::String(String::new());
    }
    details.push(entry);
    true
}

fn merge_tool_delta(
    calls: &mut Vec<StreamedToolCall>,
    delta: &Value,
    grammar_tools: &HashMap<String, crate::runtime::tool_sampling::GrammarSampling>,
) -> Result<(usize, String)> {
    delta
        .as_object()
        .context("OpenAI Chat Completions tool call delta is not an object")?;
    let index = delta.get("index").and_then(Value::as_f64);
    let id = delta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    // Pi selects custom handling from the `custom` payload shape, not the
    // optional `type` field. If both custom and function payloads are present,
    // function wins; if a later delta changes function -> custom, the custom
    // input replaces the partial function arguments.
    let function = delta
        .get("function")
        .filter(|function| is_truthy_json(function));
    let custom = delta.get("custom").filter(|custom| is_truthy_json(custom));
    let is_custom = custom.is_some() && function.is_none();
    let name = function
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| {
            custom
                .and_then(|custom| custom.get("name"))
                .and_then(Value::as_str)
        });

    let by_index = index.and_then(|index| calls.iter().position(|call| call.index == Some(index)));
    // Pi resolves the stream index first, then records the supplied id as an
    // alias for that block. Providers can mutate ids mid-stream, and the id
    // map can consequently be reassigned when an index points at another call.
    let by_id = id.and_then(|id| {
        calls
            .iter()
            .rposition(|call| call.ids.iter().any(|candidate| candidate == id))
    });
    let position = by_index.or(by_id);
    let position = match position {
        Some(position) => position,
        None => {
            let position = calls.len();
            let name = name.unwrap_or_default();
            calls.push(StreamedToolCall {
                index,
                id: String::new(),
                ids: Vec::new(),
                name: name.to_owned(),
                arguments: String::new(),
                input: if is_custom {
                    StreamedToolInput::Custom {
                        property: grammar_tools
                            .get(name)
                            .map(|grammar| grammar.input_property.clone())
                            .unwrap_or_else(|| "input".to_owned()),
                        buffer: GrammarToolInputBuffer {
                            input: String::new(),
                            started: false,
                            closed: false,
                        },
                    }
                } else {
                    StreamedToolInput::Function
                },
            });
            position
        }
    };

    if let Some(id) = id {
        for (call_index, call) in calls.iter_mut().enumerate() {
            if call_index != position {
                call.ids.retain(|candidate| candidate != id);
            }
        }
    }

    let call = &mut calls[position];
    // Pi records the first index associated with a call. Later deltas may
    // locate the same block by id but do not replace that index mapping.
    if call.index.is_none()
        && let Some(index) = index
    {
        call.index = Some(index);
    }
    if let Some(id) = id {
        if call.id.is_empty() {
            call.id = id.to_owned();
        }
        if !call.ids.iter().any(|candidate| candidate == id) {
            call.ids.push(id.to_owned());
        }
    }
    if call.name.is_empty()
        && let Some(name) = name
    {
        call.name = name.to_owned();
    }
    if is_custom && matches!(&call.input, StreamedToolInput::Function) {
        let property = grammar_tools
            .get(&call.name)
            .map(|grammar| grammar.input_property.clone())
            .unwrap_or_else(|| "input".to_owned());
        call.arguments.clear();
        call.input = StreamedToolInput::Custom {
            property,
            buffer: GrammarToolInputBuffer {
                input: String::new(),
                started: false,
                closed: false,
            },
        };
    }

    let argument_start = call.arguments.len();
    match &mut call.input {
        StreamedToolInput::Function => {
            if let Some(function) = function
                && let Some(arguments) = function.get("arguments")
                && is_truthy_json(arguments)
            {
                let arguments = arguments
                    .as_str()
                    .context("OpenAI Chat Completions function arguments delta is not a string")?;
                call.arguments.push_str(arguments);
            }
        }
        StreamedToolInput::Custom { property, buffer } => {
            if let Some(input) = custom.and_then(|custom| custom.get("input"))
                && is_truthy_json(input)
            {
                let input = input
                    .as_str()
                    .context("OpenAI Chat Completions custom tool input delta is not a string")?;
                append_grammar_tool_input_delta(&mut call.arguments, property, buffer, input)?;
            }
        }
    }
    // Pi reports every tool delta with the text it appended to the block, so
    // switching a call from function to custom reports the replaced buffer.
    let appended = call
        .arguments
        .get(argument_start..)
        .unwrap_or_default()
        .to_owned();
    Ok((position, appended))
}

fn append_grammar_tool_input_delta(
    arguments: &mut String,
    property: &str,
    buffer: &mut GrammarToolInputBuffer,
    input_delta: &str,
) -> Result<()> {
    if buffer.closed {
        bail!("grammar tool input for property {property:?} changed after it was closed");
    }
    if input_delta.is_empty() {
        return Ok(());
    }

    buffer.input.push_str(input_delta);
    if !buffer.started {
        let property = serde_json::to_string(property)?;
        arguments.push('{');
        arguments.push_str(&property);
        arguments.push_str(":\"");
        buffer.started = true;
    }
    let encoded_delta = serde_json::to_string(input_delta)?;
    arguments.push_str(
        encoded_delta
            .strip_prefix('"')
            .and_then(|encoded| encoded.strip_suffix('"'))
            .expect("JSON string serialization includes surrounding quotes"),
    );
    Ok(())
}

fn close_grammar_tool_input(
    arguments: &mut String,
    property: &str,
    buffer: &mut GrammarToolInputBuffer,
) -> Result<()> {
    if buffer.closed {
        return Ok(());
    }
    if !buffer.started {
        let property = serde_json::to_string(property)?;
        arguments.push('{');
        arguments.push_str(&property);
        arguments.push_str(":\"");
        buffer.started = true;
    }
    arguments.push_str("\"}");
    buffer.closed = true;
    Ok(())
}

fn finish_tool_call_partial(mut call: StreamedToolCall) -> (ToolCall, Option<String>) {
    let call_index = call
        .index
        .map(|index| index.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let mut error_message = None;
    if let StreamedToolInput::Custom { property, buffer } = &mut call.input
        && let Err(error) = close_grammar_tool_input(&mut call.arguments, property, buffer)
    {
        error_message = Some(format!(
            "finish OpenAI Chat Completions custom tool call {call_index}: {error:#}"
        ));
    }
    let (input, arguments_error) = parse_tool_call_arguments(&call.name, &call.arguments);
    if let StreamedToolInput::Custom { property, buffer } = &call.input
        && arguments_error.is_none()
        && input.get(property).and_then(Value::as_str) != Some(buffer.input.as_str())
    {
        error_message.get_or_insert_with(|| {
            format!(
                "OpenAI Chat Completions custom tool call {call_index} input changed during JSON reconstruction"
            )
        });
    }
    (
        ToolCall {
            id: call.id,
            name: call.name,
            input,
            arguments_error,
        },
        error_message,
    )
}

async fn check_completions_response(
    mut response: CompletionsResponse,
    signal: Option<&crate::runtime::CancellationToken>,
) -> Result<CompletionsResponse> {
    if (200..300).contains(&response.status()) {
        return Ok(response);
    }
    let status = response.status();
    let body = response.read_body_text(signal).await?;
    bail!("{}", format_completions_http_error(status, &body))
}

fn provider_error_message(error: &Value) -> String {
    let mut message = if let Some(message) = error.as_str() {
        message.to_owned()
    } else if let Some(message) = error
        .get("message")
        .filter(|message| is_truthy_json(message))
    {
        match message {
            Value::String(message) => message.clone(),
            message => message.to_string(),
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

fn format_completions_http_error(status: u16, body: &str) -> String {
    let body = body.trim();
    let parsed = serde_json::from_str::<Value>(body).ok();
    let fallback_message = parsed
        .as_ref()
        .filter(|value| !is_truthy_json(value))
        .map(|_| body)
        .or_else(|| parsed.is_none().then_some(body))
        .filter(|message| !message.is_empty());
    let sdk_error = parsed.as_ref().and_then(|value| match value {
        Value::Object(object) if object.get("error").is_none_or(Value::is_null) => {
            Some(value.clone())
        }
        Value::Object(object) => object.get("error").cloned(),
        Value::Array(_) => Some(value.clone()),
        _ => None,
    });
    let sdk_message = sdk_error
        .as_ref()
        .and_then(|error| match error {
            Value::Object(object) => object
                .get("message")
                .filter(|message| is_truthy_json(message))
                .map(|message| match message {
                    Value::String(message) => message.clone(),
                    message => message.to_string(),
                }),
            _ => None,
        })
        .or_else(|| {
            sdk_error
                .as_ref()
                .filter(|error| is_truthy_json(error))
                .map(Value::to_string)
        })
        .or_else(|| fallback_message.map(str::to_owned));
    let sdk_message = match sdk_message {
        Some(message) if !message.is_empty() => format!("{status} {message}"),
        _ => format!("{status} status code (no body)"),
    };
    let extracted_body = sdk_error
        .as_ref()
        .filter(|error| matches!(error, Value::Object(object) if !object.is_empty()))
        .map(Value::to_string)
        .map(|body| truncate_completions_error_body(&body));
    match extracted_body.as_deref() {
        Some(extracted_body) if !sdk_message.contains(extracted_body) => {
            format!("{status}: {extracted_body}")
        }
        _ => sdk_message,
    }
}

fn truncate_completions_error_body(body: &str) -> String {
    let body = body.trim();
    let utf16 = body.encode_utf16().collect::<Vec<_>>();
    if utf16.len() > 4_000 {
        format!(
            "{}... [truncated {} chars]",
            String::from_utf16_lossy(&utf16[..4_000]),
            utf16.len() - 4_000
        )
    } else {
        body.to_owned()
    }
}

fn parse_chat_usage(value: &Value, is_openrouter: bool) -> Option<ProviderUsage> {
    let raw_value = value;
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
    let read = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| value.get("cached_tokens").and_then(Value::as_u64));
    let write =
        details.and_then(|details| details.get("cache_write_tokens").and_then(Value::as_u64));
    let cache_read_tokens = read.unwrap_or_default();
    let cache_write_tokens = write.unwrap_or_default();
    let input_tokens = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);
    let mut usage = ProviderUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_read_unreported: read.is_none(),
        cache_write_unreported: write.is_none(),
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: Some(
            value
                .get("completion_tokens_details")
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .filter(|tokens| *tokens != 0)
                .or_else(|| value.get("reasoning_tokens").and_then(Value::as_u64))
                .unwrap_or_default(),
        ),
        total_tokens: input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens),
    };
    if is_openrouter {
        super::apply_openrouter_reported_cost(&mut usage, raw_value);
    }
    Some(usage)
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;

    use super::*;
    use crate::runtime::{ProviderResponseBody, ProviderTransport};

    #[test]
    fn developer_role_defaults_to_openai_endpoints_only() {
        assert!(supports_developer_role(
            "openai",
            "https://api.openai.com/v1",
            None
        ));
        assert!(supports_developer_role(
            "custom",
            "https://api.openai.com/v1",
            None
        ));
        assert!(!supports_developer_role(
            "openrouter",
            "https://openrouter.ai/api/v1",
            None
        ));
        assert!(!supports_developer_role(
            "custom",
            "https://example.test/v1",
            None
        ));
        assert!(supports_developer_role(
            "custom",
            "https://example.test/v1",
            Some(&serde_json::json!({"supportsDeveloperRole": true}))
        ));
    }

    #[test]
    fn ant_ling_thinking_format_aliases_deepseek() {
        let compat = json!({"thinkingFormat": "ant-ling", "supportsReasoningEffort": false});
        let mut enabled_body = json!({});
        apply_completions_reasoning_options(ApplyCompletionsReasoningOptionsParams {
            request_body: &mut enabled_body,
            provider: "ant-ling",
            base_url: "https://api.ant-ling.com/v1",
            compat: Some(&compat),
            supports_reasoning: true,
            thinking_level_map: None,
            reasoning_level: Some("high"),
            options: &ProviderRequestOptions::default(),
            model_max_output_tokens: None,
        });
        assert_eq!(enabled_body["thinking"], json!({"type": "enabled"}));
        assert!(enabled_body.get("reasoning").is_none());

        let mut disabled_body = json!({});
        apply_completions_reasoning_options(ApplyCompletionsReasoningOptionsParams {
            request_body: &mut disabled_body,
            provider: "ant-ling",
            base_url: "https://api.ant-ling.com/v1",
            compat: Some(&compat),
            supports_reasoning: true,
            thinking_level_map: None,
            reasoning_level: None,
            options: &ProviderRequestOptions::default(),
            model_max_output_tokens: None,
        });
        assert_eq!(disabled_body["thinking"], json!({"type": "disabled"}));
        assert_eq!(
            detected_thinking_format("ant-ling", "https://api.ant-ling.com/v1"),
            "deepseek"
        );
    }

    #[tokio::test]
    async fn reasoning_replays_opaque_and_indexed_signatures_across_turns() {
        let sse_turn_1 = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"reasoning_text\":\"step 1\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"reasoning_opaque\":\"opaque-sig-abc\",\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned();
        let (text, signature, assistant) = replay_reasoning(sse_turn_1).await;
        assert_eq!(text, "step 1");
        assert_eq!(signature.as_deref(), Some("opaque-sig-abc"));
        assert_eq!(assistant["reasoning_text"], "step 1");
        assert_eq!(assistant["reasoning_opaque"], "opaque-sig-abc");

        // A signature can arrive by itself after the final text fragment.
        let turn = [
            json!({"type":"reasoning.text","index":0,"text":"one"}),
            json!({"type":"reasoning.text","index":0,"signature":"first"}),
            json!({"type":"reasoning.text","index":1,"text":"two"}),
            json!({"type":"reasoning.text","index":1,"text":null,"signature":"second"}),
        ]
        .into_iter()
        .map(|detail| {
            let event = json!({"choices":[{"delta":{"reasoning_details":[detail]}}]});
            format!("data: {event}\n\n")
        })
        .collect::<String>()
            + "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (_, _, assistant) = replay_reasoning(turn).await;
        assert_eq!(
            assistant["reasoning_details"],
            json!([
                {"type":"reasoning.text","index":0,"text":"one","signature":"first"},
                {"type":"reasoning.text","index":1,"text":"two","signature":"second"}
            ])
        );
    }

    #[tokio::test]
    async fn reasoning_locks_to_initial_alias_field_across_sse_chunks() {
        let first_chunk = "Inspect:\n```rust\nfn demo() {}\n```\n";
        let second_chunk = "After fence.";
        let expected = format!("{first_chunk}{second_chunk}");
        let sse_turn_1 = [
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning_content":""}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning_content":first_chunk}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning":first_chunk}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning_text":first_chunk}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning_content":second_chunk}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"reasoning":second_chunk}}]}),
            json!({"id":"chatcmpl-1","choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>()
            + "data: [DONE]\n\n";

        let (text, signature, assistant, events) = replay_reasoning_with_events(sse_turn_1).await;
        let streamed_deltas = events
            .iter()
            .filter_map(|event| match event {
                AssistantStreamEvent::ThinkingDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<String>();
        let ended_thinking = events
            .iter()
            .find_map(|event| match event {
                AssistantStreamEvent::ThinkingEnd { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("thinking end event");

        assert_eq!(streamed_deltas, expected);
        assert_eq!(ended_thinking, expected);
        assert_eq!(text, expected);
        assert_eq!(signature.as_deref(), Some("reasoning_content"));
        assert_eq!(assistant["reasoning_content"], expected);
    }

    async fn replay_reasoning(sse_turn_1: String) -> (String, Option<String>, Value) {
        let (text, signature, assistant, _) = replay_reasoning_with_events(sse_turn_1).await;
        (text, signature, assistant)
    }

    async fn replay_reasoning_with_events(
        sse_turn_1: String,
    ) -> (String, Option<String>, Value, Vec<AssistantStreamEvent>) {
        use std::collections::VecDeque;
        use std::sync::Mutex;

        struct QueueTransport {
            responses: Mutex<VecDeque<String>>,
            bodies: Mutex<Vec<Value>>,
        }
        impl ProviderTransport for QueueTransport {
            fn send<'a>(
                &'a self,
                request: ProviderHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
            {
                if let Some(body) = request.body.as_deref() {
                    self.bodies
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(body).unwrap());
                }
                let payload = self.responses.lock().unwrap().pop_front().unwrap();
                Box::pin(async move {
                    let (tx, body) = ProviderResponseBody::channel(1);
                    let _ = tx.send(Ok(payload.into_bytes())).await;
                    drop(tx);
                    Ok(ProviderHttpResponse {
                        metadata: ProviderResponse {
                            status: 200,
                            status_text: None,
                            headers: Default::default(),
                        },
                        body,
                    })
                })
            }
        }

        let sse_turn_2 = concat!(
            "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned();
        let transport = Arc::new(QueueTransport {
            responses: Mutex::new(VecDeque::from([sse_turn_1, sse_turn_2])),
            bodies: Mutex::new(Vec::new()),
        });
        let provider = OpenAiCompletionsProvider {
            client: Client::new(),
            provider: "github-copilot".to_owned(),
            model: "claude-opus-5".to_owned(),
            base_url: "https://api.individual.githubcopilot.com".to_owned(),
            api_key: "token".to_owned(),
            model_headers: HeaderMap::new(),
            compat: None,
            model_record: None,
        };
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            ..Default::default()
        };
        let mut events = Vec::new();
        let first = provider
            .complete_with_stream_events(
                &[Message::User("hi".to_owned())],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
            )
            .await
            .expect("first turn");
        let thinking = first
            .content
            .iter()
            .find_map(|block| match block {
                PiAssistantContent::Thinking(thinking) => Some(thinking),
                _ => None,
            })
            .expect("thinking block captured");
        let text = thinking.thinking.clone();
        let signature = thinking.thinking_signature.clone();

        let replay_msg = Message::Assistant {
            text: first.text.clone(),
            tool_calls: Vec::new(),
            usage: first.usage.clone(),
            stop_reason: first.stop_reason.clone(),
            response_id: first.response_id.clone(),
            replay: Some(Box::new(crate::runtime::model::PiAssistantMessage {
                content: first.content,
                api: "openai-completions".to_owned(),
                provider: "github-copilot".to_owned(),
                model: "claude-opus-5".to_owned(),
                response_model: None,
                response_id: first.response_id,
                provider_thinking_level: None,
                thinking_level: None,
                usage: crate::runtime::model::PiUsage::default(),
                stop_reason: crate::runtime::model::PiStopReason::Stop,
                error_message: None,
                diagnostics: Vec::new(),
                deferred: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 0,
                duration_ms: None,
                first_token_ms: None,
                writing_ms: None,
                writing_tokens: None,
                responses_timing: Vec::new(),
                reasoning_deadline_ms: None,
            })),
        };
        let _ = provider
            .complete_with_stream_events(
                &[
                    Message::User("hi".to_owned()),
                    replay_msg,
                    Message::User("follow up".to_owned()),
                ],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await
            .expect("second turn");
        let bodies = transport.bodies.lock().unwrap();
        (text, signature, bodies[1]["messages"][1].clone(), events)
    }

    #[test]
    fn orphaned_tool_results_are_skipped() {
        let transformed = transform_transcript(
            &[
                Message::User("hi".to_owned()),
                Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![crate::runtime::model::ToolCall {
                        id: "call_err".to_owned(),
                        name: "read".to_owned(),
                        input: json!({}),
                        arguments_error: None,
                    }],
                    usage: None,
                    stop_reason: Some("aborted".to_owned()),
                    response_id: None,
                    replay: None,
                },
                Message::ToolResult {
                    id: "call_err".to_owned(),
                    content: "cancelled".to_owned(),
                    is_error: true,
                    replay: None,
                },
            ],
            "openai",
            "gpt-4o",
        );
        assert_eq!(transformed.len(), 1, "orphaned tool result must be skipped");
    }
}
