//! Stand-in for the Amazon Bedrock adapter in builds without the `bedrock`
//! cargo feature.
//!
//! The provider, its models, and its request options stay registered so the
//! catalog, configuration, and model listing behave the same in every build.
//! Only an actual request reports that this build left the adapter out, which
//! keeps the AWS SDK out of builds that never talk to Bedrock.

use anyhow::{Result, bail};

use super::callbacks::{StreamEventCallback, TextCallback};
use crate::runtime::{
    ProviderRequestOptions,
    model::{Completion, Message, ToolSpec},
};

pub(crate) struct BedrockProvider;

impl BedrockProvider {
    pub(crate) fn new(
        _model: impl Into<String>,
        _endpoint: Option<String>,
        _api_key: Option<String>,
        _region: Option<String>,
        _profile: Option<String>,
    ) -> Self {
        Self
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        _messages: &[Message],
        _system: &str,
        _tools: &[ToolSpec],
        _options: &ProviderRequestOptions,
        _on_text: &mut TextCallback<'_>,
        _on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        bail!(
            "this vanora build was compiled without Amazon Bedrock support (cargo feature `bedrock`)"
        )
    }
}
