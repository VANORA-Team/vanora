//! Stdio JSON-RPC server exposing Vanora agent sessions over MCP.
//!
//! External orchestrators and MCP hosts launch `vanora --mode mcp` and invoke
//! `vanora` (start a session) and `vanora_reply` (continue a session by
//! `sessionId`). Transport framing, protocol negotiation, request cancellation,
//! progress heartbeats, and log-level filtering live here so frontends only
//! supply session lifecycle and runtime configuration through [`McpAgentBackend`].
//!
//! Two kinds of clients are served, on the same connection if need be. Those of
//! 2025-11-25 and earlier open with `initialize`. Those of 2026-07-28 send no
//! handshake: each request describes itself in `_meta` and is judged by that alone.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::{Instant, interval_at, timeout},
};

use crate::runtime::{
    AgentSession, CancellationToken, SessionId, SessionSnapshot,
    mcp::stateless::{
        CLIENT_CAPABILITIES, CLIENT_INFO, LOG_LEVEL, PROTOCOL_VERSION, SERVER_INFO,
        UNSUPPORTED_VERSION, VERSION as STATELESS_PROTOCOL_VERSION,
    },
    permissions::SandboxMode,
    persistence::append_session_entry,
};

/// The newest revision `initialize` can agree on.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
/// The revisions `initialize` can agree on. The stateless 2026-07-28 revision
/// has no handshake, so it is not among them.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const TOOL_VANORA: &str = "vanora";
pub const TOOL_VANORA_REPLY: &str = "vanora_reply";

/// Environment marker set on child MCP servers launched inside an MCP server
/// session so nested `vanora --mode mcp` configurations cannot recurse.
pub const MCP_SERVER_DEPTH_ENV: &str = "VANORA_MCP_SERVER_DEPTH";

pub const DEFAULT_MAX_CONCURRENCY: usize = 4;

const MAX_REQUEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PENDING_MESSAGES: usize = 64;
const MAX_ACTIVE_CALLS: usize = 64;
const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const RESERVED_RESPONSE_CAPACITY: usize = MAX_ACTIVE_CALLS + 16;
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stateless client may keep the discovery result and the tool list.
/// Both stay the same for as long as the server runs.
const RESULT_TTL_MS: u64 = 60 * 60 * 1000;

const SERVER_INSTRUCTIONS: &str = "Use `vanora` to run a coding task in a new Vanora agent session \
and `vanora_reply` with the returned `sessionId` to continue that session.";

/// Execution mode for a new MCP-managed Vanora session.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpSessionMode {
    #[default]
    Code,
    Plan,
}

/// Parameters accepted by the `vanora` MCP tool.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VanoraToolRequest {
    pub prompt: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    #[serde(default)]
    pub mode: Option<McpSessionMode>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "developerInstructions")]
    pub developer_instructions: Option<String>,
}

const SESSION_REQUEST_ENTRY_KIND: &str = "mcp_session_request";

/// What the `vanora` call that started a session asked for. It is saved with
/// the session, so a server that opens the session again keeps to it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct McpSessionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
}

impl McpSessionRequest {
    /// Save what was asked for with the new session of `agent`.
    pub fn record(&self, agent: &AgentSession) -> Result<()> {
        if *self != Self::default() {
            append_session_entry(
                agent.persistence.as_ref(),
                &agent.read_snapshot,
                SESSION_REQUEST_ENTRY_KIND,
                serde_json::to_value(self)?,
            )?;
        }
        Ok(())
    }

    /// What was asked for when the session in `snapshot` was started. It holds
    /// on every branch of the session. Other sessions have no such record.
    pub fn recorded(snapshot: &SessionSnapshot) -> Result<Self> {
        let entry = snapshot
            .entries
            .iter()
            .rfind(|entry| entry.kind == SESSION_REQUEST_ENTRY_KIND);
        match entry {
            Some(entry) => serde_json::from_value(entry.data.clone())
                .context("read the request that started this session"),
            None => Ok(Self::default()),
        }
    }
}

/// Parameters accepted by the `vanora_reply` MCP tool.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VanoraReplyRequest {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub prompt: String,
}

/// Structured result of one completed `vanora` or `vanora_reply` turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSessionOutcome {
    pub session_id: SessionId,
    pub content: String,
    pub stop_reason: String,
    pub cwd: PathBuf,
}

/// Tool-level result returned to the MCP caller (`Err` maps to `isError: true`).
pub type McpToolOutcome = std::result::Result<McpSessionOutcome, String>;

/// RFC 5424 severity levels by which clients choose their `notifications/message`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum McpLogLevel {
    Debug = 0,
    Info = 1,
    Notice = 2,
    Warning = 3,
    Error = 4,
    Critical = 5,
    Alert = 6,
    Emergency = 7,
}

impl McpLogLevel {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Debug),
            1 => Some(Self::Info),
            2 => Some(Self::Notice),
            3 => Some(Self::Warning),
            4 => Some(Self::Error),
            5 => Some(Self::Critical),
            6 => Some(Self::Alert),
            7 => Some(Self::Emergency),
            _ => None,
        }
    }
}

const LOG_LEVEL_UNSET: u8 = u8::MAX;

/// Least severe level of the log messages a call may send.
///
/// Calls after a handshake share one threshold, updated by `logging/setLevel`.
/// Before the client explicitly configures a level, `Info` and above are emitted
/// so tool lifecycle summaries reach hosts that subscribe to server notifications
/// without calling `logging/setLevel`.
#[derive(Default)]
struct LogThreshold(AtomicU8);

impl LogThreshold {
    fn new() -> Self {
        Self(AtomicU8::new(McpLogLevel::Info as u8))
    }

    /// The threshold of one stateless request, which gets no log messages
    /// unless it names a level.
    fn for_request(level: Option<McpLogLevel>) -> Self {
        Self(AtomicU8::new(
            level.map_or(LOG_LEVEL_UNSET, |level| level as u8),
        ))
    }

    fn set(&self, level: McpLogLevel) {
        self.0.store(level as u8, Ordering::Relaxed);
    }

    fn allows(&self, level: McpLogLevel) -> bool {
        let raw = self.0.load(Ordering::Relaxed);
        if raw == LOG_LEVEL_UNSET {
            return false;
        }
        McpLogLevel::from_u8(raw).is_some_and(|threshold| level >= threshold)
    }
}

/// Per-call handle for cancellation, progress heartbeats, and MCP log events.
#[derive(Clone)]
pub struct McpCallContext {
    cancellation: CancellationToken,
    progress_token: Option<Value>,
    progress_counter: Arc<AtomicU64>,
    outbound: mpsc::Sender<Value>,
    log_threshold: Arc<LogThreshold>,
}

impl McpCallContext {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Emit `notifications/progress` when the caller attached a `_meta.progressToken`.
    pub fn report_progress(&self, message: Option<&str>) {
        let Some(token) = &self.progress_token else {
            return;
        };
        let step = self.progress_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let mut params = json!({
            "progressToken": token,
            "progress": step,
        });
        if let Some(message) = message.filter(|text| !text.is_empty()) {
            params["message"] = Value::String(message.to_owned());
        }
        self.try_send_notification(json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        }));
    }

    /// Emit `notifications/message` when `level` meets the active log threshold.
    pub fn log(&self, level: McpLogLevel, data: Value) {
        if !self.log_threshold.allows(level) {
            return;
        }
        self.try_send_notification(json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": level,
                "logger": "vanora",
                "data": data,
            },
        }));
    }

    fn try_send_notification(&self, frame: Value) {
        // The client has given up on a cancelled call and expects nothing more
        // for it, while the turn may still report how it winds down.
        if self.cancellation.is_cancelled() {
            return;
        }
        // Reserve channel headroom for JSON-RPC responses while preserving FIFO
        // wire ordering between in-turn notifications and the final response.
        if self.outbound.capacity() > RESERVED_RESPONSE_CAPACITY {
            let _ = self.outbound.try_send(frame);
        }
    }
}

/// Session execution backend supplied by the frontend (`vanora` CLI).
pub trait McpAgentBackend: Send + Sync + 'static {
    /// Process-level sandbox ceiling advertised in tool annotations and enforced on calls.
    fn max_sandbox_mode(&self) -> SandboxMode;

    /// Maximum number of `tools/call` executions allowed to run concurrently.
    fn max_concurrency(&self) -> usize {
        DEFAULT_MAX_CONCURRENCY
    }

    fn start_session(
        &self,
        request: VanoraToolRequest,
        context: McpCallContext,
    ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>>;

    fn reply_session(
        &self,
        request: VanoraReplyRequest,
        context: McpCallContext,
    ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>>;

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// Return `true` when `requested` grants broader access than `ceiling`.
pub fn sandbox_exceeds_ceiling(requested: SandboxMode, ceiling: SandboxMode) -> bool {
    sandbox_rank(requested) > sandbox_rank(ceiling)
}

const fn sandbox_rank(mode: SandboxMode) -> u8 {
    match mode {
        SandboxMode::ReadOnly => 0,
        SandboxMode::WorkspaceWrite => 1,
        SandboxMode::DangerFullAccess => 2,
    }
}

/// Format the text block returned alongside `structuredContent`.
///
/// Including `[vanora sessionId: ...]` in the text block ensures MCP hosts that
/// strip `structuredContent` before feeding tool output back to their model can
/// still pass the session ID to `vanora_reply`.
pub fn format_outcome_text(content: &str, session_id: SessionId) -> String {
    if content.trim().is_empty() {
        format!("[vanora sessionId: {session_id}]")
    } else {
        format!("{content}\n\n[vanora sessionId: {session_id}]")
    }
}

/// Serve the Vanora MCP server over newline-delimited JSON-RPC streams.
pub async fn serve_stdio(
    backend: Arc<dyn McpAgentBackend>,
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let calls = Arc::new(ActiveCalls::default());
    let disconnected = CancellationToken::new();
    let (incoming_tx, incoming_rx) = mpsc::channel(MAX_PENDING_MESSAGES);
    let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_CHANNEL_CAPACITY);

    let reader_disconnected = disconnected.clone();
    let reader_calls = Arc::clone(&calls);
    let reader_outbound = outbound_tx.clone();
    let read_loop = async move {
        let result = receive(
            &mut input,
            &reader_disconnected,
            &reader_calls,
            incoming_tx,
            &reader_outbound,
        )
        .await;
        reader_disconnected.cancel();
        reader_calls.cancel_all();
        result
    };

    let serve_disconnected = disconnected.clone();
    let serve_calls = Arc::clone(&calls);
    let serve_backend = Arc::clone(&backend);
    let serve_loop = async move {
        let result = dispatch_loop(
            serve_backend,
            &serve_calls,
            outbound_tx,
            &serve_disconnected,
            incoming_rx,
        )
        .await;
        serve_disconnected.cancel();
        serve_calls.cancel_all();
        result
    };

    let write_loop = write_frames(&mut output, outbound_rx);

    let (read_result, serve_result, write_result) = tokio::join!(read_loop, serve_loop, write_loop);
    let _ = timeout(SHUTDOWN_DRAIN_TIMEOUT, backend.shutdown()).await;
    read_result.and(serve_result).and(write_result)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum RequestKey {
    Signed(i64),
    Unsigned(u64),
    Text(String),
}

impl RequestKey {
    fn from_json(id: &Value) -> Option<Self> {
        if let Some(value) = id.as_u64() {
            Some(Self::Unsigned(value))
        } else if let Some(value) = id.as_i64() {
            Some(Self::Signed(value))
        } else {
            id.as_str().map(|value| Self::Text(value.to_owned()))
        }
    }
}

#[derive(Default)]
struct ActiveCalls(Mutex<HashMap<RequestKey, CancellationToken>>);

impl ActiveCalls {
    fn reserve(self: &Arc<Self>, id: &Value) -> std::result::Result<CallLease, RpcError> {
        let Some(key) = RequestKey::from_json(id) else {
            return Err(INVALID_REQUEST);
        };
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if active.contains_key(&key) {
            return Err(RpcError::new(-32600, "Duplicate active MCP request ID."));
        }
        if active.len() >= MAX_ACTIVE_CALLS {
            return Err(RpcError::new(
                -32001,
                "MCP server has too many active requests.",
            ));
        }
        let token = CancellationToken::new();
        active.insert(key.clone(), token.clone());
        Ok(CallLease {
            calls: Arc::clone(self),
            key,
            token,
        })
    }

    fn cancel(&self, id: &Value) {
        let Some(key) = RequestKey::from_json(id) else {
            return;
        };
        let active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = active.get(&key) {
            token.cancel();
        }
    }

    fn cancel_all(&self) {
        let active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for token in active.values() {
            token.cancel();
        }
    }
}

struct CallLease {
    calls: Arc<ActiveCalls>,
    key: RequestKey,
    token: CancellationToken,
}

impl Drop for CallLease {
    fn drop(&mut self) {
        self.calls
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

enum IncomingMessage {
    Initialized,
    Request {
        id: Value,
        method: String,
        params: Value,
        lease: Option<CallLease>,
    },
    Error {
        id: Value,
        error: RpcError,
    },
}

#[derive(Clone, Debug)]
struct RpcError {
    code: i32,
    message: &'static str,
    data: Option<Value>,
}

const PARSE_ERROR: RpcError = RpcError::new(-32700, "Invalid JSON.");
const INVALID_REQUEST: RpcError = RpcError::new(-32600, "Invalid MCP request.");
const METHOD_NOT_FOUND: RpcError = RpcError::new(-32601, "Unknown MCP method.");
const INVALID_PARAMS: RpcError = RpcError::new(-32602, "Invalid MCP request parameters.");
const NOT_INITIALIZED: RpcError = RpcError::new(-32002, "The MCP connection is not initialized.");

impl RpcError {
    const fn new(code: i32, message: &'static str) -> Self {
        Self {
            code,
            message,
            data: None,
        }
    }

    fn response(self, id: Value) -> Value {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
        });
        if let Some(data) = self.data {
            error["data"] = data;
        }
        json!({"jsonrpc": "2.0", "id": id, "error": error})
    }
}

fn decode(record: &[u8], calls: &Arc<ActiveCalls>) -> Option<IncomingMessage> {
    let Ok(message) = serde_json::from_slice::<Value>(record) else {
        return Some(IncomingMessage::Error {
            id: Value::Null,
            error: PARSE_ERROR,
        });
    };
    let Some(object) = message.as_object() else {
        return Some(IncomingMessage::Error {
            id: Value::Null,
            error: INVALID_REQUEST,
        });
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(IncomingMessage::Error {
            id: Value::Null,
            error: INVALID_REQUEST,
        });
    }
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
    else {
        return Some(IncomingMessage::Error {
            id: Value::Null,
            error: INVALID_REQUEST,
        });
    };
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));

    let Some(id) = object.get("id") else {
        if params.is_object() {
            match method {
                "notifications/initialized" => return Some(IncomingMessage::Initialized),
                "notifications/cancelled" => calls.cancel(&params["requestId"]),
                _ => {}
            }
        }
        return None;
    };

    if RequestKey::from_json(id).is_none() {
        return Some(IncomingMessage::Error {
            id: Value::Null,
            error: INVALID_REQUEST,
        });
    }

    let lease = if method == "tools/call" {
        match calls.reserve(id) {
            Ok(lease) => Some(lease),
            Err(error) => {
                return Some(IncomingMessage::Error {
                    id: id.clone(),
                    error,
                });
            }
        }
    } else {
        None
    };

    Some(IncomingMessage::Request {
        id: id.clone(),
        method: method.to_owned(),
        params,
        lease,
    })
}

async fn receive(
    input: &mut (impl AsyncBufRead + Unpin),
    disconnected: &CancellationToken,
    calls: &Arc<ActiveCalls>,
    sender: mpsc::Sender<IncomingMessage>,
    responses: &mpsc::Sender<Value>,
) -> Result<()> {
    let mut record = Vec::new();
    loop {
        record.clear();
        let mut bounded = (&mut *input).take(MAX_REQUEST_BYTES + 1);
        let bytes = tokio::select! {
            biased;
            () = disconnected.cancelled() => return Ok(()),
            bytes = bounded.read_until(b'\n', &mut record) => bytes.context("read MCP stdin")?,
        };
        if bytes == 0 {
            return Ok(());
        }
        ensure!(
            record.pop() == Some(b'\n'),
            "Incomplete or oversized MCP message."
        );
        if record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match decode(&record, calls) {
            // Answer `ping` immediately so health checks never stall behind active runs.
            // The stateless revision has no such method.
            Some(IncomingMessage::Request {
                id, method, params, ..
            }) if method == "ping" && !StatelessRequest::matches(&method, &params) => {
                let response = if params.is_object() {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else {
                    INVALID_PARAMS.response(id)
                };
                if responses.send(response).await.is_err() {
                    return Ok(());
                }
            }
            Some(message) => {
                if sender.send(message).await.is_err() {
                    return Ok(());
                }
            }
            None => {}
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Uninitialized,
    AwaitingInitialized,
    Ready,
}

/// What a request of the stateless revision says about itself in `_meta`, where
/// earlier revisions rely on the handshake.
struct StatelessRequest {
    log_level: Option<McpLogLevel>,
}

impl StatelessRequest {
    /// Whether a request belongs to the stateless revision. Earlier ones have
    /// neither `server/discover` nor the `_meta` fields that revision requires,
    /// and `initialize` asks for one of them whatever its `_meta` holds.
    fn matches(method: &str, params: &Value) -> bool {
        let meta = &params["_meta"];
        match method {
            "initialize" => false,
            "server/discover" => true,
            _ => meta.get(PROTOCOL_VERSION).is_some() || meta.get(CLIENT_CAPABILITIES).is_some(),
        }
    }

    fn parse(params: &Value) -> std::result::Result<Self, RpcError> {
        let meta = &params["_meta"];
        let Some(requested) = meta[PROTOCOL_VERSION].as_str() else {
            return Err(INVALID_PARAMS);
        };
        // Another revision may describe requests differently, so the version
        // decides before anything else is read.
        if requested != STATELESS_PROTOCOL_VERSION {
            return Err(RpcError {
                data: Some(json!({
                    "supported": [STATELESS_PROTOCOL_VERSION],
                    "requested": requested,
                })),
                ..RpcError::new(UNSUPPORTED_VERSION, "Unsupported MCP protocol version.")
            });
        }
        if !meta[CLIENT_CAPABILITIES].is_object()
            || meta
                .get(CLIENT_INFO)
                .is_some_and(|client| !client["name"].is_string() || !client["version"].is_string())
        {
            return Err(INVALID_PARAMS);
        }
        let log_level = meta
            .get(LOG_LEVEL)
            .map(McpLogLevel::deserialize)
            .transpose()
            .map_err(|_| INVALID_PARAMS)?;
        Ok(Self { log_level })
    }
}

/// Add what every result of the stateless revision carries.
fn stateless_result(mut result: Value) -> Value {
    result["resultType"] = "complete".into();
    result["_meta"][SERVER_INFO] = server_info();
    result
}

/// A stateless result clients may cache, but not share: the tools' annotations
/// follow the sandbox this server was started with.
fn cacheable_result(result: Value) -> Value {
    let mut result = stateless_result(result);
    result["ttlMs"] = RESULT_TTL_MS.into();
    result["cacheScope"] = "private".into();
    result
}

fn server_info() -> Value {
    json!({
        "name": "vanora",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn server_capabilities() -> Value {
    json!({
        "tools": { "listChanged": false },
        "logging": {},
    })
}

fn negotiate_initialize(phase: &mut Phase, params: &Value) -> std::result::Result<Value, RpcError> {
    if *phase != Phase::Uninitialized {
        return Err(RpcError::new(
            -32600,
            "The MCP connection is already initialized.",
        ));
    }
    let Some(requested_version) = params.get("protocolVersion").and_then(Value::as_str) else {
        return Err(INVALID_PARAMS);
    };
    if !params["capabilities"].is_object()
        || !params["clientInfo"]["name"].is_string()
        || !params["clientInfo"]["version"].is_string()
    {
        return Err(INVALID_PARAMS);
    }
    let negotiated = SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|supported| *supported == requested_version)
        .unwrap_or(LATEST_PROTOCOL_VERSION);
    *phase = Phase::AwaitingInitialized;
    Ok(json!({
        "protocolVersion": negotiated,
        "capabilities": server_capabilities(),
        "serverInfo": server_info(),
        "instructions": SERVER_INSTRUCTIONS,
    }))
}

async fn dispatch_loop(
    backend: Arc<dyn McpAgentBackend>,
    calls: &Arc<ActiveCalls>,
    outbound: mpsc::Sender<Value>,
    disconnected: &CancellationToken,
    mut receiver: mpsc::Receiver<IncomingMessage>,
) -> Result<()> {
    let mut phase = Phase::Uninitialized;
    let log_threshold = Arc::new(LogThreshold::new());
    let concurrency = Arc::new(Semaphore::new(backend.max_concurrency().max(1)));
    let definitions = tool_definitions(backend.max_sandbox_mode());
    let mut tasks = JoinSet::new();

    loop {
        let message = tokio::select! {
            biased;
            () = disconnected.cancelled() => break,
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = joined
                    && error.is_panic()
                {
                    bail!("MCP tool task panicked: {error}");
                }
                continue;
            }
            message = receiver.recv() => message,
        };
        let Some(message) = message else {
            break;
        };
        match message {
            IncomingMessage::Initialized => {
                if phase == Phase::AwaitingInitialized {
                    phase = Phase::Ready;
                }
            }
            IncomingMessage::Error { id, error } => {
                if outbound.send(error.response(id)).await.is_err() {
                    break;
                }
            }
            IncomingMessage::Request {
                id,
                method,
                params,
                lease,
            } => {
                if !params.is_object() {
                    drop(lease);
                    if outbound.send(INVALID_PARAMS.response(id)).await.is_err() {
                        break;
                    }
                    continue;
                }
                let stateless = StatelessRequest::matches(&method, &params)
                    .then(|| StatelessRequest::parse(&params))
                    .transpose();
                let stateless = match stateless {
                    Ok(stateless) => stateless,
                    Err(error) => {
                        drop(lease);
                        if outbound.send(error.response(id)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                match method.as_str() {
                    "initialize" => {
                        let response = match negotiate_initialize(&mut phase, &params) {
                            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            Err(error) => error.response(id),
                        };
                        if outbound.send(response).await.is_err() {
                            break;
                        }
                    }
                    "server/discover" => {
                        // Every version listed here must work in the `_meta` of
                        // the next request, so those of `initialize` are left out.
                        let result = cacheable_result(json!({
                            "supportedVersions": [STATELESS_PROTOCOL_VERSION],
                            "capabilities": server_capabilities(),
                            "instructions": SERVER_INSTRUCTIONS,
                        }));
                        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        if outbound.send(response).await.is_err() {
                            break;
                        }
                    }
                    _ if stateless.is_none() && phase != Phase::Ready => {
                        drop(lease);
                        if outbound.send(NOT_INITIALIZED.response(id)).await.is_err() {
                            break;
                        }
                    }
                    "tools/list" => {
                        let response = if params.get("cursor").is_none() {
                            let mut result = json!({ "tools": definitions });
                            if stateless.is_some() {
                                result = cacheable_result(result);
                            }
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        } else {
                            INVALID_PARAMS.response(id)
                        };
                        if outbound.send(response).await.is_err() {
                            break;
                        }
                    }
                    "logging/setLevel" if stateless.is_none() => {
                        let response = match serde_json::from_value::<McpLogLevel>(
                            params.get("level").cloned().unwrap_or(Value::Null),
                        ) {
                            Ok(level) => {
                                log_threshold.set(level);
                                json!({"jsonrpc": "2.0", "id": id, "result": {}})
                            }
                            Err(_) => INVALID_PARAMS.response(id),
                        };
                        if outbound.send(response).await.is_err() {
                            break;
                        }
                    }
                    "tools/call" => {
                        let Some(lease) = lease else {
                            if outbound.send(INVALID_REQUEST.response(id)).await.is_err() {
                                break;
                            }
                            continue;
                        };
                        let backend = Arc::clone(&backend);
                        let semaphore = Arc::clone(&concurrency);
                        let outbound = outbound.clone();
                        let log_threshold = match &stateless {
                            Some(request) => Arc::new(LogThreshold::for_request(request.log_level)),
                            None => Arc::clone(&log_threshold),
                        };
                        let stateless = stateless.is_some();
                        let disconnected = disconnected.clone();
                        tasks.spawn(async move {
                            run_tool_call(
                                id,
                                params,
                                stateless,
                                lease,
                                backend,
                                semaphore,
                                outbound,
                                log_threshold,
                                disconnected,
                            )
                            .await;
                        });
                    }
                    _ => {
                        drop(lease);
                        if outbound.send(METHOD_NOT_FOUND.response(id)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }

    calls.cancel_all();
    let drain = async { while tasks.join_next().await.is_some() {} };
    let _ = timeout(SHUTDOWN_DRAIN_TIMEOUT, drain).await;
    tasks.abort_all();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_tool_call(
    id: Value,
    params: Value,
    stateless: bool,
    lease: CallLease,
    backend: Arc<dyn McpAgentBackend>,
    semaphore: Arc<Semaphore>,
    outbound: mpsc::Sender<Value>,
    log_threshold: Arc<LogThreshold>,
    disconnected: CancellationToken,
) {
    if lease.token.is_cancelled() || disconnected.is_cancelled() {
        return;
    }
    let parsed = match parse_tool_invocation(&params) {
        Ok(invocation) => invocation,
        Err(error) => {
            let _ = outbound.send(error.response(id)).await;
            return;
        }
    };
    let progress_token = extract_progress_token(&params);
    let context = McpCallContext {
        cancellation: lease.token.clone(),
        progress_token: progress_token.clone(),
        progress_counter: Arc::new(AtomicU64::new(0)),
        outbound: outbound.clone(),
        log_threshold,
    };

    let permit = tokio::select! {
        biased;
        () = lease.token.cancelled() => return,
        () = disconnected.cancelled() => {
            lease.token.cancel();
            return;
        }
        permit = semaphore.acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return,
        },
    };

    let heartbeat_context = context.clone();
    let heartbeat = progress_token.is_some().then(|| {
        tokio::spawn(async move {
            let mut ticker = interval_at(
                Instant::now() + PROGRESS_HEARTBEAT_INTERVAL,
                PROGRESS_HEARTBEAT_INTERVAL,
            );
            loop {
                tokio::select! {
                    biased;
                    () = heartbeat_context.cancellation.cancelled() => break,
                    _ = ticker.tick() => heartbeat_context.report_progress(None),
                }
            }
        })
    });

    let execution = async {
        match parsed {
            ParsedInvocation::Start(request) => backend.start_session(request, context).await,
            ParsedInvocation::Reply(request) => backend.reply_session(request, context).await,
        }
    };
    tokio::pin!(execution);
    let outcome = tokio::select! {
        biased;
        () = disconnected.cancelled() => {
            lease.token.cancel();
            let _ = execution.await;
            None
        }
        outcome = &mut execution => Some(outcome),
    };
    drop(permit);
    if let Some(heartbeat) = heartbeat {
        heartbeat.abort();
    }
    if lease.token.is_cancelled() || disconnected.is_cancelled() {
        return;
    }
    let Some(outcome) = outcome else {
        return;
    };
    let mut result = encode_tool_outcome(outcome);
    if stateless {
        result = stateless_result(result);
    }
    let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
    // Release the active-ID reservation before sending so an eager client can
    // reuse the request ID immediately upon reading the frame.
    drop(lease);
    let _ = outbound.send(response).await;
}

enum ParsedInvocation {
    Start(VanoraToolRequest),
    Reply(VanoraReplyRequest),
}

fn parse_tool_invocation(params: &Value) -> std::result::Result<ParsedInvocation, RpcError> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(INVALID_PARAMS);
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        return Err(INVALID_PARAMS);
    }
    match name {
        TOOL_VANORA => serde_json::from_value::<VanoraToolRequest>(arguments)
            .map(ParsedInvocation::Start)
            .map_err(|_| INVALID_PARAMS),
        TOOL_VANORA_REPLY => serde_json::from_value::<VanoraReplyRequest>(arguments)
            .map(ParsedInvocation::Reply)
            .map_err(|_| INVALID_PARAMS),
        _ => Err(RpcError::new(-32602, "Unknown MCP tool.")),
    }
}

fn extract_progress_token(params: &Value) -> Option<Value> {
    let token = params.pointer("/_meta/progressToken")?;
    (token.is_string() || token.is_i64() || token.is_u64()).then(|| token.clone())
}

fn encode_tool_outcome(outcome: McpToolOutcome) -> Value {
    match outcome {
        Ok(outcome) => {
            let text = format_outcome_text(&outcome.content, outcome.session_id);
            json!({
                "content": [
                    {
                        "type": "text",
                        "text": text,
                    }
                ],
                "structuredContent": {
                    "sessionId": outcome.session_id.to_string(),
                    "content": outcome.content,
                    "stopReason": outcome.stop_reason,
                    "cwd": outcome.cwd,
                },
                "isError": false,
            })
        }
        Err(message) => json!({
            "content": [
                {
                    "type": "text",
                    "text": message,
                }
            ],
            "isError": true,
        }),
    }
}

fn tool_definitions(max_sandbox: SandboxMode) -> Value {
    let read_only = max_sandbox == SandboxMode::ReadOnly;
    let output_schema = json!({
        "type": "object",
        "properties": {
            "sessionId": {
                "type": "string",
                "description": "Session identifier accepted by `vanora_reply`."
            },
            "content": {
                "type": "string",
                "description": "Final assistant message produced by this turn."
            },
            "stopReason": {
                "type": "string",
                "description": "Reason the turn finished (for example `end_turn` or `max_tokens`)."
            },
            "cwd": {
                "type": "string",
                "description": "Canonical working directory of the session."
            }
        },
        "required": ["sessionId", "content", "stopReason", "cwd"],
        "additionalProperties": false
    });
    let annotations = json!({
        "readOnlyHint": read_only,
        "destructiveHint": !read_only,
        "idempotentHint": false,
        "openWorldHint": true,
    });
    json!([
        {
            "name": TOOL_VANORA,
            "description": "Run a coding task in a new Vanora agent session. Returns the final assistant response and a `sessionId` that can be passed to `vanora_reply`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Task instructions or question for the Vanora agent."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory for file and shell tools. Defaults to the server's working directory and must stay within its allowed root."
                    },
                    "sandbox": {
                        "type": "string",
                        "enum": ["read-only", "workspace-write", "danger-full-access"],
                        "description": "Sandbox confinement for this session. Cannot exceed the MCP server's startup sandbox ceiling."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["code", "plan"],
                        "description": "Session mode: `code` (default) or `plan` (read-only planning)."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model override (`provider/model` or model ID for the active provider)."
                    },
                    "developerInstructions": {
                        "type": "string",
                        "description": "Additional instructions appended to the session system prompt."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            },
            "outputSchema": output_schema,
            "annotations": annotations,
        },
        {
            "name": TOOL_VANORA_REPLY,
            "description": "Continue an existing Vanora session created by a previous `vanora` call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sessionId": {
                        "type": "string",
                        "description": "Session ID returned by a previous `vanora` or `vanora_reply` call."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Follow-up instruction, answer, or review feedback."
                    }
                },
                "required": ["sessionId", "prompt"],
                "additionalProperties": false
            },
            "outputSchema": output_schema,
            "annotations": annotations,
        }
    ])
}

async fn write_frames(
    output: &mut (impl AsyncWrite + Unpin),
    mut outbound: mpsc::Receiver<Value>,
) -> Result<()> {
    while let Some(frame) = outbound.recv().await {
        let mut encoded = serde_json::to_vec(&frame).context("serialize MCP frame")?;
        encoded.push(b'\n');
        timeout(WRITE_TIMEOUT, async {
            output.write_all(&encoded).await?;
            output.flush().await
        })
        .await
        .context("MCP stdout write timed out")?
        .context("write MCP stdout")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, duplex},
        sync::Notify,
    };

    struct FixtureBackend {
        sandbox: SandboxMode,
        concurrency: usize,
        started: Arc<Notify>,
        gate: Option<Arc<Notify>>,
    }

    impl McpAgentBackend for FixtureBackend {
        fn max_sandbox_mode(&self) -> SandboxMode {
            self.sandbox
        }

        fn max_concurrency(&self) -> usize {
            self.concurrency
        }

        fn start_session(
            &self,
            request: VanoraToolRequest,
            context: McpCallContext,
        ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>> {
            let started = Arc::clone(&self.started);
            let gate = self.gate.clone();
            Box::pin(async move {
                if let Some(sandbox) = request.sandbox
                    && sandbox_exceeds_ceiling(sandbox, self.sandbox)
                {
                    return Err(format!(
                        "requested sandbox `{sandbox}` exceeds ceiling `{}`",
                        self.sandbox
                    ));
                }
                context.report_progress(Some("starting turn"));
                context.log(
                    McpLogLevel::Info,
                    json!({"event": "turn_start", "prompt": request.prompt}),
                );
                started.notify_waiters();
                if let Some(gate) = gate {
                    tokio::select! {
                        () = context.cancellation().cancelled() => {
                            context.report_progress(Some("stopping turn"));
                            return Err("cancelled".to_owned());
                        }
                        () = gate.notified() => {}
                    }
                }
                let id: SessionId = "0195f3a0-0000-7000-8000-000000000001".parse().unwrap();
                Ok(McpSessionOutcome {
                    session_id: id,
                    content: format!("handled: {}", request.prompt),
                    stop_reason: "end_turn".to_owned(),
                    cwd: request
                        .cwd
                        .unwrap_or_else(|| Path::new("/workspace").to_path_buf()),
                })
            })
        }

        fn reply_session(
            &self,
            request: VanoraReplyRequest,
            _context: McpCallContext,
        ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>> {
            Box::pin(async move {
                let id: SessionId = request
                    .session_id
                    .parse()
                    .map_err(|_| format!("invalid sessionId {:?}", request.session_id))?;
                Ok(McpSessionOutcome {
                    session_id: id,
                    content: format!("replied: {}", request.prompt),
                    stop_reason: "end_turn".to_owned(),
                    cwd: PathBuf::from("/workspace"),
                })
            })
        }
    }

    async fn send_json(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
        let mut line = serde_json::to_vec(&value).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_json(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> Value {
        let line = timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("timed out reading MCP frame")
            .unwrap()
            .expect("MCP stream closed unexpectedly");
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn sandbox_ceiling_ordering_rejects_escalation_and_allows_narrowing() {
        assert!(!sandbox_exceeds_ceiling(
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite
        ));
        assert!(!sandbox_exceeds_ceiling(
            SandboxMode::WorkspaceWrite,
            SandboxMode::WorkspaceWrite
        ));
        assert!(sandbox_exceeds_ceiling(
            SandboxMode::DangerFullAccess,
            SandboxMode::WorkspaceWrite
        ));
        assert!(sandbox_exceeds_ceiling(
            SandboxMode::WorkspaceWrite,
            SandboxMode::ReadOnly
        ));
    }

    #[tokio::test]
    async fn negotiates_version_lists_tools_and_formats_structured_outcome() {
        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut reader = BufReader::new(client_read).lines();

        let backend = Arc::new(FixtureBackend {
            sandbox: SandboxMode::ReadOnly,
            concurrency: 2,
            started: Arc::new(Notify::new()),
            gate: None,
        });
        let task = tokio::spawn(serve_stdio(
            backend,
            BufReader::new(server_read),
            server_write,
        ));

        // Calling tools/list before initialize is rejected with -32002.
        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {}}),
        )
        .await;
        let pre_init = timeout(Duration::from_secs(5), reader.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let pre_init: Value = serde_json::from_str(&pre_init).unwrap();
        assert_eq!(pre_init["error"]["code"], -32002);

        // Negotiate an older supported version and ensure unknown versions fall back cleanly.
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "test-host", "version": "1.0.0"}
                }
            }),
        )
        .await;
        let init: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "vanora");

        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
        )
        .await;

        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )
        .await;
        let list: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "vanora");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["name"], "vanora_reply");

        // Suppress Info logs via logging/setLevel = warning, then call vanora with progressToken.
        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "id": 3, "method": "logging/setLevel", "params": {"level": "warning"}}),
        )
        .await;
        let set_level: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(set_level["result"], json!({}));

        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "vanora",
                    "arguments": {"prompt": "inspect repo"},
                    "_meta": {"progressToken": "tok-4"}
                }
            }),
        )
        .await;

        let mut saw_progress = false;
        let call_response = loop {
            let frame: Value =
                serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            if frame.get("method").and_then(Value::as_str) == Some("notifications/progress") {
                assert_eq!(frame["params"]["progressToken"], "tok-4");
                saw_progress = true;
                continue;
            }
            assert_ne!(
                frame.get("method").and_then(Value::as_str),
                Some("notifications/message"),
                "info log should have been filtered by warning threshold"
            );
            break frame;
        };
        assert!(saw_progress);
        assert_eq!(call_response["id"], 4);
        assert_eq!(call_response["result"]["isError"], false);
        let session_id = call_response["result"]["structuredContent"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            call_response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("[vanora sessionId: {session_id}]"))
        );

        // Escalating sandbox beyond ReadOnly returns isError: true without dropping connection.
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "vanora",
                    "arguments": {"prompt": "write file", "sandbox": "workspace-write"}
                }
            }),
        )
        .await;
        let escalated: Value =
            serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(escalated["result"]["isError"], true);

        drop(client_write);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn answers_ping_during_active_call_and_suppresses_cancelled_response() {
        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut reader = BufReader::new(client_read).lines();

        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let backend = Arc::new(FixtureBackend {
            sandbox: SandboxMode::WorkspaceWrite,
            concurrency: 2,
            started: Arc::clone(&started),
            gate: Some(Arc::clone(&gate)),
        });
        let task = tokio::spawn(serve_stdio(
            backend,
            BufReader::new(server_read),
            server_write,
        ));

        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": "init",
                "method": "initialize",
                "params": {
                    "protocolVersion": "2026-99-99",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0.1"}
                }
            }),
        )
        .await;
        let init = read_json(&mut reader).await;
        assert_eq!(init["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
        )
        .await;

        let waiter = started.notified();
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": "slow-1",
                "method": "tools/call",
                "params": {"name": "vanora", "arguments": {"prompt": "long job"}}
            }),
        )
        .await;
        timeout(Duration::from_secs(5), waiter).await.unwrap();

        // Drain the info log notification if already queued, while verifying ping responds immediately.
        send_json(
            &mut client_write,
            json!({"jsonrpc": "2.0", "id": "ping-1", "method": "ping", "params": {}}),
        )
        .await;
        loop {
            let frame = read_json(&mut reader).await;
            if frame.get("id") == Some(&json!("ping-1")) {
                assert_eq!(frame["result"], json!({}));
                break;
            }
        }

        // Cancel slow-1 and run a second fast reply call; slow-1 must not emit a response.
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": "slow-1", "reason": "user aborted"}
            }),
        )
        .await;
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": "reply-2",
                "method": "tools/call",
                "params": {
                    "name": "vanora_reply",
                    "arguments": {
                        "sessionId": "0195f3a0-0000-7000-8000-000000000001",
                        "prompt": "follow up"
                    }
                }
            }),
        )
        .await;
        loop {
            let frame = read_json(&mut reader).await;
            assert_ne!(frame.get("id"), Some(&json!("slow-1")));
            if frame.get("id") == Some(&json!("reply-2")) {
                assert_eq!(frame["result"]["isError"], false);
                assert_eq!(
                    frame["result"]["structuredContent"]["content"],
                    "replied: follow up"
                );
                break;
            }
        }

        drop(client_write);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn judges_each_request_by_the_revision_it_describes() {
        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut reader = BufReader::new(client_read).lines();
        let backend = Arc::new(FixtureBackend {
            sandbox: SandboxMode::ReadOnly,
            concurrency: 1,
            started: Arc::new(Notify::new()),
            gate: None,
        });
        let task = tokio::spawn(serve_stdio(
            backend,
            BufReader::new(server_read),
            server_write,
        ));

        let version = "io.modelcontextprotocol/protocolVersion";
        let capabilities = "io.modelcontextprotocol/clientCapabilities";
        let log_level = "io.modelcontextprotocol/logLevel";
        let described = json!({version: "2026-07-28", capabilities: {}});
        for (method, meta, expected) in [
            // Both fields are required, and a log level must be a known one.
            ("server/discover", json!({}), -32602),
            ("tools/list", json!({version: "2026-07-28"}), -32602),
            ("tools/list", json!({capabilities: {}}), -32602),
            (
                "tools/list",
                json!({version: "2026-07-28", capabilities: {}, log_level: "loud"}),
                -32602,
            ),
            // The revision dropped these methods.
            ("ping", described.clone(), -32601),
            ("logging/setLevel", described, -32601),
            // Stateless requests do not stand in for the handshake of others.
            ("tools/list", json!({}), -32002),
        ] {
            send_json(
                &mut client_write,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": {"level": "info", "_meta": meta}
                }),
            )
            .await;
            let frame = read_json(&mut reader).await;
            assert_eq!(frame["error"]["code"], expected, "{method} {meta}: {frame}");
        }

        drop(client_write);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn sends_nothing_more_for_a_cancelled_stateless_call() {
        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut reader = BufReader::new(client_read).lines();
        let started = Arc::new(Notify::new());
        let backend = Arc::new(FixtureBackend {
            sandbox: SandboxMode::ReadOnly,
            concurrency: 1,
            started: Arc::clone(&started),
            gate: Some(Arc::new(Notify::new())),
        });
        let task = tokio::spawn(serve_stdio(
            backend,
            BufReader::new(server_read),
            server_write,
        ));

        let waiter = started.notified();
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "id": "slow",
                "method": "tools/call",
                "params": {
                    "name": "vanora",
                    "arguments": {"prompt": "long job"},
                    "_meta": {
                        "progressToken": "slow-progress",
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }),
        )
        .await;
        waiter.await;
        send_json(
            &mut client_write,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": "slow"}
            }),
        )
        .await;

        // The server finishes its calls before it closes the stream, so this
        // sees everything the cancelled one sent.
        drop(client_write);
        let mut frames = Vec::new();
        while let Some(line) = reader.next_line().await.unwrap() {
            frames.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        task.await.unwrap().unwrap();
        assert_eq!(
            frames,
            [json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": "slow-progress",
                    "progress": 1,
                    "message": "starting turn"
                }
            })]
        );
    }
}
