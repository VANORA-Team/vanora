//! Native Amazon Bedrock ConverseStream adapter.

use std::{collections::BTreeMap, env, fmt::Display};

use anyhow::{Context, Result, anyhow, bail};
use aws_config::{BehaviorVersion, Region};
use aws_sdk_bedrockruntime::{
    Client,
    config::{Credentials, SharedCredentialsProvider, Token},
    types::{
        ContentBlock, ContentBlockDelta, ContentBlockStart, ConversationRole, ConverseStreamOutput,
        InferenceConfiguration, Message as BedrockMessage, StopReason, SystemContentBlock, Tool,
        ToolConfiguration, ToolInputSchema, ToolResultBlock, ToolResultContentBlock,
        ToolResultStatus, ToolSpecification, ToolUseBlock,
    },
};
use aws_smithy_runtime_api::client::auth::AuthSchemeId;
use aws_smithy_types::{Document, Number};
use serde_json::Value;
use tokio::sync::OnceCell;

use crate::{
    ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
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
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let client = self.client().await?;
        let mut request = client
            .converse_stream()
            .model_id(&self.model)
            .inference_config(InferenceConfiguration::builder().build());

        for message in bedrock_messages(messages)? {
            request = request.messages(message);
        }
        if !system.is_empty() {
            request = request.system(SystemContentBlock::Text(system.to_owned()));
        }
        if !tools.is_empty() {
            request = request.tool_config(build_tool_config(tools)?);
        }

        let mut response = request
            .send()
            .await
            .map_err(|error| format_bedrock_error(&error))?;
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
                    if let Some(ContentBlockStart::ToolUse(tool_use)) = event.start() {
                        let index = event.content_block_index();
                        tool_calls.insert(
                            index,
                            PartialToolCall {
                                id: normalize_tool_call_id(tool_use.tool_use_id()),
                                name: tool_use.name().to_owned(),
                                arguments: String::new(),
                            },
                        );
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
                        // Thinking and image deltas cannot be represented by the
                        // current provider-independent Message/Completion types.
                        _ => {}
                    }
                }
                ConverseStreamOutput::MessageStop(event) => {
                    stop_reason = Some(event.stop_reason().clone());
                }
                ConverseStreamOutput::Metadata(event) => {
                    if let Some(raw_usage) = event.usage() {
                        let reported_input_tokens = u64::try_from(raw_usage.input_tokens())
                            .context("Bedrock returned a negative input token count")?;
                        let output_tokens = u64::try_from(raw_usage.output_tokens())
                            .context("Bedrock returned a negative output token count")?;
                        let cache_read_tokens = raw_usage
                            .cache_read_input_tokens()
                            .and_then(|count| u64::try_from(count).ok())
                            .unwrap_or_default();
                        let cache_write_tokens = raw_usage
                            .cache_write_input_tokens()
                            .and_then(|count| u64::try_from(count).ok())
                            .unwrap_or_default();
                        usage = Some(ProviderUsage {
                            input_tokens: reported_input_tokens
                                .saturating_sub(cache_read_tokens)
                                .saturating_sub(cache_write_tokens),
                            output_tokens,
                            cache_read_tokens,
                            cache_write_tokens,
                            total_tokens: u64::try_from(raw_usage.total_tokens())
                                .context("Bedrock returned a negative total token count")?,
                        });
                    }
                }
                ConverseStreamOutput::ContentBlockStop(_) => {}
                _ => {}
            }
        }

        map_stop_reason(stop_reason.as_ref())?;
        let tool_calls = tool_calls
            .into_values()
            .map(PartialToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason: stop_reason
                .as_ref()
                .map(|reason| reason.as_str().to_owned()),
            response_id: None,
        })
    }

    async fn client(&self) -> Result<&Client> {
        self.client
            .get_or_try_init(|| async { build_client(self).await })
            .await
    }
}

async fn build_client(provider: &BedrockProvider) -> Result<Client> {
    let configured_profile =
        nonempty(provider.profile.as_deref()).or_else(|| read_env("AWS_PROFILE"));
    let (endpoint, region) = resolve_endpoint_and_region(provider, configured_profile.is_some());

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

    let skip_auth = read_env("AWS_BEDROCK_SKIP_AUTH").as_deref() == Some("1");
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
    }
    if !skip_auth {
        if let Some(token) = provider
            .api_key
            .as_deref()
            .and_then(|token| nonempty(Some(token)))
            .or_else(|| read_env("AWS_BEARER_TOKEN_BEDROCK"))
        {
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
) -> (Option<String>, Option<String>) {
    let model_region = region_from_model_arn(&provider.model);
    let configured_region = model_region
        .or_else(|| nonempty(provider.region.as_deref()))
        .or_else(|| read_env("AWS_REGION"))
        .or_else(|| read_env("AWS_DEFAULT_REGION"));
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

fn bedrock_messages(messages: &[Message]) -> Result<Vec<BedrockMessage>> {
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
    Ok(result)
}

fn build_tool_config(tools: &[ToolSpec]) -> Result<ToolConfiguration> {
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
    config.build().context("build Bedrock tool configuration")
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

fn map_stop_reason(reason: Option<&StopReason>) -> Result<()> {
    match reason.map(StopReason::as_str) {
        Some(
            "end_turn"
            | "stop_sequence"
            | "max_tokens"
            | "model_context_window_exceeded"
            | "tool_use",
        ) => Ok(()),
        Some(other) => bail!("Provider stopped with: {other}"),
        None => bail!("Bedrock stream ended without a stop reason"),
    }
}

fn format_bedrock_error(error: &impl Display) -> anyhow::Error {
    let message = error.to_string();
    let prefix = if message.contains("InternalServerException") {
        Some("Internal server error")
    } else if message.contains("ModelStreamErrorException") {
        Some("Model stream error")
    } else if message.contains("ValidationException") {
        Some("Validation error")
    } else if message.contains("ThrottlingException") {
        Some("Throttling error")
    } else if message.contains("ServiceUnavailableException") {
        Some("Service unavailable")
    } else {
        None
    };
    match prefix {
        Some(prefix) if !message.starts_with(prefix) => anyhow!("{prefix}: {message}"),
        _ => anyhow!(message),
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
        let input = serde_json::from_str::<Value>(arguments)
            .context("parse Bedrock tool call arguments")?;
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
        })
    }
}
