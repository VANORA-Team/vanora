//! Stand-in for the Google Vertex AI adapter in builds without the `vertex`
//! cargo feature.
//!
//! The provider, its models, and its request options stay registered so the
//! catalog, configuration, and model listing behave the same in every build.
//! Only an actual request reports that this build left the adapter out, which
//! keeps google-cloud-auth out of builds that never talk to Vertex AI.

use anyhow::{Result, bail};
use reqwest::Client;

use super::callbacks::{StreamEventCallback, TextCallback};
use crate::runtime::{
    ProviderRequestOptions,
    model::{Completion, Message, ToolSpec},
};

pub(crate) struct GoogleVertexProvider;

/// Mirrors the real adapter's constructor parameters so the provider registry
/// builds the same way with and without the feature.
// The fields are only read by the real adapter.
#[allow(dead_code)]
pub(crate) struct GoogleVertexProviderParams {
    pub(crate) client: Client,
    pub(crate) model_headers: reqwest::header::HeaderMap,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) api_key: String,
    pub(crate) base_url: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) location: Option<String>,
}

impl GoogleVertexProvider {
    pub(crate) fn new(_params: GoogleVertexProviderParams) -> Result<Self> {
        Ok(Self)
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
            "this vanora build was compiled without Google Vertex AI support (cargo feature `vertex`)"
        )
    }
}
