//! Provider-independent conversation records exchanged by the agent loop.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ProviderUsage;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub(crate) enum Message {
    User(String),
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        usage: Option<ProviderUsage>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        response_id: Option<String>,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

#[derive(Debug, Default)]
pub(crate) struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<ProviderUsage>,
    pub stop_reason: Option<String>,
    pub response_id: Option<String>,
}
