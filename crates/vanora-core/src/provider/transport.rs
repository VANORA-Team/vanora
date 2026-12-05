//! Injectable HTTP transport contract for provider adapters.

use std::{collections::BTreeMap, fmt, future::Future, pin::Pin};

use anyhow::Result;
use tokio::sync::mpsc;

use super::request::ProviderResponse;
/// HTTP method accepted by an injected provider transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderHttpMethod {
    /// Read a resource.
    Get,
    /// Submit a request.
    Post,
    /// Replace a resource.
    Put,
    /// Delete a resource.
    Delete,
}

/// One provider HTTP request handed to an injected ProviderTransport.
#[derive(Clone, Debug)]
pub struct ProviderHttpRequest {
    /// HTTP method.
    pub method: ProviderHttpMethod,
    /// Fully resolved endpoint URL.
    pub url: String,
    /// Headers after provider, model, identity, and caller overrides are merged.
    pub headers: BTreeMap<String, String>,
    /// Serialized request payload, if any.
    pub body: Option<Vec<u8>>,
    /// Request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
}

/// Error emitted while an injected transport sends or streams a response.
#[derive(Clone, Debug)]
pub struct ProviderTransportError(pub String);

impl fmt::Display for ProviderTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider transport error: {}", self.0)
    }
}

impl std::error::Error for ProviderTransportError {}

/// Sender half for producing a streamed HTTP response body.
pub type ProviderBodySender = mpsc::Sender<std::result::Result<Vec<u8>, ProviderTransportError>>;

/// Incremental response body returned by an injected transport.
#[derive(Debug)]
pub struct ProviderResponseBody {
    chunks: mpsc::Receiver<std::result::Result<Vec<u8>, ProviderTransportError>>,
}

impl ProviderResponseBody {
    /// Create a streamed body and its producer. Capacity is clamped to at least one.
    pub fn channel(capacity: usize) -> (ProviderBodySender, Self) {
        let (sender, chunks) = mpsc::channel(capacity.max(1));
        (sender, Self { chunks })
    }

    /// Receive the next body chunk, or None after the stream ends.
    pub async fn next_chunk(
        &mut self,
    ) -> Option<std::result::Result<Vec<u8>, ProviderTransportError>> {
        self.chunks.recv().await
    }
}

/// HTTP response returned by an injected provider transport.
#[derive(Debug)]
pub struct ProviderHttpResponse {
    /// Status, status text, and headers, also supplied to on_response.
    pub metadata: ProviderResponse,
    /// Incremental response body; adapters consume chunks as they arrive.
    pub body: ProviderResponseBody,
}

/// Async provider HTTP transport, injectable in place of the built-in reqwest client.
pub trait ProviderTransport: Send + Sync {
    /// Send a request and return response metadata with an incremental body stream.
    fn send<'a>(
        &'a self,
        request: ProviderHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>;
}
