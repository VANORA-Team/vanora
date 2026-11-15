//! Native Amazon Bedrock ConverseStream adapter.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, anyhow, bail};
use aws_config::{BehaviorVersion, Region};
use aws_sdk_bedrockruntime::{
    Client,
    config::{Credentials, SharedCredentialsProvider, Token},
    operation::RequestId,
    types::{
        AnyToolChoice, AutoToolChoice, CachePointBlock, CachePointType, CacheTtl, ContentBlock,
        ContentBlockDelta, ContentBlockStart, ConversationRole, ConverseStreamOutput, ImageBlock,
        ImageFormat, ImageSource, InferenceConfiguration, Message as BedrockMessage,
        SpecificToolChoice, StopReason, SystemContentBlock, Tool, ToolChoice as BedrockToolChoice,
        ToolConfiguration, ToolInputSchema, ToolResultBlock, ToolResultContentBlock,
        ToolResultStatus, ToolSpecification, ToolUseBlock,
    },
};
use aws_smithy_runtime_api::box_error::BoxError;
use aws_smithy_runtime_api::client::{
    auth::AuthSchemeId,
    interceptors::{Intercept, context::BeforeDeserializationInterceptorContextRef},
    orchestrator::HttpRequest,
    runtime_components::RuntimeComponents,
};
use aws_smithy_types::config_bag::ConfigBag;
use aws_smithy_types::{Blob, Document, Number};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::{
    CacheRetention, ClientIdentity, OnResponseHook, ProviderCallContext, ProviderRequestOptions,
    ProviderResponse, ProviderUsage, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{Completion, Message, ToolCall, ToolSpec},
    model_catalog::{ModelRecord, find_model},
};

const EMPTY_TEXT_PLACEHOLDER: &str = "<empty>";

/// Bedrock client settings. `api_key` is a bearer token; when it is absent the
/// AWS SDK default credential chain resolves ambient environment, profile,
/// web identity, container, and instance-role credentials.
pub(crate) struct BedrockProvider {
    model: String,
    endpoint: Option<String>,
    api_key: Option<String>,
    region: Option<String>,
    profile: Option<String>,
    client: OnceCell<Client>,
}

impl BedrockProvider {
    pub(crate) fn new(
        model: impl Into<String>,
        endpoint: Option<String>,
        api_key: Option<String>,
        region: Option<String>,
        profile: Option<String>,
    ) -> Self {
        Self {
            model: model.into(),
            endpoint,
            api_key,
            region,
            profile,
            client: OnceCell::new(),
        }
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
        let client = if options.api_key.is_some()
            || options
                .env
                .as_ref()
                .is_some_and(|values| !values.is_empty())
        {
            build_client(self, options).await?
        } else {
            self.client().await?.clone()
        };
        let model_record = find_model("amazon-bedrock", &self.model);
        let cache_retention = resolve_cache_retention(options);
        let cache_prompt = cache_retention != CacheRetention::None
            && supports_prompt_caching(&self.model, model_record.as_ref(), options);
        let long_cache_ttl = cache_retention == CacheRetention::Long;
        let inference_config =
            inference_configuration(&self.model, model_record.as_ref(), options)?;
        let additional_model_request_fields =
            additional_model_request_fields(&self.model, model_record.as_ref(), options)?;
        let mut request = client
            .converse_stream()
            .model_id(&self.model)
            .inference_config(inference_config);

        for message in bedrock_messages(messages, cache_prompt, long_cache_ttl)? {
            request = request.messages(message);
        }
        if !system.is_empty() {
            request = request.system(SystemContentBlock::Text(system.to_owned()));
            if cache_prompt {
                request =
                    request.system(SystemContentBlock::CachePoint(cache_point(long_cache_ttl)?));
            }
        }
        if let Some(tool_config) = build_tool_config(tools, options.tool_choice.as_ref())? {
            request = request.tool_config(tool_config);
        }
        if let Some(fields) = additional_model_request_fields {
            request = request.additional_model_request_fields(fields);
        }

        let response_headers = Arc::new(Mutex::new(None));
        let mut customized = request.customize();
        if options.on_response.is_some() {
            customized =
                customized.interceptor(BedrockResponseCapture(Arc::clone(&response_headers)));
        }
        let custom_headers = request_headers(options.headers.as_ref(), options.identity.as_ref());
        if !custom_headers.is_empty() {
            customized = customized.map_request(move |mut request: HttpRequest| {
                for (name, value) in &custom_headers {
                    if is_reserved_header(name) {
                        continue;
                    }
                    request
                        .headers_mut()
                        .try_insert(name.as_str(), value.as_str())
                        .map_err(anyhow::Error::from)?;
                }
                Ok::<_, anyhow::Error>(request)
            });
        }
        let mut response = customized
            .send()
            .await
            .map_err(|error| format_bedrock_error(&error))?;
        if let Some(hook) = options.on_response.as_ref() {
            let response = response_headers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .context("Bedrock SDK did not expose response metadata to the response hook")?;
            invoke_response_hook(hook, &response, &self.model).await?;
        }
        let response_id = RequestId::request_id(&response).map(str::to_owned);
        let mut text = String::new();
        let mut tool_calls = BTreeMap::<i32, PartialToolCall>::new();
        let mut stop_reason: Option<StopReason> = None;
        let mut usage = None;

        while let Some(event) = response
            .stream
            .recv()
            .await
            .map_err(|error| format_bedrock_error(&error))?
        {
            match event {
                ConverseStreamOutput::MessageStart(event) => {
                    if !matches!(event.role(), ConversationRole::Assistant) {
                        bail!(
                            "Unexpected assistant message start but Bedrock returned another role"
                        );
                    }
                }
                ConverseStreamOutput::ContentBlockStart(event) => {
                    match event.start() {
                        Some(ContentBlockStart::ToolUse(tool_use)) => {
                            let index = event.content_block_index();
                            if tool_calls
                                .insert(
                                    index,
                                    PartialToolCall {
                                        id: normalize_tool_call_id(tool_use.tool_use_id()),
                                        name: tool_use.name().to_owned(),
                                        arguments: String::new(),
                                    },
                                )
                                .is_some()
                            {
                                bail!("Bedrock reopened tool-use content block {index}");
                            }
                        }
                        // The shared provider-independent message format currently has no
                        // representation for image or reasoning content blocks. Failing here
                        // avoids silently dropping content that may be needed on later turns.
                        Some(ContentBlockStart::Image(_)) => bail!(
                            "Bedrock image output blocks are unsupported by the shared message format"
                        ),
                        Some(ContentBlockStart::ToolResult(_)) => {
                            bail!("Bedrock returned a tool-result block in an assistant response")
                        }
                        Some(_) => bail!("Bedrock returned an unsupported content-block start"),
                        None => {}
                    }
                }
                ConverseStreamOutput::ContentBlockDelta(event) => {
                    let index = event.content_block_index();
                    match event.delta() {
                        Some(ContentBlockDelta::Text(fragment)) => {
                            text.push_str(fragment);
                            on_text(fragment)?;
                        }
                        Some(ContentBlockDelta::ToolUse(delta)) => {
                            let partial = tool_calls.get_mut(&index).with_context(|| {
                                format!("Bedrock sent tool input for unopened block {index}")
                            })?;
                            partial.arguments.push_str(delta.input());
                        }
                        // These content types cannot be represented by the current shared
                        // Message/Completion API. Do not fabricate text/tool data for them.
                        Some(ContentBlockDelta::ReasoningContent(_)) => bail!(
                            "Bedrock thinking blocks are unsupported by the shared message format"
                        ),
                        Some(ContentBlockDelta::Image(_)) => bail!(
                            "Bedrock image output blocks are unsupported by the shared message format"
                        ),
                        Some(_) => bail!("Bedrock returned an unsupported content-block delta"),
                        None => bail!("Bedrock returned a content-block delta without content"),
                    }
                }
                ConverseStreamOutput::MessageStop(event) => {
                    stop_reason = Some(event.stop_reason().clone());
                }
                ConverseStreamOutput::Metadata(event) => {
                    if let Some(raw_usage) = event.usage() {
                        let reported_input_tokens =
                            token_count(raw_usage.input_tokens(), "input token count")?;
                        let output_tokens =
                            token_count(raw_usage.output_tokens(), "output token count")?;
                        let cache_read_tokens = optional_token_count(
                            raw_usage.cache_read_input_tokens(),
                            "cache-read token count",
                        )?;
                        let cache_write_tokens = optional_token_count(
                            raw_usage.cache_write_input_tokens(),
                            "cache-write token count",
                        )?;
                        let cached_tokens = cache_read_tokens
                            .checked_add(cache_write_tokens)
                            .context("Bedrock cache token count overflowed")?;
                        let input_tokens =
                            reported_input_tokens.checked_sub(cached_tokens).context(
                                "Bedrock cache token counts exceed the reported input count",
                            )?;
                        let reported_total_tokens =
                            token_count(raw_usage.total_tokens(), "total token count")?;
                        let total_tokens = if reported_total_tokens == 0 {
                            input_tokens
                                .saturating_add(cached_tokens)
                                .saturating_add(output_tokens)
                        } else {
                            reported_total_tokens
                        };
                        // Bedrock reports cache read/write tokens as subsets of the
                        // reported input count; keep them in their own shared fields.
                        usage = Some(ProviderUsage {
                            input_tokens,
                            output_tokens,
                            cache_read_tokens,
                            cache_write_tokens,
                            total_tokens,
                        });
                    }
                }
                ConverseStreamOutput::ContentBlockStop(_) => {}
                _ => bail!("Bedrock returned an unsupported ConverseStream event"),
            }
        }

        let normalized_stop_reason = map_stop_reason(stop_reason.as_ref())?;
        let tool_calls = tool_calls
            .into_values()
            .map(PartialToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason: Some(normalized_stop_reason.to_owned()),
            response_id,
        })
    }

    async fn client(&self) -> Result<&Client> {
        let default_options = ProviderRequestOptions::default();
        self.client
            .get_or_try_init(|| async { build_client(self, &default_options).await })
            .await
    }
}

async fn build_client(
    provider: &BedrockProvider,
    options: &ProviderRequestOptions,
) -> Result<Client> {
    let configured_profile = nonempty(provider.profile.as_deref())
        .or_else(|| provider_env_value(options, "AWS_PROFILE"));
    let (endpoint, region) =
        resolve_endpoint_and_region(provider, configured_profile.is_some(), options);

    let mut config_loader = aws_config::defaults(BehaviorVersion::latest());
    if let Some(profile) = configured_profile.as_deref() {
        config_loader = config_loader.profile_name(profile);
    }
    if let Some(region) = region {
        config_loader = config_loader.region(Region::new(region));
    }
    let shared_config = config_loader.load().await;
    let mut config = aws_sdk_bedrockruntime::config::Builder::from(&shared_config);
    if let Some(endpoint) = endpoint {
        config = config.endpoint_url(endpoint);
    }

    let skip_auth = provider_env_value(options, "AWS_BEDROCK_SKIP_AUTH").as_deref() == Some("1");
    if skip_auth {
        let credentials = Credentials::new(
            "dummy-access-key",
            "dummy-secret-key",
            None,
            None,
            "AWS_BEDROCK_SKIP_AUTH",
        );
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    } else if let Some(profile) = configured_profile {
        // AWS SDK's default Rust chain checks environment credentials before
        // the profile provider. Pi's explicit profile selection takes priority
        // over ambient AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY values.
        let credentials = aws_config::profile::ProfileFileCredentialsProvider::builder()
            .profile_name(profile)
            .build();
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    } else if let Some((access_key_id, secret_access_key, session_token)) =
        configured_bedrock_credentials(options)
    {
        let credentials = Credentials::new(
            access_key_id,
            secret_access_key,
            session_token,
            None,
            "provider request environment",
        );
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    }
    if !skip_auth {
        let token = options
            .api_key
            .as_ref()
            .map(|key| key.expose_secret())
            .and_then(|key| nonempty(Some(key)))
            .or_else(|| {
                provider
                    .api_key
                    .as_deref()
                    .and_then(|key| nonempty(Some(key)))
            })
            .or_else(|| provider_env_value(options, "AWS_BEARER_TOKEN_BEDROCK"));
        if let Some(token) = token {
            config = config
                .bearer_token(Token::new(token, None))
                .auth_scheme_preference([AuthSchemeId::from("httpBearerAuth")]);
        }
    }

    Ok(Client::from_conf(config.build()))
}

fn resolve_endpoint_and_region(
    provider: &BedrockProvider,
    has_profile: bool,
    options: &ProviderRequestOptions,
) -> (Option<String>, Option<String>) {
    let model_region = region_from_model_arn(&provider.model);
    let configured_region = model_region
        .or_else(|| nonempty(provider.region.as_deref()))
        .or_else(|| provider_env_value(options, "AWS_REGION"))
        .or_else(|| provider_env_value(options, "AWS_DEFAULT_REGION"));
    let endpoint_region = provider
        .endpoint
        .as_deref()
        .and_then(standard_endpoint_region);

    match provider.endpoint.as_deref() {
        Some(endpoint) if endpoint_region.is_none() => {
            // A custom/VPC endpoint should remain pinned even when a region or
            // profile is selected for signing and credential resolution.
            let region = configured_region.or_else(|| {
                if has_profile {
                    None
                } else {
                    Some("us-east-1".to_owned())
                }
            });
            (Some(endpoint.to_owned()), region)
        }
        Some(endpoint) if configured_region.is_none() && !has_profile => {
            (Some(endpoint.to_owned()), endpoint_region)
        }
        Some(_) => (None, configured_region),
        None => {
            let region = configured_region.or_else(|| {
                if has_profile {
                    None
                } else {
                    Some("us-east-1".to_owned())
                }
            });
            (None, region)
        }
    }
}

fn configured_bedrock_credentials(
    options: &ProviderRequestOptions,
) -> Option<(String, String, Option<String>)> {
    let access_key_id = provider_env_value(options, "AWS_ACCESS_KEY_ID")?;
    let secret_access_key = provider_env_value(options, "AWS_SECRET_ACCESS_KEY")?;
    let session_token = provider_env_value(options, "AWS_SESSION_TOKEN");
    Some((access_key_id, secret_access_key, session_token))
}

fn region_from_model_arn(model: &str) -> Option<String> {
    let mut fields = model.split(':');
    if fields.next()? != "arn" {
        return None;
    }
    fields.next()?; // partition
    if fields.next()? != "bedrock" {
        return None;
    }
    nonempty(fields.next())
}

fn standard_endpoint_region(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let remainder = host
        .strip_prefix("bedrock-runtime.")
        .or_else(|| host.strip_prefix("bedrock-runtime-fips."))?;
    let region = remainder
        .strip_suffix(".amazonaws.com.cn")
        .or_else(|| remainder.strip_suffix(".amazonaws.com"))?;
    if region.is_empty() || region.contains('.') {
        return None;
    }
    Some(region.to_owned())
}

fn bedrock_messages(
    messages: &[Message],
    cache_prompt: bool,
    long_cache_ttl: bool,
) -> Result<Vec<BedrockMessage>> {
    let replay_messages = transform_bedrock_transcript(messages);
    let messages = replay_messages.as_slice();
    let mut result = Vec::with_capacity(messages.len());
    let mut index = 0;
    while index < messages.len() {
        match &messages[index] {
            Message::User(content) => {
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .content(ContentBlock::Text(required_text(content)))
                        .build()
                        .context("build Bedrock user message")?,
                );
                index += 1;
            }
            Message::UserWithImages { text, images } => {
                let text_block_count = if text.trim().is_empty() { 0 } else { 1 };
                let mut content = Vec::with_capacity(images.len() + text_block_count);
                if !text.trim().is_empty() {
                    content.push(ContentBlock::Text(text.clone()));
                }
                for image in images {
                    let bytes = STANDARD
                        .decode(&image.data)
                        .context("decode base64 image for Bedrock")?;
                    let format = match image.mime_type.to_ascii_lowercase().as_str() {
                        "image/gif" => ImageFormat::Gif,
                        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
                        "image/png" => ImageFormat::Png,
                        "image/webp" => ImageFormat::Webp,
                        mime_type => {
                            bail!("Bedrock does not support image MIME type {mime_type:?}")
                        }
                    };
                    let block = ImageBlock::builder()
                        .format(format)
                        .source(ImageSource::Bytes(Blob::new(bytes)))
                        .build()
                        .context("build Bedrock image block")?;
                    content.push(ContentBlock::Image(block));
                }
                if content.is_empty() {
                    // Pi turns an empty multimodal user message into a required
                    // text block instead of dropping the whole turn.
                    content.push(ContentBlock::Text(EMPTY_TEXT_PLACEHOLDER.to_owned()));
                }
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .set_content(Some(content))
                        .build()
                        .context("build Bedrock user image message")?,
                );
                index += 1;
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                let mut content = Vec::new();
                if !text.trim().is_empty() {
                    content.push(ContentBlock::Text(text.clone()));
                }
                for call in tool_calls {
                    let input = value_to_document(call.input.clone());
                    let tool_use = ToolUseBlock::builder()
                        .tool_use_id(normalize_tool_call_id(&call.id))
                        .name(&call.name)
                        .input(input)
                        .build()
                        .context("build Bedrock tool call")?;
                    content.push(ContentBlock::ToolUse(tool_use));
                }
                if !content.is_empty() {
                    result.push(
                        BedrockMessage::builder()
                            .role(ConversationRole::Assistant)
                            .set_content(Some(content))
                            .build()
                            .context("build Bedrock assistant message")?,
                    );
                }
                index += 1;
            }
            Message::ToolResult { .. } => {
                let mut content = Vec::new();
                while let Some(Message::ToolResult {
                    id,
                    content: output,
                    is_error,
                }) = messages.get(index)
                {
                    let block = ToolResultBlock::builder()
                        .tool_use_id(normalize_tool_call_id(id))
                        .content(ToolResultContentBlock::Text(required_text(output)))
                        .status(if *is_error {
                            ToolResultStatus::Error
                        } else {
                            ToolResultStatus::Success
                        })
                        .build()
                        .context("build Bedrock tool result")?;
                    content.push(ContentBlock::ToolResult(block));
                    index += 1;
                }
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .set_content(Some(content))
                        .build()
                        .context("build Bedrock tool result message")?,
                );
            }
        }
    }
    if cache_prompt
        && let Some(last_message) = result.last_mut()
        && matches!(last_message.role(), ConversationRole::User)
    {
        last_message
            .content
            .push(ContentBlock::CachePoint(cache_point(long_cache_ttl)?));
    }
    Ok(result)
}

/// Match Pi's transcript replay rules before lowering the conversation to Bedrock's
/// stricter assistant/tool-result message sequence.
fn transform_bedrock_transcript(messages: &[Message]) -> Vec<Message> {
    let mut transformed = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<ToolCall>::new();
    let mut existing_tool_result_ids = BTreeSet::<String>::new();

    for message in messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                ..
            } => {
                close_pending_tool_calls(
                    &mut transformed,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if stop_reason
                    .as_deref()
                    .is_some_and(|reason| matches!(reason, "error" | "aborted"))
                {
                    continue;
                }
                if !tool_calls.is_empty() {
                    pending_tool_calls.clone_from(tool_calls);
                    existing_tool_result_ids.clear();
                }
                transformed.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                existing_tool_result_ids.insert(id.clone());
                transformed.push(message.clone());
            }
            Message::User(_) | Message::UserWithImages { .. } => {
                close_pending_tool_calls(
                    &mut transformed,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                transformed.push(message.clone());
            }
        }
    }

    close_pending_tool_calls(
        &mut transformed,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    transformed
}

/// Add the error tool results Pi uses when a transcript ends or advances before
/// every call from its latest assistant turn has a corresponding result.
fn close_pending_tool_calls(
    output: &mut Vec<Message>,
    pending_tool_calls: &mut Vec<ToolCall>,
    existing_tool_result_ids: &mut BTreeSet<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    for call in pending_tool_calls.iter() {
        if !existing_tool_result_ids.contains(&call.id) {
            output.push(Message::ToolResult {
                id: call.id.clone(),
                content: "No result provided".to_owned(),
                is_error: true,
            });
        }
    }
    pending_tool_calls.clear();
    existing_tool_result_ids.clear();
}

fn cache_point(long_ttl: bool) -> Result<CachePointBlock> {
    let mut builder = CachePointBlock::builder().r#type(CachePointType::Default);
    if long_ttl {
        builder = builder.ttl(CacheTtl::OneHour);
    }
    builder.build().context("build Bedrock prompt cache point")
}

fn supports_prompt_caching(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> bool {
    let candidates = [model_id, model.map_or("", |record| record.name.as_str())]
        .iter()
        .filter(|value| !value.is_empty())
        .flat_map(|value| {
            let lower = value.to_ascii_lowercase();
            let normalized = lower
                .chars()
                .map(|character| {
                    if matches!(character, ' ' | '_' | '.' | ':') {
                        '-'
                    } else {
                        character
                    }
                })
                .collect::<String>();
            [lower, normalized]
        })
        .collect::<Vec<_>>();
    let has_claude_reference = candidates
        .iter()
        .any(|candidate| candidate.contains("claude"));
    if !has_claude_reference {
        return provider_env_value(options, "AWS_BEDROCK_FORCE_CACHE").as_deref() == Some("1");
    }

    candidates.iter().any(|candidate| {
        candidate.contains("fable-5")
            || candidate.contains("opus-5")
            || candidate.contains("sonnet-5")
            || candidate.contains("haiku-5")
            || candidate.contains("-4-")
            || candidate.contains("claude-3-7-sonnet")
            || candidate.contains("claude-3-5-haiku")
    })
}

fn build_tool_config(
    tools: &[ToolSpec],
    tool_choice: Option<&ToolChoice>,
) -> Result<Option<ToolConfiguration>> {
    if tools.is_empty() || tool_choice == Some(&ToolChoice::None) {
        return Ok(None);
    }
    let mut config = ToolConfiguration::builder();
    for tool in tools {
        let schema = value_to_document(tool.input_schema.clone());
        let specification = ToolSpecification::builder()
            .name(tool.name)
            .description(tool.description)
            .input_schema(ToolInputSchema::Json(schema))
            .build()
            .with_context(|| format!("build Bedrock tool {}", tool.name))?;
        config = config.tools(Tool::ToolSpec(specification));
    }
    if let Some(choice) = tool_choice {
        let bedrock_choice = match choice {
            ToolChoice::Auto => BedrockToolChoice::Auto(AutoToolChoice::builder().build()),
            ToolChoice::None => unreachable!("none tool choice returned before building tools"),
            ToolChoice::Required => BedrockToolChoice::Any(AnyToolChoice::builder().build()),
            ToolChoice::Function { name } => BedrockToolChoice::Tool(
                SpecificToolChoice::builder()
                    .name(name)
                    .build()
                    .context("build Bedrock named tool choice")?,
            ),
        };
        config = config.tool_choice(bedrock_choice);
    }
    config
        .build()
        .map(Some)
        .context("build Bedrock tool configuration")
}

fn request_headers(
    headers: Option<&crate::ProviderHeaders>,
    identity: Option<&ClientIdentity>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    merged.insert("user-agent".to_owned(), bedrock_user_agent(identity));
    for (name, value) in headers.into_iter().flatten() {
        if let Some(value) = value {
            merged.insert(name.to_ascii_lowercase(), value.clone());
        }
    }
    merged
}

fn bedrock_user_agent(identity: Option<&ClientIdentity>) -> String {
    let version = identity
        .and_then(|identity| identity.version.as_deref())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    match identity.and_then(|identity| identity.user_agent.as_ref()) {
        Some(UserAgentMode::Standard(crate::StandardUserAgent::Short)) => "vanora".to_owned(),
        Some(UserAgentMode::Standard(crate::StandardUserAgent::Detailed)) | None => {
            format!("vanora/{version}")
        }
        Some(UserAgentMode::Custom { custom }) => custom.clone(),
    }
}

fn is_reserved_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-amz-") || matches!(name.as_str(), "authorization" | "host")
}

#[derive(Debug)]
struct BedrockResponseCapture(Arc<Mutex<Option<ProviderResponse>>>);

impl Intercept for BedrockResponseCapture {
    fn name(&self) -> &'static str {
        "vanora-bedrock-response-capture"
    }

    fn read_after_transmit(
        &self,
        context: &aws_smithy_runtime_api::client::interceptors::context::BeforeDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), BoxError> {
        if let Some(raw_response) = context.response() {
            let metadata = ProviderResponse {
                status: raw_response.status().as_u16(),
                headers: raw_response
                    .headers()
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
            };
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(metadata);
        }
        Ok(())
    }
}

async fn invoke_response_hook(
    hook: &OnResponseHook,
    response: &ProviderResponse,
    model: &str,
) -> Result<()> {
    let context = ProviderCallContext {
        provider: "amazon-bedrock".to_owned(),
        api: "bedrock-converse-stream".to_owned(),
        model: model.to_owned(),
    };
    hook(response, &context).await
}

fn inference_configuration(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> Result<InferenceConfiguration> {
    let max_tokens = options
        .max_tokens
        .map(|value| i32::try_from(value).context("Bedrock max_tokens exceeds the SDK's i32 limit"))
        .transpose()?
        .or_else(|| {
            model
                .filter(|_| is_anthropic_claude_model(model_id, model))
                .and_then(|record| i32::try_from(record.max_output_tokens).ok())
        });
    let temperature = options
        .temperature
        .map(|value| {
            if !value.is_finite() {
                bail!("Bedrock temperature must be a finite number");
            }
            let value = value as f32;
            if !value.is_finite() {
                bail!("Bedrock temperature is outside the supported numeric range");
            }
            Ok(value)
        })
        .transpose()?;

    Ok(InferenceConfiguration::builder()
        .set_max_tokens(max_tokens)
        .set_temperature(temperature)
        .build())
}

fn additional_model_request_fields(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> Result<Option<Document>> {
    let Some(reasoning) = options.reasoning else {
        return Ok(None);
    };

    let model_name = model.map(|record| record.name.as_str()).unwrap_or(model_id);
    let is_claude = is_anthropic_claude_model(model_id, model);
    let is_gpt_oss = model_matches(model_id, model_name, "gpt-oss");
    let is_gpt = model_matches(model_id, model_name, "gpt-");
    let supports_reasoning = model
        .map(|record| record.capabilities.reasoning)
        .unwrap_or(is_claude || is_gpt_oss || is_gpt);
    if !supports_reasoning {
        bail!("Bedrock model {model_id:?} does not advertise reasoning support");
    }

    let fields = if is_claude {
        if supports_adaptive_thinking(model_id, model_name) {
            let mut thinking = json!({"type": "adaptive"});
            if !is_govcloud_target(model_id, options) {
                thinking["display"] = Value::String("summarized".to_owned());
            }
            json!({
                "thinking": thinking,
                "output_config": {"effort": map_thinking_effort(model, reasoning, model_id)},
            })
        } else {
            let level = match reasoning {
                ThinkingLevel::Xhigh | ThinkingLevel::Max => ThinkingLevel::High,
                level => level,
            };
            let budget = thinking_budget(level, options);
            let mut result = json!({
                "thinking": {
                    "type": "enabled",
                    "budget_tokens": budget,
                    "display": "summarized",
                },
            });
            result["anthropic_beta"] = json!(["interleaved-thinking-2025-05-14"]);
            result
        }
    } else if is_gpt_oss {
        json!({"reasoning_effort": map_gpt_oss_effort(reasoning)})
    } else if is_gpt {
        json!({"reasoning": {"effort": map_gpt_effort(model, reasoning)}})
    } else {
        bail!("Bedrock model {model_id:?} has no reasoning request-field mapping");
    };

    Ok(Some(value_to_document(fields)))
}

fn thinking_budget(level: ThinkingLevel, options: &ProviderRequestOptions) -> u32 {
    let custom = options
        .thinking_budgets
        .as_ref()
        .and_then(|budgets| match level {
            ThinkingLevel::Minimal => budgets.minimal,
            ThinkingLevel::Low => budgets.low,
            ThinkingLevel::Medium => budgets.medium,
            ThinkingLevel::High => budgets.high,
            ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
        });
    custom.unwrap_or(match level {
        ThinkingLevel::Minimal => 1_024,
        ThinkingLevel::Low => 2_048,
        ThinkingLevel::Medium => 8_192,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16_384,
    })
}

fn map_thinking_effort(
    model: Option<&ModelRecord>,
    level: ThinkingLevel,
    model_id: &str,
) -> String {
    if level == ThinkingLevel::Xhigh && supports_native_xhigh_effort(model_id, model) {
        return "xhigh".to_owned();
    }
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium => "medium".to_owned(),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high".to_owned(),
    }
}

fn map_gpt_effort(model: Option<&ModelRecord>, level: ThinkingLevel) -> String {
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium => "medium".to_owned(),
        ThinkingLevel::High => "high".to_owned(),
        ThinkingLevel::Xhigh => "xhigh".to_owned(),
        ThinkingLevel::Max => "max".to_owned(),
    }
}

fn map_gpt_oss_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    }
}

fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn model_matches(model_id: &str, model_name: &str, needle: &str) -> bool {
    [model_id, model_name].iter().any(|value| {
        value
            .to_ascii_lowercase()
            .chars()
            .map(|character| {
                if matches!(character, ' ' | '_' | '.' | ':') {
                    '-'
                } else {
                    character
                }
            })
            .collect::<String>()
            .contains(needle)
    })
}

fn is_anthropic_claude_model(model_id: &str, model: Option<&ModelRecord>) -> bool {
    model_matches(
        model_id,
        model.map_or("", |record| record.name.as_str()),
        "claude",
    )
}

fn supports_adaptive_thinking(model_id: &str, model_name: &str) -> bool {
    [
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-5",
        "haiku-5",
        "fable-5",
    ]
    .iter()
    .any(|pattern| model_matches(model_id, model_name, pattern))
}

fn supports_native_xhigh_effort(model_id: &str, model: Option<&ModelRecord>) -> bool {
    let model_name = model.map_or("", |record| record.name.as_str());
    [
        "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
    ]
    .iter()
    .any(|pattern| model_matches(model_id, model_name, pattern))
}

fn is_govcloud_target(model_id: &str, options: &ProviderRequestOptions) -> bool {
    let configured_region = provider_env_value(options, "AWS_REGION")
        .or_else(|| provider_env_value(options, "AWS_DEFAULT_REGION"));
    configured_region
        .as_deref()
        .is_some_and(|region| region.to_ascii_lowercase().starts_with("us-gov-"))
        || model_id.to_ascii_lowercase().starts_with("us-gov.")
        || model_id.to_ascii_lowercase().starts_with("arn:aws-us-gov:")
}

fn resolve_cache_retention(options: &ProviderRequestOptions) -> CacheRetention {
    options.cache_retention.unwrap_or_else(|| {
        if provider_env_value(options, "VANORA_CACHE_RETENTION").as_deref() == Some("long") {
            CacheRetention::Long
        } else {
            CacheRetention::Short
        }
    })
}

fn provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|values| values.get(name))
        .cloned()
        .and_then(|value| nonempty(Some(&value)))
        .or_else(|| read_env(name))
}

fn value_to_document(value: Value) -> Document {
    match value {
        Value::Null => Document::Null,
        Value::Bool(value) => Document::Bool(value),
        Value::Number(value) => {
            let number = if let Some(value) = value.as_u64() {
                Number::PosInt(value)
            } else if let Some(value) = value.as_i64() {
                Number::NegInt(value)
            } else {
                Number::Float(value.as_f64().unwrap_or_default())
            };
            Document::Number(number)
        }
        Value::String(value) => Document::String(value),
        Value::Array(values) => {
            Document::Array(values.into_iter().map(value_to_document).collect())
        }
        Value::Object(values) => Document::Object(
            values
                .into_iter()
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key, value_to_document(value)))
                .collect(),
        ),
    }
}

fn required_text(content: &str) -> String {
    if content.trim().is_empty() {
        EMPTY_TEXT_PLACEHOLDER.to_owned()
    } else {
        content.to_owned()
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

fn map_stop_reason(reason: Option<&StopReason>) -> Result<&'static str> {
    match reason.map(StopReason::as_str) {
        Some("end_turn" | "stop_sequence") => Ok("stop"),
        Some("max_tokens" | "model_context_window_exceeded") => Ok("length"),
        Some("tool_use") => Ok("toolUse"),
        Some(other) => bail!("Provider stopped with: {other}"),
        None => bail!("Bedrock stream ended without a stop reason"),
    }
}

fn token_count(value: i32, label: &str) -> Result<u64> {
    u64::try_from(value).with_context(|| format!("Bedrock returned a negative {label}"))
}

fn optional_token_count(value: Option<i32>, label: &str) -> Result<u64> {
    value.map_or(Ok(0), |value| token_count(value, label))
}

fn format_bedrock_error(error: &(dyn std::error::Error + 'static)) -> anyhow::Error {
    let mut messages = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause_error) = source {
        let cause = cause_error.to_string();
        if !cause.is_empty() && !messages.iter().any(|message| message == &cause) {
            messages.push(cause);
        }
        source = cause_error.source();
    }
    let message = messages.join(": ");
    let (code, prefix) = [
        ("InternalServerException", "Internal server error"),
        ("ModelStreamErrorException", "Model stream error"),
        ("ValidationException", "Validation error"),
        ("ThrottlingException", "Throttling error"),
        ("ServiceUnavailableException", "Service unavailable"),
    ]
    .into_iter()
    .find(|(code, _)| message.contains(code))
    .unwrap_or(("", ""));
    match prefix {
        "" => anyhow!(message),
        prefix if message.starts_with(prefix) => anyhow!(message),
        prefix if message.starts_with(code) => {
            anyhow!(
                "{prefix}: {}",
                message
                    .trim_start_matches(code)
                    .trim_start_matches(':')
                    .trim()
            )
        }
        prefix => anyhow!("{prefix}: {message}"),
    }
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn read_env(name: &str) -> Option<String> {
    env::var(name).ok().and_then(|value| nonempty(Some(&value)))
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn finish(self) -> Result<ToolCall> {
        let arguments = if self.arguments.trim().is_empty() {
            "{}"
        } else {
            &self.arguments
        };
        let input = parse_tool_input(arguments).context("parse Bedrock tool call arguments")?;
        if !input.is_object() {
            bail!("Bedrock tool call arguments must be a JSON object");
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
