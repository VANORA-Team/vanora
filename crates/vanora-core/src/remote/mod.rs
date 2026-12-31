//! Host discovery, pairing, and remote sessions over HTTP and WebSocket.
//!
//! Sessions exchange [`crate::protocol`] records in both directions. A peer
//! can send commands and respond to interaction requests such as permission
//! checks and host task delegation, independently of the TUI.

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use crate::protocol::{
    MAX_RPC_REQUEST_ID_BYTES, MAX_SESSION_IMPORT_BYTES, MAX_WEBSOCKET_MESSAGE_BYTES,
    PROTOCOL_VERSION, ProjectPluginTrust, ProjectPluginTrustUpdate, RpcCommand, RpcInputRecord,
    RpcOutputRecord, RpcRequestEnvelope, SessionArchiveResponse, SessionListItem,
    WorkspacePathCompletion, connection::SubscriptionOptions, serialized_json_size,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{Sink, SinkExt, Stream, StreamExt, stream::SplitSink, stream::SplitStream};
use reqwest::{Client as HttpClient, Url};
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_with_config,
    connect_async_tls_with_config,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderMap, HeaderValue, StatusCode, header},
        protocol::WebSocketConfig,
    },
};

mod coordinator;
mod device_route;
pub mod devices;
use device_route::{DeviceTarget, SessionSocket, SocketAccess};
pub use devices::{HostTransport, PairingInvite};
mod durable;
pub mod events;
pub(crate) mod fragments;
mod history;
mod host_capacity;
mod host_task;
mod lan;
pub use lan::validate_pairing_name;
mod lan_discovery;
#[cfg(windows)]
mod local_ipc;
pub mod options;
pub(crate) mod p2p;
mod paired_hosts;
mod pairing_qr;
mod provider_auth;
pub mod relay;
mod shared;
pub(crate) mod stun;
mod workspace;
pub use lan::{LanHostCredentials, LanInvitation, LanPairingInvitation};
pub use lan_discovery::LanPairingCode;
pub use options::RemoteOptions;
pub use paired_hosts::{PairedHost, forget_paired_host, read_paired_hosts, save_paired_host};
pub use pairing_qr::PairingQr;
pub use provider_auth::RemoteProviderAuthLogin;
pub use shared::SharedConnection;

pub use coordinator::{
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionSnapshot, RemoteSessionUpdate,
};
pub use durable::{
    RemoteDurableAbortResult, RemoteDurableEntriesPage, RemoteDurableEntry,
    RemoteDurableSignalDelivery, RemoteDurableSignalResult, RemoteDurableSubmission,
    RemoteDurableTask, RemoteDurableTaskAdmission, RemoteDurableTaskKind,
    RemoteDurableTaskSubmission, RemoteDurableTasksPage,
};

/// An HTTP error returned by a Vanora API request or WebSocket handshake.
///
/// Remote operations include this as an error source, so callers can inspect the
/// status code with `anyhow::Error::downcast_ref` without parsing its display
/// text. WebSocket RPC failures remain protocol responses instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteServerHttpError {
    status: u16,
    code: Option<RemoteServerHttpErrorCode>,
    retry_after: Option<Duration>,
}

impl RemoteServerHttpError {
    /// Return the HTTP status returned by the server.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Return a recognized Vanora error code, when supplied by the server.
    pub fn code(&self) -> Option<RemoteServerHttpErrorCode> {
        self.code
    }

    /// Return the server's `Retry-After` delay when expressed as seconds.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    pub(crate) fn protocol_version_mismatch() -> Self {
        Self {
            status: StatusCode::UPGRADE_REQUIRED.as_u16(),
            code: Some(RemoteServerHttpErrorCode::ProtocolVersionMismatch),
            retry_after: None,
        }
    }

    /// What the Core would have answered a single-session upgrade with.
    fn from_subscription(error: &crate::protocol::connection::SubscriptionError) -> Self {
        Self {
            status: error.status,
            code: StatusCode::from_u16(error.status)
                .ok()
                .zip(error.code.as_deref())
                .and_then(|(status, code)| RemoteServerHttpErrorCode::from_wire(status, code)),
            retry_after: error.retry_after.map(Duration::from_secs),
        }
    }

    fn from_response(status: StatusCode, headers: &HeaderMap, body: Option<&[u8]>) -> Self {
        let code = headers
            .get("x-vanora-error-code")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| RemoteServerHttpErrorCode::from_wire(status, value))
            .or_else(|| body.and_then(|body| error_body_code(status, body)));
        let retry_after = headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        Self {
            status: status.as_u16(),
            code,
            retry_after,
        }
    }
}

impl fmt::Display for RemoteServerHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Vanora server returned HTTP {}", self.status)?;
        if let Some(code) = self.code {
            write!(f, " ({})", code.as_str())?;
        }
        Ok(())
    }
}

impl Error for RemoteServerHttpError {}

/// Recognized HTTP error codes returned by Vanora's session APIs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RemoteServerHttpErrorCode {
    ProjectPluginTrustChanged,
    SessionAlreadyExists,
    SessionImportInvalid,
    SessionRetired,
    SessionNotFound,
    SessionEntryNotFound,
    SessionArchived,
    SessionInUse,
    SessionRestoreFailed,
    RequestIdConflict,
    PersonalDesktopHistoryConfirmationRequired,
    ProtocolVersionMismatch,
}

impl RemoteServerHttpErrorCode {
    fn from_wire(status: StatusCode, code: &str) -> Option<Self> {
        match (status, code) {
            (StatusCode::CONFLICT, "project_plugin_trust_changed") => {
                Some(Self::ProjectPluginTrustChanged)
            }
            (StatusCode::CONFLICT, "session_already_exists") => Some(Self::SessionAlreadyExists),
            (StatusCode::BAD_REQUEST, "session_import_invalid") => Some(Self::SessionImportInvalid),
            (StatusCode::CONFLICT, "session_retired") => Some(Self::SessionRetired),
            (StatusCode::NOT_FOUND, "session_not_found") => Some(Self::SessionNotFound),
            (StatusCode::NOT_FOUND, "session_entry_not_found") => Some(Self::SessionEntryNotFound),
            (StatusCode::CONFLICT, "session_archived") => Some(Self::SessionArchived),
            (StatusCode::CONFLICT, "session_in_use") => Some(Self::SessionInUse),
            (StatusCode::CONFLICT, "request_id_conflict") => Some(Self::RequestIdConflict),
            (StatusCode::CONFLICT, "personal_desktop_history_confirmation_required") => {
                Some(Self::PersonalDesktopHistoryConfirmationRequired)
            }
            (StatusCode::SERVICE_UNAVAILABLE, "session_restore_failed") => {
                Some(Self::SessionRestoreFailed)
            }
            (
                StatusCode::UPGRADE_REQUIRED | StatusCode::BAD_REQUEST | StatusCode::NOT_ACCEPTABLE,
                "protocol_version_mismatch",
            ) => Some(Self::ProtocolVersionMismatch),
            _ => None,
        }
    }

    /// The stable JSON/HTTP header spelling of this error code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectPluginTrustChanged => "project_plugin_trust_changed",
            Self::SessionAlreadyExists => "session_already_exists",
            Self::SessionImportInvalid => "session_import_invalid",
            Self::SessionRetired => "session_retired",
            Self::SessionNotFound => "session_not_found",
            Self::SessionEntryNotFound => "session_entry_not_found",
            Self::SessionArchived => "session_archived",
            Self::SessionInUse => "session_in_use",
            Self::SessionRestoreFailed => "session_restore_failed",
            Self::RequestIdConflict => "request_id_conflict",
            Self::PersonalDesktopHistoryConfirmationRequired => {
                "personal_desktop_history_confirmation_required"
            }
            Self::ProtocolVersionMismatch => "protocol_version_mismatch",
        }
    }
}

/// Non-recoverable protocol mismatch reported by the server's HTTP metadata or WebSocket handshake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProtocolVersionMismatchError {
    HttpVersion { server_version: u32 },
    WebSocketSubprotocol { expected: &'static str },
}

impl fmt::Display for ProtocolVersionMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpVersion { server_version } => write!(
                f,
                "Vanora protocol version mismatch: remote is {server_version}, local is {PROTOCOL_VERSION}"
            ),
            Self::WebSocketSubprotocol { expected } => {
                write!(f, "Vanora server did not negotiate the {expected} protocol")
            }
        }
    }
}

impl Error for ProtocolVersionMismatchError {}

const MAX_ERROR_BODY_BYTES: usize = 4096;

/// The reason in the body of an error. It can come from another computer, so
/// it keeps no characters that could control the terminal that shows it.
fn error_body_reason(body: &[u8]) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let reason = body["error"]["message"]
        .as_str()?
        .replace(char::is_control, " ");
    (!reason.trim().is_empty()).then_some(reason)
}

fn error_body_code(status: StatusCode, body: &[u8]) -> Option<RemoteServerHttpErrorCode> {
    #[derive(Deserialize)]
    struct ErrorBody<'a> {
        code: &'a str,
    }

    #[derive(Deserialize)]
    struct ErrorEnvelope<'a> {
        #[serde(borrow)]
        error: ErrorBody<'a>,
    }

    if body.len() > MAX_ERROR_BODY_BYTES {
        return None;
    }
    let envelope: ErrorEnvelope<'_> = serde_json::from_slice(body).ok()?;
    RemoteServerHttpErrorCode::from_wire(status, envelope.error.code)
}

fn websocket_connect_error(error: WebSocketError) -> anyhow::Error {
    // Tungstenite includes only the bytes read together with the headers
    // when an upgrade is rejected. The error code header works even when
    // the server or a relay sends the JSON body in a separate packet.
    let detail = match &error {
        WebSocketError::Http(response) => Some(RemoteServerHttpError::from_response(
            response.status(),
            response.headers(),
            response.body().as_deref(),
        )),
        WebSocketError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::SecWebSocketSubProtocolError(_),
        ) => Some(RemoteServerHttpError::protocol_version_mismatch()),
        _ => None,
    };
    let error = anyhow::Error::new(error);
    match detail {
        // Existing callers may inspect tungstenite's HTTP error in the chain.
        Some(detail) => error.context(detail),
        None => error,
    }
}

const WEBSOCKET_SUBPROTOCOL: &str = crate::protocol::remote::CORE_WEBSOCKET_SUBPROTOCOL;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);
const WEBSOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_JSON_RESPONSE_BYTES: usize = MAX_WEBSOCKET_MESSAGE_BYTES;

/// The stream under a local WebSocket: a Unix domain socket on either platform.
#[cfg(unix)]
type LocalStream = tokio::net::UnixStream;
#[cfg(windows)]
type LocalStream = crate::local_socket::LocalStream;

#[allow(clippy::large_enum_variant)]
enum RawSocket {
    Tcp(WebSocketStream<MaybeTlsStream<TcpStream>>),
    #[cfg(any(unix, windows))]
    Unix(WebSocketStream<LocalStream>),
}

impl Stream for RawSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut() {
            Self::Tcp(socket) => Pin::new(socket).poll_next(cx),
            #[cfg(any(unix, windows))]
            Self::Unix(socket) => Pin::new(socket).poll_next(cx),
        }
    }
}

impl Sink<Message> for RawSocket {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Tcp(socket) => Pin::new(socket).poll_ready(cx),
            #[cfg(any(unix, windows))]
            Self::Unix(socket) => Pin::new(socket).poll_ready(cx),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        match self.get_mut() {
            Self::Tcp(socket) => Pin::new(socket).start_send(item),
            #[cfg(any(unix, windows))]
            Self::Unix(socket) => Pin::new(socket).start_send(item),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Tcp(socket) => Pin::new(socket).poll_flush(cx),
            #[cfg(any(unix, windows))]
            Self::Unix(socket) => Pin::new(socket).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Tcp(socket) => Pin::new(socket).poll_close(cx),
            #[cfg(any(unix, windows))]
            Self::Unix(socket) => Pin::new(socket).poll_close(cx),
        }
    }
}
type SessionSocketWriter = SplitSink<SessionSocket, Message>;
type SessionSocketReader = SplitStream<SessionSocket>;

pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    HttpClient::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT)
        .retry(reqwest::retry::never())
        // Never follow 3xx redirects so bearer credentials cannot be leaked or downgraded.
        .redirect(reqwest::redirect::Policy::none())
}

/// The client for one Vanora server. A Core on this machine is reached
/// directly: `HTTP_PROXY` or `ALL_PROXY` naming a proxy elsewhere, without a
/// `NO_PROXY` entry for loopback, would otherwise route the request, and the
/// owner token with it, through that proxy, which cannot reach this machine's
/// loopback anyway.
fn http_client_builder_for(base_url: &Url) -> reqwest::ClientBuilder {
    let loopback = match base_url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    let builder = http_client_builder();
    if loopback {
        builder.no_proxy()
    } else {
        builder
    }
}

/// An authenticated handle to a remote Vanora host.
///
/// The bearer token is deliberately omitted from formatting and error
/// messages. Server URLs may include a path prefix, but cannot include user
/// information, a query, or a fragment.
#[derive(Clone)]
pub struct RemotePeer {
    base_url: Url,
    bearer_token: Option<String>,
    device: Option<Arc<DeviceTarget>>,
    http: HttpClient,
    websocket_tls: Option<Arc<ClientConfig>>,
    unix_socket: Option<Arc<PathBuf>>,
    relay: Option<Arc<relay::Forwarder>>,
    host_coordination: bool,
    participant_name: Option<String>,
    vanora_extensions: bool,
    pi_history: bool,
    /// Where this peer's sessions share one socket; `None` opens one each.
    shared: Option<SharedConnection>,
}

/// Historical name for a remote peer.
#[doc(hidden)]
pub use RemotePeer as RemoteServerClient;

impl RemotePeer {
    /// Configure a remote peer at an `http` or `https` Vanora server URL.
    pub fn new(server_url: &str, bearer_token: impl Into<String>) -> Result<Self> {
        let mut base_url = Url::parse(server_url).context("parse Vanora server URL")?;
        if !matches!(base_url.scheme(), "http" | "https") {
            bail!("Vanora server URL must use http or https");
        }
        if base_url.host_str().is_none() {
            bail!("Vanora server URL must include a host");
        }
        if !base_url.username().is_empty() || base_url.password().is_some() {
            bail!("Vanora server URL must not contain user information");
        }
        if base_url.query().is_some() || base_url.fragment().is_some() {
            bail!("Vanora server URL must not contain a query or fragment");
        }

        let bearer_token = bearer_token.into();
        if bearer_token.trim().is_empty() {
            bail!("Vanora server bearer token must not be empty");
        }
        HeaderValue::from_str(&format!("Bearer {bearer_token}"))
            .context("Vanora server bearer token is not valid for an HTTP header")?;

        // Ensure endpoint segments append below any reverse-proxy path prefix.
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }

        Self::from_target(base_url, Some(bearer_token), None)
    }

    fn from_target(
        base_url: Url,
        bearer_token: Option<String>,
        device: Option<Arc<DeviceTarget>>,
    ) -> Result<Self> {
        Ok(Self {
            http: http_client_builder_for(&base_url)
                .build()
                .context("build Vanora HTTP client")?,
            base_url,
            bearer_token,
            device,
            websocket_tls: None,
            unix_socket: None,
            relay: None,
            host_coordination: false,
            participant_name: None,
            vanora_extensions: false,
            pi_history: false,
            shared: None,
        })
    }

    /// Configure a local owner connection over a Unix domain socket, which on
    /// Windows is a native `AF_UNIX` socket.
    ///
    /// The socket carries the same HTTP and WebSocket contract as loopback,
    /// but is not exposed to the network. The owner token is still required.
    #[cfg(any(unix, windows))]
    pub fn local_unix(path: impl AsRef<Path>, bearer_token: impl Into<String>) -> Result<Self> {
        let bearer_token = bearer_token.into();
        if bearer_token.trim().is_empty() {
            bail!("Vanora server bearer token must not be empty");
        }
        HeaderValue::from_str(&format!("Bearer {bearer_token}"))
            .context("Vanora server bearer token is not valid for an HTTP header")?;
        let base_url = Url::parse("http://localhost/")?;
        let socket_path = path.as_ref().to_path_buf();
        let http = http_client_builder_for(&base_url);
        #[cfg(unix)]
        let http = http.unix_socket(socket_path.clone());
        // On Windows this client only builds requests, and `execute` sends
        // them. One sent past it must fail here instead of handing the owner
        // token to whatever listens on localhost.
        #[cfg(windows)]
        let http = http.resolve_to_addrs("localhost", &[]);
        let http = http
            .build()
            .context("build Vanora local Unix HTTP client")?;
        Ok(Self {
            base_url,
            bearer_token: Some(bearer_token),
            device: None,
            http,
            websocket_tls: None,
            unix_socket: Some(Arc::new(socket_path)),
            relay: None,
            host_coordination: false,
            participant_name: None,
            vanora_extensions: false,
            pi_history: false,
            shared: None,
        })
    }

    /// Display the selected device name or server authority without a path.
    pub fn server_authority(&self) -> &str {
        if let Some(device) = &self.device {
            return &device.name;
        }
        self.relay
            .as_ref()
            .map_or(self.base_url.authority(), |relay| relay.authority.as_str())
    }

    /// Derive a scoped handle targeting the same server and TLS roots with a
    /// different bearer token (for example a per-member `message` grant).
    /// Host-only flags (`host_coordination`, `participant_name`) are cleared
    /// on the derived handle, and it does not use the shared connection, which
    /// belongs to the original credential.
    pub fn with_bearer_token(&self, bearer_token: impl Into<String>) -> Result<Self> {
        let bearer_token = bearer_token.into();
        if bearer_token.trim().is_empty() {
            bail!("Vanora server bearer token must not be empty");
        }
        HeaderValue::from_str(&format!("Bearer {bearer_token}"))
            .context("Vanora server bearer token is not valid for an HTTP header")?;
        Ok(Self {
            base_url: self.base_url.clone(),
            bearer_token: Some(bearer_token),
            device: self.device.clone(),
            http: self.http.clone(),
            websocket_tls: self.websocket_tls.clone(),
            unix_socket: self.unix_socket.clone(),
            relay: self.relay.clone(),
            host_coordination: false,
            participant_name: None,
            vanora_extensions: self.vanora_extensions,
            pi_history: self.pi_history,
            shared: None,
        })
    }

    /// Configure a remote peer with one or more PEM-encoded CA
    /// certificates for HTTPS and WSS connections.
    ///
    /// The PEM input must contain one or more `CERTIFICATE` blocks. These
    /// certificates are added to the normal WebPKI and operating-system root
    /// stores; they do not replace those roots. Certificate-chain and hostname
    /// verification remain enabled.
    pub fn with_additional_ca_pem(
        server_url: &str,
        bearer_token: impl Into<String>,
        ca_certificates_pem: &[u8],
    ) -> Result<Self> {
        let additional_roots = parse_ca_certificates(ca_certificates_pem)?;
        let mut peer = Self::new(server_url, bearer_token)?;

        let mut http_builder = http_client_builder_for(&peer.base_url);
        for (index, root) in additional_roots.iter().enumerate() {
            let certificate = reqwest::Certificate::from_der(root.as_ref())
                .with_context(|| format!("parse additional CA certificate {}", index + 1))?;
            http_builder = http_builder.add_root_certificate(certificate);
        }
        peer.http = http_builder
            .build()
            .context("build Vanora HTTP client with additional CA roots")?;
        peer.websocket_tls = Some(build_websocket_tls_config(&additional_roots)?);
        Ok(peer)
    }

    /// Check that the remote host is healthy and uses the expected protocol.
    pub async fn health(&self) -> Result<RemoteServerHealth> {
        let url = self.endpoint(&["v2", "health"])?;
        let response: HealthResponse = self
            .get_json(self.http.get(url))
            .await
            .context("check Vanora server health")?;
        check_protocol_version(response.protocol_version)?;
        if response.status != "ok" {
            bail!(
                "Vanora server reported unexpected health status {:?}",
                response.status
            );
        }
        Ok(RemoteServerHealth {
            status: response.status,
            protocol_version: response.protocol_version,
        })
    }

    /// Count active sessions, Host tasks, and Durable tasks running on this Core.
    ///
    /// Falls back to active Host tasks when talking to an older Core that does
    /// not yet expose `/v2/activity`.
    pub async fn active_work_count(&self) -> Result<usize> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ActivityResponse {
            protocol_version: u32,
            busy_sessions: usize,
            active_host_tasks: usize,
            active_durable_tasks: usize,
        }

        let url = self.endpoint(&["v2", "activity"])?;
        match self.get_json::<ActivityResponse>(self.http.get(url)).await {
            Ok(response) => {
                check_protocol_version(response.protocol_version)?;
                Ok(response.busy_sessions
                    + response.active_host_tasks
                    + response.active_durable_tasks)
            }
            Err(error)
                if error
                    .downcast_ref::<RemoteServerHttpError>()
                    .is_some_and(|http| http.status() == 404) =>
            {
                let tasks = self.host_tasks(None).await?;
                Ok(tasks
                    .iter()
                    .filter(|task| !task.status.is_terminal())
                    .count())
            }
            Err(error) => Err(error).context("query Vanora server activity"),
        }
    }

    /// List models available to the authenticated server principal.
    ///
    /// The response contains model selection and display metadata only; it
    /// does not include provider credentials, request headers, or endpoints.
    pub async fn list_models(&self) -> Result<Vec<RemoteModel>> {
        let url = self.endpoint(&["v2", "models"])?;
        let response: ModelListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora server models")?;
        check_protocol_version(response.protocol_version)?;

        for model in &response.models {
            if model.provider.trim().is_empty()
                || model.id.trim().is_empty()
                || model.name.trim().is_empty()
                || model.api.trim().is_empty()
            {
                bail!("Vanora server returned a model without provider, id, name, or API");
            }
        }

        Ok(response.models)
    }

    /// List active session IDs available to this authenticated principal.
    pub async fn list_sessions(&self) -> Result<Vec<String>> {
        let response = self.session_list_response(false).await?;
        if response
            .sessions
            .iter()
            .any(|session_id| session_id.is_empty())
        {
            bail!("Vanora server returned an empty session ID");
        }
        Ok(response.sessions)
    }

    /// List active session IDs with their names, creation times, and branch metadata.
    pub async fn list_session_summaries(&self) -> Result<Vec<SessionListItem>> {
        self.session_summaries(false).await
    }

    /// List archived session metadata using the server's owner bearer token.
    pub async fn list_archived_sessions(&self) -> Result<Vec<SessionListItem>> {
        self.session_summaries(true).await
    }

    /// Rename a saved conversation using owner or paired-device credentials.
    pub async fn rename_saved_session(&self, session_id: &str, name: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "sessions", session_id])?;
        self.send_request(
            self.http
                .patch(url)
                .json(&serde_json::json!({"name": name})),
        )
        .await?;
        Ok(())
    }

    /// Delete a closed conversation using owner or paired-device credentials.
    pub async fn delete_saved_session(&self, session_id: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "sessions", session_id])?;
        self.send_request(self.http.delete(url)).await?;
        Ok(())
    }

    /// Read the Core host's sandbox status for the attached session's workspace.
    pub async fn sandbox_host_status(
        &self,
        session_id: &str,
    ) -> Result<crate::protocol::SandboxHostStatus> {
        let url = self.endpoint(&["v2", "sessions", session_id, "sandbox", "status"])?;
        self.get_json(self.http.get(url))
            .await
            .context("read sandbox status on the Vanora Core host")
    }

    /// Read path candidates from the attached session's workspace.
    pub async fn complete_workspace_paths(
        &self,
        session_id: &str,
        prefix: &str,
    ) -> Result<Vec<WorkspacePathCompletion>> {
        let mut url = self.endpoint(&["v2", "sessions", session_id, "path-completions"])?;
        url.query_pairs_mut().append_pair("prefix", prefix);
        self.get_json(self.http.get(url))
            .await
            .context("complete paths on the Vanora Core host")
    }

    pub async fn project_plugin_trust(&self, session_id: &str) -> Result<ProjectPluginTrust> {
        let url = self.endpoint(&["v2", "sessions", session_id, "project-plugin-trust"])?;
        self.get_json(self.http.get(url))
            .await
            .context("read Core project plugin trust")
    }

    /// Query managed IM accounts, optionally applying changes from the local configuration.
    pub async fn im_accounts(
        &self,
        reload: bool,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let url = self.endpoint(&["v2", "im"])?;
        let request = if reload {
            self.http.post(url)
        } else {
            self.http.get(url)
        };
        self.get_json(request)
            .await
            .context("access IM accounts on the local Core")
    }

    /// Ask the local Core to deliver one test message through accounts bound
    /// to a plugin service.
    pub async fn im_test(&self, service: &str, text: &str) -> Result<serde_json::Value> {
        let url = self.endpoint(&["v2", "im", "test"])?;
        let request = self
            .http
            .post(url)
            .json(&serde_json::json!({ "service": service, "text": text }));
        self.get_json(request)
            .await
            .context("deliver an IM test message")
    }

    /// List plugins in the Core owner's server catalog.
    pub async fn server_plugins(&self) -> Result<serde_json::Value> {
        let url = self.endpoint(&["v2", "plugins"])?;
        self.get_json(self.http.get(url)).await
    }

    /// Rediscover plugins on a running Core host.
    pub async fn reload_server_plugins(&self) -> Result<serde_json::Value> {
        let url = self.endpoint(&["v2", "plugins", "reload"])?;
        self.get_json(self.http.post(url)).await
    }

    /// Enable or disable a plugin in the running Core catalog.
    pub async fn set_server_plugin_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let operation = if enabled { "enable" } else { "disable" };
        let url = self.endpoint(&["v2", "plugins", id, operation])?;
        self.get_json::<serde_json::Value>(self.http.post(url))
            .await
            .map(|_| ())
    }

    pub async fn update_project_plugin_trust(
        &self,
        session_id: &str,
        update: &ProjectPluginTrustUpdate,
    ) -> Result<usize> {
        let url = self.endpoint(&["v2", "sessions", session_id, "project-plugin-trust"])?;
        self.get_json(self.http.put(url).json(update))
            .await
            .context("save Core project plugin trust")
    }

    /// Archive a session using the server's owner bearer token.
    pub async fn archive_session(&self, session_id: &str) -> Result<SessionArchiveResponse> {
        self.set_session_archived(session_id, true).await
    }

    /// Restore an archived session using the server's owner bearer token.
    pub async fn restore_session(&self, session_id: &str) -> Result<SessionArchiveResponse> {
        self.set_session_archived(session_id, false).await
    }

    /// Return whether this bearer token is the server owner or a session grant.
    pub async fn access(&self) -> Result<RemoteAccess> {
        let url = self.endpoint(&["v2", "access"])?;
        let response: AccessResponse = self
            .get_json(self.http.get(url))
            .await
            .context("read Vanora server access identity")?;
        check_protocol_version(response.protocol_version)?;
        Ok(response.principal)
    }

    /// List active sharing grants for a session. Owner credentials are required.
    pub async fn list_session_grants(&self, session_id: &str) -> Result<Vec<RemoteSessionGrant>> {
        let url = self.endpoint(&["v2", "sessions", session_id, "grants"])?;
        let response: SessionGrantListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora session grants")?;
        check_protocol_version(response.protocol_version)?;
        if response.session_id != session_id
            || response
                .grants
                .iter()
                .any(|grant| grant.session_id != session_id || grant.revoked_at_ms.is_some())
        {
            bail!("Vanora server returned grants for an unexpected session");
        }
        Ok(response.grants)
    }

    /// Create a one-time bearer token for viewing or controlling a session.
    pub async fn create_session_grant(
        &self,
        session_id: &str,
        permission: RemoteGrantPermission,
    ) -> Result<RemoteCreatedGrant> {
        self.create_session_grant_with_expiry_ms(session_id, permission, None)
            .await
    }

    /// Create a one-time session grant that expires after the requested number
    /// of milliseconds. `None` creates a grant with no expiry.
    pub async fn create_session_grant_with_expiry_ms(
        &self,
        session_id: &str,
        permission: RemoteGrantPermission,
        expires_in_ms: Option<u64>,
    ) -> Result<RemoteCreatedGrant> {
        self.post_session_grant(session_id, permission, expires_in_ms, None, false)
            .await
    }

    /// Create a grant after the owner explicitly approves sharing personal desktop history.
    pub async fn create_session_grant_confirming_personal_desktop_history(
        &self,
        session_id: &str,
        permission: RemoteGrantPermission,
        expires_in_ms: Option<u64>,
    ) -> Result<RemoteCreatedGrant> {
        self.post_session_grant(session_id, permission, expires_in_ms, None, true)
            .await
    }

    /// Create a one-time session grant with full options including an optional
    /// server-bound `participant_name`.
    pub async fn create_session_grant_with_options(
        &self,
        session_id: &str,
        permission: RemoteGrantPermission,
        expires_in_ms: Option<u64>,
        participant_name: Option<&str>,
        confirm_personal_desktop_history: bool,
    ) -> Result<RemoteCreatedGrant> {
        self.post_session_grant(
            session_id,
            permission,
            expires_in_ms,
            participant_name,
            confirm_personal_desktop_history,
        )
        .await
    }

    async fn post_session_grant(
        &self,
        session_id: &str,
        permission: RemoteGrantPermission,
        expires_in_ms: Option<u64>,
        participant_name: Option<&str>,
        confirm_personal_desktop_history: bool,
    ) -> Result<RemoteCreatedGrant> {
        let participant_name = participant_name
            .map(crate::protocol::validate_participant_name)
            .transpose()
            .map_err(|error| anyhow::anyhow!(error))?;
        let url = self.endpoint(&["v2", "sessions", session_id, "grants"])?;
        let response: CreatedSessionGrantResponse = self
            .get_json(self.http.post(url).json(&CreateSessionGrantRequest {
                permission,
                expires_in_ms,
                confirm_personal_desktop_history,
                participant_name,
            }))
            .await
            .context("create Vanora session grant")?;
        check_protocol_version(response.protocol_version)?;
        if response.session_id != session_id || response.permission != permission {
            bail!("Vanora server returned a grant with unexpected session or permission");
        }
        if response.grant_id.is_empty() || response.bearer_token.is_empty() {
            bail!("Vanora server returned an incomplete session grant");
        }
        Ok(RemoteCreatedGrant {
            grant: RemoteSessionGrant {
                grant_id: response.grant_id,
                session_id: response.session_id,
                permission: response.permission,
                created_at_ms: response.created_at_ms,
                revoked_at_ms: response.revoked_at_ms,
                expires_at_ms: response.expires_at_ms,
                participant_name: response.participant_name,
            },
            bearer_token: response.bearer_token,
        })
    }

    /// Revoke one active grant. The owner bearer token is required.
    pub async fn revoke_session_grant(&self, grant_id: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "grants", grant_id])?;
        let response: RevokeSessionGrantResponse = self
            .get_json(self.http.delete(url))
            .await
            .context("revoke Vanora session grant")?;
        check_protocol_version(response.protocol_version)?;
        if !response.revoked || response.grant_id != grant_id {
            bail!("Vanora server returned an unexpected grant revocation response");
        }
        Ok(())
    }

    /// Create a session using the server's configured runtime.
    pub async fn create_session(&self) -> Result<String> {
        let url = self.endpoint(&["v2", "sessions"])?;
        let response: CreatedSessionResponse = self
            .get_json(self.http.post(url))
            .await
            .context("create Vanora server session")?;
        response.into_session_id()
    }

    /// Import the original JSONL bytes into the server's saved session store.
    pub async fn import_session_jsonl(&self, jsonl: Vec<u8>) -> Result<String> {
        anyhow::ensure!(
            jsonl.len() <= MAX_SESSION_IMPORT_BYTES,
            "session import exceeds the {MAX_SESSION_IMPORT_BYTES}-byte limit"
        );
        let url = self.endpoint(&["v2", "sessions", "import"])?;
        let response: CreatedSessionResponse = self
            .get_json(
                self.http
                    .post(url)
                    .header(header::CONTENT_TYPE, "application/x-ndjson")
                    .body(jsonl),
            )
            .await
            .context("import session into Vanora Core")?;
        response.into_session_id()
    }

    /// Import the exported session file at `path` on the Core's own machine,
    /// which the Core reads itself, so no upload limit applies. The owner
    /// bearer token is required.
    pub async fn import_session_file(&self, path: &std::path::Path) -> Result<String> {
        let path = path
            .to_str()
            .context("the session export path is not valid UTF-8")?;
        let url = self.endpoint(&["v2", "sessions", "import-file"])?;
        let response: CreatedSessionResponse = self
            .get_json(
                self.http
                    .post(url)
                    .json(&serde_json::json!({ "path": path })),
            )
            .await
            .context("import session file into Vanora Core")?;
        response.into_session_id()
    }

    /// Create a session using the server's runtime and a stable request ID.
    /// Repeat the same request ID to recover the original session on a retry.
    /// The owner bearer token is required.
    pub async fn create_session_with_request_id(&self, request_id: &str) -> Result<String> {
        let response: CreatedSessionResponse = self
            .post_session_request(request_id, SessionRequestOperation::Create)
            .await
            .context("create Vanora server session with a request ID")?;
        response.into_session_id()
    }

    /// Fork a session through an optional persisted entry. With no entry, the
    /// server copies the active branch through its leaf.
    pub async fn fork_session(
        &self,
        session_id: &str,
        entry_id: Option<&str>,
        position: Option<RemoteForkPosition>,
    ) -> Result<RemoteForkedSession> {
        let url = self.endpoint(&["v2", "sessions", session_id, "fork"])?;
        let response: ForkedSessionResponse = self
            .get_json(
                self.http
                    .post(url)
                    .json(&ForkSessionRequest { entry_id, position }),
            )
            .await
            .context("fork Vanora server session")?;
        response.into_forked_session(session_id)
    }

    /// Fork a session using a stable request ID. Keep the source, entry, and
    /// position the same when retrying. The owner bearer token is required.
    pub async fn fork_session_with_request_id(
        &self,
        session_id: &str,
        entry_id: Option<&str>,
        position: Option<RemoteForkPosition>,
        request_id: &str,
    ) -> Result<RemoteForkedSession> {
        let response: ForkedSessionResponse = self
            .post_session_request(
                request_id,
                SessionRequestOperation::Fork {
                    source_session_id: session_id,
                    selection: ForkSessionRequest { entry_id, position },
                },
            )
            .await
            .context("fork Vanora server session with a request ID")?;
        response.into_forked_session(session_id)
    }

    /// Download a saved session as standalone HTML into a caller-owned writer.
    /// Owner credentials or a grant for this session may authorize the download.
    /// The caller controls flushing and finalization. Interrupted transfers can
    /// leave a partial document in `destination`.
    pub async fn download_session_html(
        &self,
        session_id: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        self.download_session_attachment(
            session_id,
            "export.html",
            "text/html",
            "HTML",
            destination,
        )
        .await
    }

    /// Download a saved session's exact JSONL records using host credentials.
    /// The caller controls flushing and finalization of the destination.
    pub async fn download_session_jsonl(
        &self,
        session_id: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        self.download_session_attachment(
            session_id,
            "export.jsonl",
            "application/x-ndjson",
            "JSONL",
            destination,
        )
        .await
    }

    async fn download_session_attachment(
        &self,
        session_id: &str,
        file_name: &str,
        content_type: &str,
        format: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let url = self.endpoint(&["v2", "sessions", session_id, file_name])?;
        let mut response = self
            .send_request(self.http.get(url).header(header::ACCEPT, content_type))
            .await
            .with_context(|| format!("request Vanora session {format} download"))?;
        let header_token_matches = |name, expected: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|token| token.trim().eq_ignore_ascii_case(expected))
        };
        if response.status() != StatusCode::OK
            || !header_token_matches(header::CONTENT_TYPE, content_type)
            || !header_token_matches(header::CONTENT_DISPOSITION, "attachment")
        {
            bail!("Vanora server did not return a complete {format} attachment");
        }
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("read Vanora session {format}"))?
        {
            destination
                .write_all(&chunk)
                .await
                .with_context(|| format!("write Vanora session {format}"))?;
        }
        Ok(())
    }

    /// Fetch the latest single-page HTML preview on a session's active branch.
    pub async fn download_html_preview(
        &self,
        session_id: &str,
        preview_id: &str,
    ) -> Result<String> {
        if session_id.is_empty() || preview_id.is_empty() {
            bail!("Vanora session and preview IDs must not be empty");
        }
        let url = self.endpoint(&["v2", "sessions", session_id, "previews", preview_id])?;
        self.request_with(
            self.http.get(url).header(header::ACCEPT, "text/html"),
            Self::read_html_preview,
        )
        .await
        .context("request Vanora HTML preview")
    }

    async fn read_html_preview(response: reqwest::Response) -> Result<String> {
        let mut response = Self::check_response(response)?;
        let is_html = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/html"));
        if response.status() != StatusCode::OK || !is_html {
            bail!("Vanora server did not return an HTML preview");
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.context("read Vanora HTML preview")? {
            if chunk.len() > crate::protocol::MAX_HTML_PREVIEW_BYTES.saturating_sub(body.len()) {
                bail!("Vanora HTML preview is too large");
            }
            body.extend_from_slice(&chunk);
        }
        String::from_utf8(body).context("Vanora HTML preview is not valid UTF-8")
    }

    /// Open the versioned WebSocket for one existing session.
    pub async fn connect_session(&self, session_id: &str) -> Result<RemoteSessionConnection> {
        self.connect_session_after(session_id, None).await
    }

    /// Offer the directory-picker Host dispatch protocol on session connections.
    pub fn with_host_coordination(mut self) -> Self {
        self.host_coordination = true;
        self
    }

    /// Also receive Vanora's extensions to the Pi stream on session
    /// connections: runtime warnings and edit previews.
    pub fn with_vanora_extensions(mut self) -> Self {
        self.vanora_extensions = true;
        self
    }

    /// Receive messages and session entries in replies the way Pi's JSONL
    /// RPC encodes them, as `vanora --mode rpc` writes them.
    pub fn with_pi_history(mut self) -> Self {
        self.pi_history = true;
        self
    }

    /// Supply a participant display name for multi-user WebSocket connections.
    /// Grants with a server-bound participant name take precedence on the server.
    pub fn with_participant_name(mut self, name: impl AsRef<str>) -> Result<Self> {
        let validated = crate::protocol::validate_participant_name(name.as_ref())
            .map_err(|error| anyhow::anyhow!(error))?;
        self.participant_name = Some(validated);
        Ok(self)
    }

    /// Return the configured participant display name, if any.
    pub fn participant_name(&self) -> Option<&str> {
        self.participant_name.as_deref()
    }

    /// Reconnect to a session and request events after its last received
    /// session-local cursor. `None` starts at the current live tail.
    pub async fn connect_session_after(
        &self,
        session_id: &str,
        after_cursor: Option<u64>,
    ) -> Result<RemoteSessionConnection> {
        self.connect_session_with_options(session_id, after_cursor, false)
            .await
    }

    /// Open a session WebSocket with live background subagent snapshots.
    pub async fn connect_session_with_subagents(
        &self,
        session_id: &str,
        after_cursor: Option<u64>,
    ) -> Result<RemoteSessionConnection> {
        self.connect_session_with_options(session_id, after_cursor, true)
            .await
    }

    async fn connect_session_with_options(
        &self,
        session_id: &str,
        after_cursor: Option<u64>,
        subagents: bool,
    ) -> Result<RemoteSessionConnection> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let Some(shared) = &self.shared else {
            return self
                .connect_single_session(session_id, after_cursor, subagents)
                .await;
        };
        let options = SubscriptionOptions {
            after: after_cursor,
            subagents,
            host_coordination: self.host_coordination,
            participant_name: self.participant_name.clone(),
            vanora_extensions: self.vanora_extensions,
            pi_history: self.pi_history,
        };
        if let Some((writer, reader)) = shared.subscribe(self, session_id, options).await? {
            return Ok(RemoteSessionConnection {
                session_id: session_id.to_owned(),
                writer: RemoteSessionWriter {
                    stream: SessionWriter::Shared(writer),
                },
                reader: RemoteSessionReader {
                    stream: SessionReader::Shared(reader),
                    last_event_cursor: after_cursor,
                },
            });
        }
        let connection = self
            .connect_single_session(session_id, after_cursor, subagents)
            .await;
        shared.single_session(self, connection.is_ok()).await;
        connection
    }

    /// Open a socket that carries only this session, the way every Core
    /// supports.
    async fn connect_single_session(
        &self,
        session_id: &str,
        after_cursor: Option<u64>,
        subagents: bool,
    ) -> Result<RemoteSessionConnection> {
        let mut websocket_url = self.endpoint(&["v2", "sessions", session_id, "ws"])?;
        if let Some(cursor) = after_cursor {
            websocket_url
                .query_pairs_mut()
                .append_pair("after", &cursor.to_string());
        }
        if subagents {
            websocket_url
                .query_pairs_mut()
                .append_pair("subagents", "true");
        }
        if self.host_coordination {
            websocket_url
                .query_pairs_mut()
                .append_pair("hostDispatchV1", "true");
        }
        if self.vanora_extensions {
            websocket_url
                .query_pairs_mut()
                .append_pair("vanoraExtensions", "true");
        }
        if self.pi_history {
            websocket_url
                .query_pairs_mut()
                .append_pair("piHistory", "true");
        }
        if let Some(participant_name) = &self.participant_name {
            websocket_url
                .query_pairs_mut()
                .append_pair("participantName", participant_name);
        }

        let socket = self
            .connect_websocket(
                websocket_url,
                WEBSOCKET_SUBPROTOCOL,
                MAX_WEBSOCKET_MESSAGE_BYTES,
            )
            .await?;
        let (writer, reader) = socket.split();
        Ok(RemoteSessionConnection {
            session_id: session_id.to_owned(),
            writer: RemoteSessionWriter {
                stream: SessionWriter::Socket(writer),
            },
            reader: RemoteSessionReader {
                stream: SessionReader::Socket(reader),
                last_event_cursor: after_cursor,
            },
        })
    }

    async fn connect_websocket(
        &self,
        websocket_url: Url,
        subprotocol: &'static str,
        max_message_bytes: usize,
    ) -> Result<SessionSocket> {
        self.on_route(
            websocket_url,
            |url| Some(url.clone()),
            |client, url| async move {
                let access = SocketAccess::for_route(self, &client)?;
                if subprotocol == WEBSOCKET_SUBPROTOCOL {
                    client
                        .health()
                        .await
                        .context("check Vanora server protocol before connecting")?;
                }
                let url = self.route_url(&client, url)?;
                let socket = client
                    .open_websocket(url, subprotocol, max_message_bytes)
                    .await?;
                Ok(SessionSocket::new(socket, &client, access))
            },
        )
        .await
    }

    async fn open_websocket(
        &self,
        mut websocket_url: Url,
        subprotocol: &'static str,
        max_message_bytes: usize,
    ) -> Result<RawSocket> {
        let websocket_scheme = match websocket_url.scheme() {
            "http" => "ws",
            "https" => "wss",
            _ => bail!("Vanora server URL must use http or https"),
        };
        websocket_url
            .set_scheme(websocket_scheme)
            .map_err(|_| anyhow::anyhow!("could not convert server URL to WebSocket URL"))?;
        let mut request = websocket_url
            .as_str()
            .into_client_request()
            .context("build Vanora WebSocket request")?;
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, self.authorization()?);
        request.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(subprotocol),
        );

        let websocket_config = WebSocketConfig::default()
            .max_message_size(Some(max_message_bytes))
            .max_frame_size(Some(max_message_bytes))
            .max_write_buffer_size(max_message_bytes + 256 * 1024);
        let (socket, response) = if let Some(socket_path) = &self.unix_socket {
            #[cfg(any(unix, windows))]
            {
                #[cfg(unix)]
                let stream = timeout(
                    CONNECT_TIMEOUT,
                    tokio::net::UnixStream::connect(socket_path.as_path()),
                )
                .await
                .context("timed out connecting to Vanora Unix socket")?
                .context("connect to Vanora Unix socket")?;
                #[cfg(windows)]
                let stream = local_ipc::connect(socket_path).await?;
                let (socket, response) = timeout(
                    CONNECT_TIMEOUT,
                    client_async_with_config(request, stream, Some(websocket_config)),
                )
                .await
                .context("timed out opening Vanora WebSocket")?
                .map_err(websocket_connect_error)
                .context("connect to Vanora WebSocket")?;
                (RawSocket::Unix(socket), response)
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = socket_path;
                bail!("Vanora local Unix socket connections are not supported on this platform");
            }
        } else {
            let connector = self
                .websocket_tls
                .as_ref()
                .map(|config| Connector::Rustls(Arc::clone(config)));
            let (socket, response) = timeout(
                CONNECT_TIMEOUT,
                connect_async_tls_with_config(request, Some(websocket_config), false, connector),
            )
            .await
            .context("timed out opening Vanora WebSocket")?
            .map_err(websocket_connect_error)
            .context("connect to Vanora WebSocket")?;
            (RawSocket::Tcp(socket), response)
        };
        let selected_protocol = response
            .headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok());
        if selected_protocol != Some(subprotocol) {
            return Err(ProtocolVersionMismatchError::WebSocketSubprotocol {
                expected: subprotocol,
            }
            .into());
        }

        Ok(socket)
    }

    /// Send a request that already names its route and credential.
    async fn execute(&self, request: reqwest::Request) -> Result<reqwest::Response> {
        #[cfg(windows)]
        if let Some(socket_path) = &self.unix_socket {
            return local_ipc::execute(socket_path, request).await;
        }
        Ok(self.http.execute(request).await?)
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base_url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Vanora server URL cannot contain path segments"))?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    async fn send_request(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.request_with(request, async |response| Self::check_response(response))
            .await
    }

    fn check_response(response: reqwest::Response) -> Result<reqwest::Response> {
        let status = response.status();
        if !status.is_success() {
            return Err(
                RemoteServerHttpError::from_response(status, response.headers(), None).into(),
            );
        }
        Ok(response)
    }

    /// [`Self::check_response`], whose error also has the reason that the
    /// server gives in the body.
    async fn check_response_with_reason(
        mut response: reqwest::Response,
    ) -> Result<reqwest::Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let mut body = Vec::new();
        while body.len() <= MAX_ERROR_BODY_BYTES
            && let Ok(Some(chunk)) = response.chunk().await
        {
            body.extend_from_slice(&chunk);
        }
        let error = anyhow::Error::new(RemoteServerHttpError::from_response(
            response.status(),
            response.headers(),
            Some(&body),
        ));
        Err(match error_body_reason(&body) {
            Some(reason) => error.context(reason),
            None => error,
        })
    }

    async fn get_json<T>(&self, request: reqwest::RequestBuilder) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        self.request_with(request, async |response| {
            read_json_with_limit(Self::check_response(response)?, MAX_JSON_RESPONSE_BYTES).await
        })
        .await
    }

    async fn post_session_request<T>(
        &self,
        request_id: &str,
        operation: SessionRequestOperation<'_>,
    ) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        validate_request_id(request_id)?;
        let url = self.endpoint(&["v2", "session-requests"])?;
        self.get_json(self.http.post(url).json(&SessionRequest {
            request_id,
            operation,
        }))
        .await
    }

    async fn set_session_archived(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<SessionArchiveResponse> {
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let url = self.endpoint(&["v2", "sessions", session_id, "archive"])?;
        let (request, context) = if archived {
            (self.http.put(url), "archive Vanora server session")
        } else {
            (self.http.delete(url), "restore Vanora server session")
        };
        let response: SessionArchiveResponse = self.get_json(request).await.context(context)?;
        check_protocol_version(response.protocol_version)?;
        if response.session_id != session_id || response.archived_at_ms.is_some() != archived {
            bail!("Vanora server returned an unexpected session archive state");
        }
        Ok(response)
    }

    async fn session_summaries(&self, archived: bool) -> Result<Vec<SessionListItem>> {
        let response = self.session_list_response(archived).await?;
        let summaries = response
            .session_summaries
            .context("Vanora server does not provide session summaries")?;
        if summaries.len() != response.sessions.len()
            || summaries
                .iter()
                .zip(&response.sessions)
                .any(|(summary, session_id)| {
                    summary.session_id != *session_id
                        || summary.archived_at_ms.is_some() != archived
                })
        {
            bail!("Vanora server returned inconsistent session summaries");
        }
        Ok(summaries)
    }

    async fn session_list_response(&self, archived: bool) -> Result<SessionListResponse> {
        let mut url = self.endpoint(&["v2", "sessions"])?;
        if archived {
            url.query_pairs_mut().append_pair("archived", "true");
        }
        let response: SessionListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list Vanora server sessions")?;
        check_protocol_version(response.protocol_version)?;
        Ok(response)
    }
}

fn parse_ca_certificates(pem_bundle: &[u8]) -> Result<Vec<CertificateDer<'static>>> {
    const BEGIN_CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----";
    const END_CERTIFICATE: &str = "-----END CERTIFICATE-----";

    let mut remaining = std::str::from_utf8(pem_bundle)
        .context("additional CA certificate bundle is not UTF-8 PEM")?
        .trim();
    let mut certificates = Vec::new();
    while !remaining.is_empty() {
        let body = remaining
            .strip_prefix(BEGIN_CERTIFICATE)
            .context("additional CA bundle must contain only PEM CERTIFICATE blocks")?;
        let (encoded, trailing) = body
            .split_once(END_CERTIFICATE)
            .context("additional CA certificate is missing its PEM end marker")?;
        let encoded: String = encoded
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace())
            .collect();
        if encoded.is_empty() {
            bail!("additional CA certificate has an empty PEM body");
        }
        let der = STANDARD
            .decode(encoded.as_bytes())
            .context("decode additional CA certificate PEM body")?;
        if der.is_empty() {
            bail!("additional CA certificate has an empty DER body");
        }

        let certificate = CertificateDer::from(der);
        RootCertStore::empty()
            .add(certificate.clone())
            .context("additional CA PEM block is not a valid X.509 certificate")?;
        certificates.push(certificate);
        remaining = trailing.trim();
    }

    if certificates.is_empty() {
        bail!("additional CA bundle must contain at least one PEM CERTIFICATE block");
    }
    Ok(certificates)
}

fn build_websocket_tls_config(
    additional_roots: &[CertificateDer<'static>],
) -> Result<Arc<ClientConfig>> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let native_roots = rustls_native_certs::load_native_certs();
    root_store.add_parsable_certificates(native_roots.certs);
    for (index, certificate) in additional_roots.iter().enumerate() {
        root_store
            .add(certificate.clone())
            .with_context(|| format!("add additional WebSocket CA root {}", index + 1))?;
    }

    build_tls_config(root_store)
}

fn build_tls_config(root_store: RootCertStore) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configure WebSocket TLS protocol versions")?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionListResponse {
    protocol_version: u32,
    sessions: Vec<String>,
    #[serde(default)]
    session_summaries: Option<Vec<SessionListItem>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedSessionResponse {
    protocol_version: u32,
    session_id: String,
}

impl CreatedSessionResponse {
    fn into_session_id(self) -> Result<String> {
        check_protocol_version(self.protocol_version)?;
        if self.session_id.is_empty() {
            bail!("Vanora server returned an empty session ID");
        }
        Ok(self.session_id)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteAccess {
    Owner,
    Paired {
        #[serde(rename = "deviceId")]
        device_id: String,
    },
    Grant {
        #[serde(rename = "grantId")]
        grant_id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        permission: RemoteGrantPermission,
        #[serde(rename = "expiresAtMs", default)]
        expires_at_ms: Option<u64>,
        #[serde(rename = "participantName", default)]
        participant_name: Option<String>,
    },
}

impl RemoteAccess {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Owner | Self::Paired { .. } => None,
            Self::Grant { session_id, .. } => Some(session_id),
        }
    }

    /// Return the grant's expiration time in Unix milliseconds, if it expires.
    pub fn expires_at_ms(&self) -> Option<u64> {
        match self {
            Self::Owner | Self::Paired { .. } => None,
            Self::Grant { expires_at_ms, .. } => *expires_at_ms,
        }
    }

    /// Return the server-bound participant name for a grant principal, if any.
    pub fn participant_name(&self) -> Option<&str> {
        match self {
            Self::Owner | Self::Paired { .. } => None,
            Self::Grant {
                participant_name, ..
            } => participant_name.as_deref(),
        }
    }

    /// Return this principal's stable session participant ID.
    pub fn participant_id(&self) -> String {
        match self {
            Self::Owner => "owner".to_owned(),
            Self::Paired { device_id } => format!("paired:{device_id}"),
            Self::Grant { grant_id, .. } => format!("grant:{grant_id}"),
        }
    }

    pub fn is_owner(&self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn is_view_only(&self) -> bool {
        matches!(
            self,
            Self::Grant {
                permission: RemoteGrantPermission::View,
                ..
            }
        )
    }

    pub fn is_message_only(&self) -> bool {
        matches!(
            self,
            Self::Grant {
                permission: RemoteGrantPermission::Message,
                ..
            }
        )
    }

    /// Whether this principal may control session lifecycle, settings, model
    /// selection, `!bash`, or aborts.
    pub fn can_control_session(&self) -> bool {
        !self.is_view_only() && !self.is_message_only()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteGrantPermission {
    View,
    Message,
    Full,
}

impl std::fmt::Display for RemoteGrantPermission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::View => "view",
            Self::Message => "message",
            Self::Full => "full",
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionGrant {
    pub grant_id: String,
    pub session_id: String,
    pub permission: RemoteGrantPermission,
    pub created_at_ms: u64,
    pub revoked_at_ms: Option<u64>,
    pub expires_at_ms: Option<u64>,
    #[serde(default)]
    pub participant_name: Option<String>,
}

pub struct RemoteCreatedGrant {
    pub grant: RemoteSessionGrant,
    pub bearer_token: String,
}

/// Position of the copied branch relative to a selected session entry.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteForkPosition {
    At,
    Before,
}

/// Result of creating a branch from another persisted session.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteForkedSession {
    pub source_session_id: String,
    pub session_id: String,
    pub selected_text: Option<String>,
    #[serde(default)]
    pub selected_images: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccessResponse {
    protocol_version: u32,
    principal: RemoteAccess,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: String,
    protocol_version: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelListResponse {
    protocol_version: u32,
    models: Vec<RemoteModel>,
}

/// Safe model metadata returned by the Vanora server model catalog.
///
/// This Pi-compatible subset is sufficient to display and select a model. It
/// deliberately omits server-side endpoints, headers, and credentials.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModel {
    #[serde(default)]
    pub rank: i64,
    pub label: Option<String>,
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: String,
    pub reasoning: bool,
    pub input: Vec<String>,
    pub context_window: u64,
    pub max_tokens: u64,
    /// Whether the server accepts the Fast serving tier for this model.
    #[serde(default)]
    pub supports_fast: bool,
    /// What Fast buys on this model, as the server describes it. The server
    /// owns the wording because only it knows which provider served the model.
    #[serde(default)]
    pub fast_description: Option<String>,
}

/// Health status returned by a compatible Vanora host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteServerHealth {
    pub status: String,
    pub protocol_version: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionGrantListResponse {
    protocol_version: u32,
    session_id: String,
    grants: Vec<RemoteSessionGrant>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionGrantRequest {
    permission: RemoteGrantPermission,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in_ms: Option<u64>,
    confirm_personal_desktop_history: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    participant_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedSessionGrantResponse {
    protocol_version: u32,
    grant_id: String,
    session_id: String,
    permission: RemoteGrantPermission,
    created_at_ms: u64,
    revoked_at_ms: Option<u64>,
    expires_at_ms: Option<u64>,
    #[serde(default)]
    participant_name: Option<String>,
    bearer_token: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForkSessionRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<RemoteForkPosition>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionRequest<'a> {
    request_id: &'a str,
    #[serde(flatten)]
    operation: SessionRequestOperation<'a>,
}

#[derive(Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum SessionRequestOperation<'a> {
    Create,
    Fork {
        source_session_id: &'a str,
        #[serde(flatten)]
        selection: ForkSessionRequest<'a>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkedSessionResponse {
    protocol_version: u32,
    source_session_id: String,
    session_id: String,
    selected_text: Option<String>,
    #[serde(default)]
    selected_images: Vec<serde_json::Value>,
}

impl ForkedSessionResponse {
    fn into_forked_session(self, source_session_id: &str) -> Result<RemoteForkedSession> {
        check_protocol_version(self.protocol_version)?;
        if self.source_session_id != source_session_id
            || self.session_id.is_empty()
            || self.session_id == source_session_id
        {
            bail!("Vanora server returned a fork with unexpected session IDs");
        }
        Ok(RemoteForkedSession {
            source_session_id: self.source_session_id,
            session_id: self.session_id,
            selected_text: self.selected_text,
            selected_images: self.selected_images,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeSessionGrantResponse {
    protocol_version: u32,
    grant_id: String,
    revoked: bool,
}

pub(crate) async fn read_json_with_limit<T>(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        bail!("Vanora server JSON response exceeds the {max_bytes}-byte limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read Vanora server response")?
    {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            bail!("Vanora server JSON response exceeds the {max_bytes}-byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).context("decode Vanora server response")
}

fn validate_request_id(request_id: &str) -> Result<()> {
    if request_id.trim().is_empty() || request_id.len() > MAX_RPC_REQUEST_ID_BYTES {
        bail!("Vanora request ID must contain 1 to {MAX_RPC_REQUEST_ID_BYTES} UTF-8 bytes");
    }
    Ok(())
}

fn check_protocol_version(version: u32) -> Result<()> {
    if version != PROTOCOL_VERSION {
        return Err(ProtocolVersionMismatchError::HttpVersion {
            server_version: version,
        }
        .into());
    }
    Ok(())
}

/// A connected session, split into independently usable read/write halves so a
/// peer can receive events and requests while sending commands. It has a socket
/// of its own, or a part of one with a [`SharedConnection`].
pub struct RemoteSessionConnection {
    session_id: String,
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
}

impl RemoteSessionConnection {
    /// Return the ID of the attached session.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Split this connection into the command writer and event reader. The
    /// session is detached once both are dropped.
    pub fn into_parts(self) -> (RemoteSessionWriter, RemoteSessionReader) {
        (self.writer, self.reader)
    }
}

// One value exists per open session, so the socket's size costs less than a
// box around every one of them would.
#[allow(clippy::large_enum_variant)]
enum SessionWriter {
    Socket(SessionSocketWriter),
    Shared(shared::SubscriptionWriter),
}

#[allow(clippy::large_enum_variant)]
enum SessionReader {
    Socket(SessionSocketReader),
    Shared(shared::SubscriptionReader),
}

/// The half of a session connection that sends typed Vanora RPC records.
pub struct RemoteSessionWriter {
    stream: SessionWriter,
}

/// Measure a protocol input record's encoded JSON size without allocating a
/// second full-size buffer for large image prompts.
pub fn serialized_record_size(record: &RpcInputRecord) -> Result<usize> {
    serialized_json_size(record).context("measure Vanora RPC input record")
}

async fn websocket_write(
    write: impl Future<Output = std::result::Result<(), WebSocketError>>,
    operation: &'static str,
) -> Result<()> {
    timeout(WEBSOCKET_WRITE_TIMEOUT, write)
        .await
        .with_context(|| format!("timed out trying to {operation}"))?
        .context(operation)
}

impl RemoteSessionWriter {
    /// Send one record's JSON. An error means it may not have been written.
    async fn send_text(&mut self, record: String, operation: &'static str) -> Result<()> {
        match &mut self.stream {
            SessionWriter::Socket(socket) => {
                for message in fragments::text_messages(record) {
                    websocket_write(socket.send(message), operation).await?;
                }
                Ok(())
            }
            SessionWriter::Shared(subscription) => {
                subscription.send_text(&record).await.context(operation)
            }
        }
    }

    /// Serialize and send one protocol command or interaction response.
    pub async fn send_record(&mut self, record: RpcInputRecord) -> Result<()> {
        let size = serialized_record_size(&record)?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora WebSocket record is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        let record = serde_json::to_string(&record).context("serialize Vanora RPC input")?;
        self.send_text(record, "send Vanora WebSocket record").await
    }

    /// Send a command with a stable request ID for safe retries after a
    /// reconnect. Reuse the same ID and command payload when retrying; use a
    /// fresh ID for a new operation. The command's own `id` remains a
    /// per-connection response correlation ID.
    pub async fn send_request(
        &mut self,
        request_id: impl Into<String>,
        command: RpcCommand,
    ) -> Result<()> {
        self.send_envelope(RpcRequestEnvelope::new(request_id, command))
            .await
    }

    /// Ask, stop, or list side questions (`/btw`). Their answers come back on
    /// this connection only.
    pub async fn send_side_question(
        &mut self,
        request: &crate::protocol::SideQuestionControlRequest,
    ) -> Result<()> {
        let size = serialized_json_size(request).context("measure Vanora side question")?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora side question is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        let record = serde_json::to_string(request).context("serialize Vanora side question")?;
        self.send_text(record, "send Vanora side question").await
    }

    /// Write a typed envelope once, including one for a member's isolated prompt.
    pub(crate) async fn send_envelope(&mut self, envelope: RpcRequestEnvelope) -> Result<()> {
        validate_request_id(&envelope.request_id)?;
        let size =
            serialized_json_size(&envelope).context("measure Vanora idempotent RPC request")?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora WebSocket request is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        let record =
            serde_json::to_string(&envelope).context("serialize Vanora idempotent RPC request")?;
        self.send_text(record, "send Vanora idempotent WebSocket request")
            .await
    }

    pub(crate) async fn send_ping(&mut self) -> Result<()> {
        match &mut self.stream {
            SessionWriter::Socket(socket) => {
                websocket_write(
                    socket.send(Message::Ping(Default::default())),
                    "send Vanora WebSocket ping",
                )
                .await
            }
            SessionWriter::Shared(subscription) => subscription.ping(),
        }
    }

    /// Detach from the session. On a shared connection the other sessions stay
    /// attached.
    pub async fn close(&mut self) -> Result<()> {
        match &mut self.stream {
            SessionWriter::Socket(socket) => {
                websocket_write(socket.close(), "close Vanora session WebSocket").await
            }
            SessionWriter::Shared(subscription) => {
                subscription.close();
                Ok(())
            }
        }
    }
}

pub(crate) enum RemoteSessionFrame {
    Record(Box<RpcOutputRecord>),
    Control,
}

/// The half of a session connection that receives typed Vanora RPC records.
pub struct RemoteSessionReader {
    stream: SessionReader,
    last_event_cursor: Option<u64>,
}

impl RemoteSessionReader {
    /// Return the cursor of the last session event received on this connection.
    ///
    /// Save this value before reconnecting and pass it to
    /// [`RemotePeer::connect_session_after`] to replay retained events.
    /// The server may still require the caller to resynchronize the persisted
    /// session state if the cursor is outside the retained event window.
    pub fn last_event_cursor(&self) -> Option<u64> {
        self.last_event_cursor
    }

    /// Receive the next protocol record, or `None` when the server ends the
    /// connection. Binary and malformed server messages are reported as errors.
    pub async fn receive_record(&mut self) -> Result<Option<RpcOutputRecord>> {
        loop {
            match self.receive_frame().await? {
                Some(RemoteSessionFrame::Record(record)) => return Ok(Some(*record)),
                Some(RemoteSessionFrame::Control) => {}
                None => return Ok(None),
            }
        }
    }

    pub(crate) async fn receive_frame(&mut self) -> Result<Option<RemoteSessionFrame>> {
        let socket = match &mut self.stream {
            SessionReader::Socket(socket) => socket,
            SessionReader::Shared(subscription) => {
                let frame = subscription.receive().await?;
                if let Some(RemoteSessionFrame::Record(record)) = &frame
                    && let RpcOutputRecord::SessionEvent(event) = &**record
                {
                    self.last_event_cursor = Some(event.cursor);
                }
                return Ok(frame);
            }
        };
        loop {
            match socket.next().await {
                None | Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Err(error)) => return Err(error).context("read Vanora session WebSocket"),
                Some(Ok(Message::Text(text))) => {
                    let record = serde_json::from_str(text.as_str())
                        .context("decode Vanora WebSocket record")?;
                    if let RpcOutputRecord::SessionEvent(event) = &record {
                        self.last_event_cursor = Some(event.cursor);
                    }
                    return Ok(Some(RemoteSessionFrame::Record(Box::new(record))));
                }
                Some(Ok(Message::Binary(_))) => {
                    bail!("Vanora server sent a binary WebSocket record; expected JSON text");
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    return Ok(Some(RemoteSessionFrame::Control));
                }
                Some(Ok(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_client_rejects_redirects_without_forwarding_bearer_token() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let redirector = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirector_url = format!("http://{}", redirector.local_addr().unwrap());
        let redirect_task = tokio::spawn(async move {
            let (mut stream, _) = redirector.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let reply = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/v2/health\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(reply.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let peer = RemotePeer::new(&redirector_url, "secret-token").unwrap();
        let error = peer.health().await.unwrap_err();
        let http = error.downcast_ref::<RemoteServerHttpError>().unwrap();
        assert_eq!(http.status(), 302);
        redirect_task.await.unwrap();
    }

    #[tokio::test]
    async fn get_json_enforces_response_size_cap_for_declared_and_chunked_bodies() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let body = format!(
            r#"{{"status":"ok","protocolVersion":{PROTOCOL_VERSION},"padding":"{}"}}"#,
            "a".repeat(MAX_JSON_RESPONSE_BYTES)
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for chunked in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                if chunked {
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(headers.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
                } else {
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(headers.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                }
                let _ = stream.shutdown().await;
            }
        });

        let peer = RemotePeer::new(&base_url, "test-token").unwrap();
        // A declared length over the cap is rejected before the body is read;
        // an unbounded chunked body with no declared length is rejected while
        // streaming. The body is valid health JSON either way, so a missing
        // cap would make the call succeed instead of failing on decoding.
        assert!(
            peer.health().await.is_err(),
            "declared oversized response was accepted"
        );
        assert!(
            peer.health().await.is_err(),
            "chunked oversized response was accepted"
        );
        server.await.unwrap();
    }

    #[test]
    fn message_grant_is_message_only_and_cannot_control_the_session() {
        let message_access = RemoteAccess::Grant {
            grant_id: "grant-123".to_owned(),
            session_id: "sess-1".to_owned(),
            permission: RemoteGrantPermission::Message,
            expires_at_ms: None,
            participant_name: Some("Alice".to_owned()),
        };
        assert!(message_access.is_message_only());
        assert!(!message_access.can_control_session());
    }
}
