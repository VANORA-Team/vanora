//! Transport implementations for MCP clients.

mod subscription;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Client as HttpClient, Response, header};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Mutex, oneshot},
    time::{Instant, timeout},
};

use super::{
    CANCELLATION_NOTIFICATION_TIMEOUT, MAX_ERROR_BODY_BYTES, MAX_ERROR_MESSAGE_CHARS,
    MAX_MESSAGE_BYTES, MAX_TOOL_LIST_PAGES, McpListChanges, McpServerCapabilities, McpServerConfig,
    REQUEST_TIMEOUT,
    auth::{McpProviderAuth, build_mcp_http_headers},
    expand_environment, is_sensitive_env_var,
    protocol::{
        McpAuthRequiredError, McpHttpStatusError, McpRemoteError, McpSessionExpiredError,
        cancelled_notification, dispatch_jsonrpc_message, initialize_params, jsonrpc_id_matches,
        parse_jsonrpc_response, server_request_reply, tool_page_cursor, validate_initialize_result,
    },
    referenced_env_vars, stateless,
};
use crate::runtime::CancellationToken;

pub(super) enum McpClient {
    Stdio(McpStdioClient),
    Http(McpHttpClient),
}

impl McpClient {
    pub(super) async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        working_directory: &Path,
    ) -> Result<(Self, McpServerCapabilities, Option<String>)> {
        let mut client = if config.url.is_some()
            || matches!(
                config.transport_type.as_deref(),
                Some("http" | "streamable-http")
            ) {
            Self::Http(McpHttpClient::connect(server_name, config).await?)
        } else {
            Self::Stdio(McpStdioClient::connect(server_name, config, working_directory).await?)
        };

        let result = if config.protocol.as_deref() == Some(stateless::VERSION) {
            client.discover().await?
        } else {
            let initial = client.request("initialize", initialize_params()).await;
            match initial {
                Ok(result) if result["protocolVersion"] != stateless::VERSION => {
                    let selected_version = validate_initialize_result(&result)?;
                    if let Self::Http(http) = &client {
                        http.set_protocol_version(selected_version);
                    }
                    client.notify("notifications/initialized").await?;
                    result
                }
                Err(error) if !initialize_rejected(&error) => {
                    return Err(error).context("initialize MCP connection");
                }
                rejected => {
                    // Only an explicit rejection warrants a second handshake.
                    // An unrecognized method may go unanswered on older servers.
                    let confirmed = rejected.as_ref().err().is_none_or(|e| {
                        e.downcast_ref::<McpRemoteError>()
                            .is_some_and(|e| matches!(e.code, -32022..=-32020))
                    });
                    let deadline = if confirmed {
                        configured_timeout(config)?
                    } else {
                        Duration::from_secs(10)
                    };
                    let discovered = timeout(deadline, client.discover())
                        .await
                        .context("MCP server/discover timed out")?;
                    match discovered {
                        Ok(result) => result,
                        Err(error)
                            if matches!(client, Self::Stdio(_))
                                && (error.is::<std::io::Error>()
                                    || error.is::<McpRemoteError>()) =>
                        {
                            // A stateless stdio server may exit as soon as it
                            // rejects initialize. Retry once with a fresh child.
                            client.close().await;
                            client = Self::Stdio(
                                McpStdioClient::connect(server_name, config, working_directory)
                                    .await?,
                            );
                            timeout(Duration::from_secs(10), client.discover())
                                .await
                                .context("MCP server/discover timed out on restart")??
                        }
                        Err(error) => {
                            return Err(error)
                                .context("discover MCP server after rejected initialize");
                        }
                    }
                }
            }
        };
        let instructions = result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let capabilities = McpServerCapabilities {
            tools: result
                .pointer("/capabilities/tools")
                .is_some_and(Value::is_object),
            resources: result
                .pointer("/capabilities/resources")
                .is_some_and(Value::is_object),
        };
        if client.stateless()
            && result.pointer("/capabilities/tools/listChanged") == Some(&Value::Bool(true))
        {
            match &mut client {
                Self::Http(http) => http.start_event_stream(),
                Self::Stdio(stdio) => stdio.follow_tools().await?,
            }
        }
        Ok((client, capabilities, instructions))
    }

    async fn discover(&mut self) -> Result<Value> {
        match self {
            Self::Stdio(client) => client.stateless = true,
            Self::Http(client) => client.set_protocol_version(stateless::VERSION),
        }
        let result = self.request("server/discover", json!({})).await?;
        stateless::validate_discovery(&result)?;
        Ok(result)
    }

    fn stateless(&self) -> bool {
        match self {
            Self::Stdio(client) => client.stateless,
            Self::Http(client) => client.stateless(),
        }
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.exchange(method, params, None).await
    }

    async fn exchange(
        &mut self,
        method: &str,
        mut params: Value,
        call: Option<&CancellationToken>,
    ) -> Result<Value> {
        let stateless = self.stateless();
        if stateless {
            stateless::add_metadata(&mut params);
        }
        // Each continuation has its own request id and progress token. Bound
        // the number of rounds independently from the per-request deadline.
        for _ in 0..16 {
            let body = if stateless {
                params.clone()
            } else {
                params.take()
            };
            let result = match (&mut *self, call) {
                (Self::Stdio(client), Some(cancel)) => client.call_tool(body, cancel).await,
                (Self::Http(client), Some(cancel)) => client.call_tool(body, cancel).await,
                (Self::Stdio(client), None) => client.request(method, body).await,
                (Self::Http(client), None) => client.request(method, body).await,
            }?;
            if !stateless || !stateless::needs_input(method, &result, &mut params)? {
                return Ok(result);
            }
        }
        bail!("MCP {method} still requires input after 16 rounds")
    }

    pub(super) fn is_poisoned(&self) -> bool {
        match self {
            Self::Stdio(client) => client.poisoned.load(Ordering::Acquire),
            Self::Http(client) => client.is_poisoned(),
        }
    }

    /// HTTP requests only share session state, so callers can run several
    /// pending requests concurrently. Stdio JSON-RPC has one framing stream and
    /// stays serialized by the manager mutex.
    pub(super) fn concurrent_http(&self) -> Option<Self> {
        match self {
            Self::Http(client) => Some(Self::Http(client.clone())),
            Self::Stdio(_) => None,
        }
    }

    pub(super) fn http_needs_auth(&self) -> bool {
        matches!(self, Self::Http(client) if client.needs_auth())
    }

    pub(super) fn take_logs(&self) -> Vec<String> {
        match self {
            Self::Http(client) => client.take_logs(),
            Self::Stdio(client) => client.take_logs(),
        }
    }

    pub(super) fn take_list_changes(&self) -> McpListChanges {
        match self {
            Self::Http(client) => client.take_list_changes(),
            Self::Stdio(client) => client.take_list_changes(),
        }
    }

    pub(super) async fn refresh_tools(&mut self) -> Result<Vec<Value>> {
        if let Self::Http(http) = self {
            return http.refresh_tools(false).await;
        }
        let result = self.list_tools().await;
        if result.is_err()
            && let Self::Stdio(client) = self
        {
            client.tools_changed.store(true, Ordering::Release);
        }
        result
    }

    pub(super) fn cached_http_tools(&self) -> Option<Vec<Value>> {
        match self {
            Self::Http(client) => client.cached_tools(),
            Self::Stdio(_) => None,
        }
    }

    pub(super) async fn close(&mut self) {
        match self {
            Self::Http(client) => client.close().await,
            Self::Stdio(client) => {
                client.poisoned.store(true, Ordering::Release);
                client.subscription.take();
                if let Some(shutdown) = client.shutdown.take() {
                    let _ = shutdown.send(());
                    if timeout(Duration::from_secs(2), &mut client.supervisor)
                        .await
                        .is_err()
                    {
                        client.supervisor.abort();
                    }
                }
            }
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        match self {
            Self::Stdio(client) => client.notify(method).await,
            Self::Http(client) => client.notify(method).await,
        }
    }

    pub(super) async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for page_number in 0..MAX_TOOL_LIST_PAGES {
            let mut params = serde_json::Map::new();
            if let Some(cursor_value) = &cursor {
                params.insert("cursor".to_owned(), Value::String(cursor_value.clone()));
            }
            let page = self.request("tools/list", Value::Object(params)).await?;
            let page_tools = page
                .get("tools")
                .and_then(Value::as_array)
                .context("MCP tools/list result has no tools array")?;
            tools.extend(page_tools.iter().cloned());
            cursor = tool_page_cursor(&page, page_number, &mut cursors)?;
            if cursor.is_none() {
                if let Self::Http(http) = self
                    && http.stateless()
                {
                    http.register_bindings(&mut tools)?;
                }
                return Ok(tools);
            }
        }
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages")
    }

    pub(super) async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let params = json!({"name":name,"arguments":arguments});
        let http = match self {
            Self::Http(client) if client.stateless() => client,
            _ => {
                return self
                    .exchange("tools/call", params, Some(cancellation))
                    .await;
            }
        };
        if !http.have_bindings()? {
            // A replacement connection may be asked to call a tool before
            // the next prompt rebuilds the manager's tool list.
            http.reload_bindings(cancellation).await?;
        }
        let response = self
            .exchange("tools/call", params.clone(), Some(cancellation))
            .await;
        if let Err(error) = &response
            && error
                .downcast_ref::<McpRemoteError>()
                .is_some_and(|e| e.code == stateless::HEADER_MISMATCH)
        {
            // This code explicitly rejects the headers before executing the
            // tool. Never retry a tool on an ambiguous transport failure.
            if let Self::Http(http) = self {
                http.reload_bindings(cancellation).await?;
            }
            return self
                .exchange("tools/call", params, Some(cancellation))
                .await;
        }
        response
    }
}

fn initialize_rejected(error: &anyhow::Error) -> bool {
    error.is::<McpRemoteError>()
        || error
            .downcast_ref::<McpHttpStatusError>()
            .is_some_and(|e| e.status == reqwest::StatusCode::BAD_REQUEST)
}

fn tool_request(id: u64, params: &mut Value) -> Value {
    params["_meta"]["progressToken"] = id.into();
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params})
}

enum CancellableWait<T> {
    Cancelled,
    TimedOut,
    Completed(T),
}

#[derive(Debug)]
pub(super) struct McpCallCancelled {
    notification_error: Option<String>,
}

impl fmt::Display for McpCallCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MCP tool call aborted")?;
        if let Some(error) = &self.notification_error {
            write!(formatter, "; cancellation notification failed: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for McpCallCancelled {}

/// A dropped stdio request can leave a partial frame in the decoder or a
/// partial request in the child input, so the byte stream must not be reused.
struct PoisonOnDrop {
    poisoned: Arc<AtomicBool>,
    complete: bool,
}

impl PoisonOnDrop {
    fn new(poisoned: Arc<AtomicBool>) -> Self {
        Self {
            poisoned,
            complete: false,
        }
    }

    fn complete(&mut self) {
        self.complete = true;
    }
}

impl Drop for PoisonOnDrop {
    fn drop(&mut self) {
        if !self.complete {
            self.poisoned.store(true, Ordering::Release);
        }
    }
}

pub(super) struct McpStdioClient {
    shutdown: Option<oneshot::Sender<()>>,
    supervisor: tokio::task::JoinHandle<()>,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: Option<BufReader<ChildStdout>>,
    subscription: Option<subscription::StdioSubscription>,
    next_request_id: Arc<AtomicU64>,
    stateless: bool,
    timeout: Duration,
    poisoned: Arc<AtomicBool>,
    server_name: Arc<str>,
    tools_changed: Arc<AtomicBool>,
    resources_changed: Arc<AtomicBool>,
    prompts_changed: Arc<AtomicBool>,
    logs: Arc<std::sync::Mutex<Vec<String>>>,
}

impl McpStdioClient {
    pub(super) async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        working_directory: &Path,
    ) -> Result<Self> {
        let command = config
            .command
            .as_deref()
            .context("MCP stdio server needs a command")?;
        let request_timeout = configured_timeout(config)?;
        let cwd = config
            .cwd
            .as_ref()
            .map(|cwd| {
                if cwd.is_absolute() {
                    cwd.clone()
                } else {
                    working_directory.join(cwd)
                }
            })
            .unwrap_or_else(|| working_directory.to_path_buf());
        let mut process = Command::new(crate::runtime::program::resolve_program(command));
        process
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .args(&config.args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // MCP stdout is protocol-only; discard stderr so a server cannot
            // write control sequences into the local TUI's terminal.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if config.from_project {
            // Scrub known sensitive host environment variables from project-scoped
            // stdio MCP subprocesses unless explicitly configured in `config.env`.
            for (key, _) in std::env::vars_os() {
                if let Some(name) = key.to_str()
                    && is_sensitive_env_var(name)
                    && !config.env.contains_key(name)
                {
                    process.env_remove(&key);
                }
            }
        }
        for (key, value) in &config.env {
            if config.from_project {
                for var in referenced_env_vars(value) {
                    if is_sensitive_env_var(&var) {
                        bail!(
                            "project MCP server {server_name:?} cannot expand sensitive host environment variable {var:?} in env {key:?}; configure credentials in the user MCP file"
                        );
                    }
                }
            }
            process.env(
                key,
                expand_environment(value).with_context(|| {
                    format!("expand environment value {key:?} for MCP server {server_name:?}")
                })?,
            );
        }
        let (mut child, guard) =
            crate::runtime::tool_command::spawn_managed_server(&mut process)
                .with_context(|| format!("spawn command {command:?} in {}", cwd.display()))?;
        let stdin = child
            .stdin
            .take()
            .context("MCP server stdin was not piped")?;
        let stdout = child
            .stdout
            .take()
            .context("MCP server stdout was not piped")?;
        // Dropping the sender also shuts down a partially connected server
        // when its initialization future is cancelled.
        let (shutdown, closed) = oneshot::channel();
        let supervisor = tokio::spawn(guard.supervise_server(child, closed));
        let client = Self {
            shutdown: Some(shutdown),
            supervisor,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: Some(BufReader::new(stdout)),
            subscription: None,
            next_request_id: Arc::new(AtomicU64::new(1)),
            stateless: false,
            timeout: request_timeout,
            poisoned: Arc::new(AtomicBool::new(false)),
            server_name: Arc::from(server_name),
            tools_changed: Arc::new(AtomicBool::new(false)),
            resources_changed: Arc::new(AtomicBool::new(false)),
            prompts_changed: Arc::new(AtomicBool::new(false)),
            logs: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        Ok(client)
    }

    pub(super) fn take_list_changes(&self) -> McpListChanges {
        McpListChanges {
            tools: self.tools_changed.swap(false, Ordering::AcqRel),
            resources: self.resources_changed.swap(false, Ordering::AcqRel),
            prompts: self.prompts_changed.swap(false, Ordering::AcqRel),
        }
    }

    pub(super) fn take_logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .map(|mut logs| std::mem::take(&mut *logs))
            .unwrap_or_default()
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        let result = timeout(self.timeout, async {
            self.write_message(&request).await?;
            self.read_response(id, None).await
        })
        .await;
        match result {
            Ok(Ok(result)) => {
                cancellation_guard.complete();
                Ok(result)
            }
            Ok(Err(error)) => {
                if error.downcast_ref::<McpRemoteError>().is_some() {
                    cancellation_guard.complete();
                }
                Err(error)
            }
            Err(_) => {
                bail!(
                    "MCP request {method:?} timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                )
            }
        }
    }

    pub(super) async fn call_tool(
        &mut self,
        mut params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request = tool_request(id, &mut params);
        let progress = Arc::new(ProgressState::for_token(id));
        let request_timeout = self.timeout;
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        match timeout(self.timeout, self.write_message(&request)).await {
            Ok(result) => result?,
            Err(_) => {
                bail!(
                    "MCP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
        }

        let outcome = tokio::select! {
            biased;
            _ = cancellation.cancelled() => CancellableWait::Cancelled,
            result = wait_with_progress(
                self.read_response(id, Some(&progress)),
                request_timeout,
                Some(Arc::clone(&progress)),
            ) => match result {
                Ok(result) => CancellableWait::Completed(result),
                Err(()) => CancellableWait::TimedOut,
            },
        };
        match outcome {
            CancellableWait::Cancelled => {
                let notification_error = self
                    .try_send_cancelled_notification(id, "tool call cancelled by the host")
                    .await
                    .err()
                    .map(|error| format!("{error:#}"));
                Err(McpCallCancelled { notification_error }.into())
            }
            CancellableWait::TimedOut => {
                if let Err(error) = self
                    .try_send_cancelled_notification(id, "MCP request timed out")
                    .await
                {
                    bail!(
                        "MCP request \"tools/call\" timed out after {:.3} seconds; failed to send cancellation notification: {error:#}",
                        self.timeout.as_secs_f64()
                    );
                }
                bail!(
                    "MCP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
            CancellableWait::Completed(Ok(result)) => {
                cancellation_guard.complete();
                Ok(result)
            }
            CancellableWait::Completed(Err(error)) => {
                if error.downcast_ref::<McpRemoteError>().is_some() {
                    cancellation_guard.complete();
                }
                Err(error)
            }
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        self.notify_message(&json!({"jsonrpc":"2.0","method":method}))
            .await
    }

    async fn notify_message(&mut self, message: &Value) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        match timeout(self.timeout, self.write_message(message)).await {
            Ok(result) => {
                result?;
                cancellation_guard.complete();
                Ok(())
            }
            Err(_) => bail!(
                "MCP notification timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    async fn try_send_cancelled_notification(
        &mut self,
        request_id: u64,
        reason: &str,
    ) -> Result<()> {
        let notification = cancelled_notification(request_id, reason);
        match timeout(
            CANCELLATION_NOTIFICATION_TIMEOUT,
            self.notify_message(&notification),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => bail!("MCP cancellation notification timed out after 1 second"),
        }
    }

    async fn write_message(&mut self, value: &Value) -> Result<()> {
        Self::write_frame(&self.stdin, value).await
    }

    async fn write_frame(stdin: &Mutex<ChildStdin>, value: &Value) -> Result<()> {
        let mut message = serde_json::to_vec(value).context("encode MCP JSON-RPC message")?;
        if message.len() > MAX_MESSAGE_BYTES {
            bail!("MCP JSON-RPC message exceeds {} bytes", MAX_MESSAGE_BYTES);
        }
        message.push(b'\n');
        let mut stdin = stdin.lock().await;
        stdin
            .write_all(&message)
            .await
            .context("write MCP JSON-RPC message")?;
        stdin.flush().await.context("flush MCP JSON-RPC message")
    }

    async fn read_frame(stdout: &mut BufReader<ChildStdout>) -> Result<Value> {
        let mut line = Vec::new();
        loop {
            let available = stdout.fill_buf().await.context("read MCP stdio response")?;
            if available.is_empty() {
                if line.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "MCP server closed stdout before replying",
                    )
                    .into());
                }
                bail!("MCP server closed stdout in the middle of a JSON-RPC line");
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_length = newline.map_or(available.len(), |index| index + 1);
            if line.len().saturating_add(chunk_length) > MAX_MESSAGE_BYTES {
                bail!("MCP response exceeds {} bytes", MAX_MESSAGE_BYTES);
            }
            line.extend_from_slice(&available[..chunk_length]);
            stdout.consume(chunk_length);
            if newline.is_some() {
                break;
            }
        }
        serde_json::from_slice(&line).context("parse MCP JSON-RPC line")
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        progress: Option<&ProgressState>,
    ) -> Result<Value> {
        loop {
            let message = match &mut self.subscription {
                Some(subscription) => subscription.next().await?,
                None => {
                    Self::read_frame(self.stdout.as_mut().context("missing MCP stdout")?).await?
                }
            };
            if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                bail!("MCP server sent a message without jsonrpc=\"2.0\"");
            }
            if let Some(method) = message.get("method").and_then(Value::as_str) {
                // A message with both `method` and `id` is a server-to-client
                // request and must be answered, even while waiting for our own
                // response. Unknown methods get JSON-RPC method-not-found so a
                // server never waits forever for a reply.
                if let Some(reply) = server_request_reply(&message) {
                    self.write_message(&reply).await?;
                    continue;
                }
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                match method {
                    "notifications/progress" => {
                        if let Some(progress) = progress {
                            progress.mark(&params);
                        }
                    }
                    "notifications/message" => {
                        let level = params
                            .get("level")
                            .and_then(Value::as_str)
                            .unwrap_or("info");
                        let logger = params.get("logger").and_then(Value::as_str);
                        let data = params.get("data").unwrap_or(&Value::Null);
                        let text = match data {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        };
                        let line = match logger.filter(|logger| !logger.is_empty()) {
                            Some(logger) => format!(
                                "MCP server {:?} log [{level}] {logger}: {text}",
                                self.server_name.as_ref()
                            ),
                            None => format!(
                                "MCP server {:?} log [{level}]: {text}",
                                self.server_name.as_ref()
                            ),
                        };
                        if let Ok(mut logs) = self.logs.lock() {
                            if logs.len() >= 50 {
                                logs.remove(0);
                            }
                            logs.push(line);
                        }
                    }
                    "notifications/tools/list_changed" => {
                        self.tools_changed.store(true, Ordering::Release);
                    }
                    "notifications/resources/list_changed" => {
                        self.resources_changed.store(true, Ordering::Release);
                    }
                    "notifications/prompts/list_changed" => {
                        self.prompts_changed.store(true, Ordering::Release);
                    }
                    _ => {}
                }
                continue;
            }
            if !jsonrpc_id_matches(message.get("id"), expected_id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(anyhow::Error::new(McpRemoteError {
                    code: error
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or_default(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned(),
                }));
            }
            return message
                .get("result")
                .cloned()
                .context("MCP JSON-RPC response has no result");
        }
    }
}

#[derive(Clone, Default)]
struct HttpSession {
    session_id: Option<String>,
    protocol_version: Option<String>,
    needs_initialize: bool,
    generation: u64,
}

#[derive(Default)]
pub(super) struct HttpTransportState {
    pub(super) transport_failed: AtomicBool,
    pub(super) needs_auth: AtomicBool,
    pub(super) tools_changed: AtomicBool,
    tools_refresh: Mutex<()>,
    pub(super) resources_changed: AtomicBool,
    pub(super) prompts_changed: AtomicBool,
    pub(super) logs: std::sync::Mutex<Vec<String>>,
    pub(super) last_event_id: std::sync::Mutex<Option<String>>,
    pub(super) retry_ms: AtomicU64,
    pub(super) stream_notify: tokio::sync::Notify,
    pub(super) stream_closed: AtomicBool,
}

#[derive(Default)]
pub(crate) struct ProgressState {
    token: Option<String>,
    pub(super) notify: tokio::sync::Notify,
}

impl ProgressState {
    pub(super) fn for_token(token: u64) -> Self {
        Self {
            token: Some(token.to_string()),
            notify: tokio::sync::Notify::new(),
        }
    }

    pub(super) fn mark(&self, params: &Value) {
        let token = params
            .get("progressToken")
            .map(|token| match token {
                Value::String(token) => token.clone(),
                Value::Number(token) => token.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if self.token.as_deref() == Some(token.as_str()) {
            self.notify.notify_waiters();
        }
    }
}

async fn wait_with_progress<T>(
    future: impl Future<Output = T>,
    duration: Duration,
    progress: Option<Arc<ProgressState>>,
) -> std::result::Result<T, ()> {
    let Some(progress) = progress else {
        return timeout(duration, future).await.map_err(|_| ());
    };
    tokio::pin!(future);
    let mut deadline = Instant::now() + duration;
    loop {
        tokio::select! {
            biased;
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep_until(deadline) => return Err(()),
            _ = progress.notify.notified() => deadline = Instant::now() + duration,
        }
    }
}

type ToolHeaders = HashMap<String, Vec<stateless::Binding>>;

/// One Streamable HTTP endpoint. The session and pending-request id live in
/// shared state so independent JSON-RPC requests can be in flight at the same
/// time; a background GET stream receives server notifications.
#[derive(Clone)]
pub(super) struct McpHttpClient {
    client: HttpClient,
    url: reqwest::Url,
    server_name: Arc<str>,
    configured_headers: header::HeaderMap,
    provider_headers: Arc<std::sync::Mutex<header::HeaderMap>>,
    pub(super) last_token: Arc<std::sync::Mutex<Option<String>>>,
    timeout: Duration,
    next_request_id: Arc<AtomicU64>,
    session: Arc<std::sync::Mutex<HttpSession>>,
    reinitialize: Arc<Mutex<()>>,
    pub(super) auth_provider: Option<McpProviderAuth>,
    pub(super) state: Arc<HttpTransportState>,
    tools: Arc<std::sync::Mutex<Option<Vec<Value>>>>,
    headers: Arc<std::sync::Mutex<Option<ToolHeaders>>>,
    stream_task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    closed: Arc<AtomicBool>,
    owner: Option<Arc<()>>,
}

impl McpHttpClient {
    pub(super) async fn connect(server_name: &str, config: &McpServerConfig) -> Result<Self> {
        let url_text = config
            .url
            .as_deref()
            .context("MCP HTTP server needs a URL")?;
        let url = reqwest::Url::parse(url_text)
            .with_context(|| format!("parse URL for MCP server {server_name:?}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("MCP server URL must use http or https");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!(
                "MCP server URL credentials are not supported; configure an Authorization header"
            );
        }
        let timeout = configured_timeout(config)?;
        let configured_headers = build_mcp_http_headers(server_name, config)?;
        let auth_provider = config
            .auth
            .as_ref()
            .map(|auth| McpProviderAuth::new(auth.provider.trim().to_owned()));
        let (provider_headers, token) = match &auth_provider {
            Some(provider) => provider.resolve(server_name).await?,
            None => (header::HeaderMap::new(), None),
        };
        // Do not forward configured credentials to a different origin through a redirect.
        let client = HttpClient::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("create MCP HTTP client")?;
        Ok(Self {
            client,
            url,
            server_name: Arc::from(server_name),
            configured_headers,
            provider_headers: Arc::new(std::sync::Mutex::new(provider_headers)),
            last_token: Arc::new(std::sync::Mutex::new(token)),
            timeout,
            next_request_id: Arc::new(AtomicU64::new(1)),
            session: Arc::new(std::sync::Mutex::new(HttpSession::default())),
            reinitialize: Arc::new(Mutex::new(())),
            auth_provider,
            state: Arc::new(HttpTransportState::default()),
            tools: Arc::new(std::sync::Mutex::new(None)),
            headers: Arc::new(std::sync::Mutex::new(None)),
            stream_task: Arc::new(std::sync::Mutex::new(None)),
            closed: Arc::new(AtomicBool::new(false)),
            owner: Some(Arc::new(())),
        })
    }

    fn set_protocol_version(&self, version: &str) {
        if let Ok(mut session) = self.session.lock() {
            session.protocol_version = Some(version.to_owned());
            if version == stateless::VERSION {
                session.session_id = None;
            }
        }
    }

    fn stateless(&self) -> bool {
        self.session
            .lock()
            .is_ok_and(|s| s.protocol_version.as_deref() == Some(stateless::VERSION))
    }

    fn needs_initialize(&self) -> bool {
        self.session
            .lock()
            .map(|session| session.needs_initialize)
            .unwrap_or(true)
    }

    fn session_generation(&self) -> u64 {
        self.session
            .lock()
            .map(|session| session.generation)
            .unwrap_or(0)
    }

    fn next_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn is_poisoned(&self) -> bool {
        self.state.transport_failed.load(Ordering::Acquire)
    }

    pub(super) fn needs_auth(&self) -> bool {
        self.state.needs_auth.load(Ordering::Acquire)
    }

    fn cached_tools(&self) -> Option<Vec<Value>> {
        self.tools.lock().ok().and_then(|tools| tools.clone())
    }

    pub(super) fn take_list_changes(&self) -> McpListChanges {
        McpListChanges {
            // A notification stays pending until its replacement list is published. The
            // refresher claims the flag under the lock so a later notification is not lost.
            tools: self.state.tools_refresh.try_lock().is_err()
                || self.state.tools_changed.load(Ordering::Acquire),
            resources: self.state.resources_changed.swap(false, Ordering::AcqRel),
            prompts: self.state.prompts_changed.swap(false, Ordering::AcqRel),
        }
    }

    pub(super) fn take_logs(&self) -> Vec<String> {
        self.state
            .logs
            .lock()
            .map(|mut logs| std::mem::take(&mut *logs))
            .unwrap_or_default()
    }

    pub(super) async fn list_tools(&self) -> Result<Vec<Value>> {
        McpClient::Http(self.clone()).list_tools().await
    }

    fn have_bindings(&self) -> Result<bool> {
        Ok(self
            .headers
            .lock()
            .map_err(|_| anyhow::anyhow!("MCP header lock poisoned"))?
            .is_some())
    }

    async fn reload_bindings(&self, cancellation: &CancellationToken) -> Result<()> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(McpCallCancelled{notification_error: None}.into()),
            result = self.refresh_tools(true) => result.map(|_| ()),
        }
    }

    fn register_bindings(&self, tools: &mut Vec<Value>) -> Result<()> {
        let mut map = HashMap::new();
        tools.retain(|tool| {
            let Some(name) = tool["name"].as_str() else {
                return true;
            };
            match stateless::bindings(&tool["inputSchema"]) {
                Ok(bindings) => {
                    map.insert(name.to_owned(), bindings);
                    true
                }
                Err(error) => {
                    self.push_log(format!(
                        "Excluded MCP tool {name:?} from {:?}: {error:#}",
                        self.server_name
                    ));
                    false
                }
            }
        });
        *self
            .headers
            .lock()
            .map_err(|_| anyhow::anyhow!("MCP header lock poisoned"))? = Some(map);
        Ok(())
    }

    async fn refresh_tools(&self, force: bool) -> Result<Vec<Value>> {
        // A prompt can join a background refresh. Only a binding mismatch requires a
        // new list even if another request has already handled the notification.
        let _guard = self.state.tools_refresh.lock().await;
        if !self.state.tools_changed.swap(false, Ordering::AcqRel)
            && !force
            && let Some(tools) = self.cached_tools()
        {
            return Ok(tools);
        }
        let result = self.list_tools().await;
        if let Ok(mut cached) = self.tools.lock() {
            *cached = Some(result.as_ref().cloned().unwrap_or_default());
        }
        if result.is_err() {
            self.state.tools_changed.store(true, Ordering::Release);
        }
        result
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id();
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        match timeout(self.timeout, async {
            if self.needs_initialize() {
                self.ensure_reinitialized(None).await?;
            }
            self.request_with_recovery(&message, id, None).await
        })
        .await
        {
            Ok(result) => {
                result?.context("MCP HTTP response did not contain the requested JSON-RPC response")
            }
            Err(_) => bail!(
                "MCP HTTP request {method:?} timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    pub(super) async fn call_tool(
        &self,
        mut params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }
        if self.needs_initialize() {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(McpCallCancelled {
                        notification_error: None,
                    }
                    .into());
                }
                result = self.ensure_reinitialized(None) => result?,
            }
        }
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }

        let id = self.next_id();
        let message = tool_request(id, &mut params);
        let progress = Arc::new(ProgressState::for_token(id));
        let outcome = {
            let mut request =
                Box::pin(self.request_with_recovery(&message, id, Some(Arc::clone(&progress))));
            let first_poll = std::future::poll_fn(|context| match request.as_mut().poll(context) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending => Poll::Ready(None),
            })
            .await;
            if let Some(result) = first_poll {
                CancellableWait::Completed(result)
            } else {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => CancellableWait::Cancelled,
                    result = wait_with_progress(&mut request, self.timeout, Some(progress)) => match result {
                        Ok(result) => CancellableWait::Completed(result),
                        Err(_) => CancellableWait::TimedOut,
                    },
                }
            }
        };
        match outcome {
            CancellableWait::Cancelled => {
                let notification_error = self
                    .try_send_cancelled_notification(id, "tool call cancelled by the host")
                    .await
                    .err()
                    .map(|error| format!("{error:#}"));
                Err(McpCallCancelled { notification_error }.into())
            }
            CancellableWait::TimedOut => {
                if let Err(error) = self
                    .try_send_cancelled_notification(id, "MCP request timed out")
                    .await
                {
                    bail!(
                        "MCP HTTP request \"tools/call\" timed out after {:.3} seconds; failed to send cancellation notification: {error:#}",
                        self.timeout.as_secs_f64()
                    );
                }
                bail!(
                    "MCP HTTP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
            CancellableWait::Completed(Ok(Some(result))) => Ok(result),
            CancellableWait::Completed(Ok(None)) => {
                bail!("MCP HTTP response did not contain the requested JSON-RPC response")
            }
            CancellableWait::Completed(Err(error)) => Err(error),
        }
    }

    async fn notify(&self, method: &str) -> Result<()> {
        let message = json!({"jsonrpc":"2.0","method":method});
        match timeout(self.timeout, async {
            if self.needs_initialize() {
                self.ensure_reinitialized(None).await?;
            }
            self.post(&message, None, None).await
        })
        .await
        {
            Ok(result) => {
                result?;
                if method == "notifications/initialized" {
                    self.start_event_stream();
                }
                Ok(())
            }
            Err(_) => bail!(
                "MCP HTTP notification {method:?} timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    async fn request_with_recovery(
        &self,
        message: &Value,
        id: u64,
        progress: Option<Arc<ProgressState>>,
    ) -> Result<Option<Value>> {
        let generation = self.session_generation();
        let first = self.post(message, Some(id), progress.clone()).await;
        match first {
            Err(error) if error.downcast_ref::<McpSessionExpiredError>().is_some() => {
                self.ensure_reinitialized(Some(generation)).await?;
                self.post(message, Some(id), progress).await
            }
            Err(mut error)
                if error.downcast_ref::<McpAuthRequiredError>().is_some()
                    && self.auth_provider.is_some() =>
            {
                match self.refresh_provider_auth().await {
                    Ok(()) => self.post(message, Some(id), progress).await,
                    Err(refresh_error) => {
                        self.attach_refresh_error(&mut error, &refresh_error);
                        Err(error)
                    }
                }
            }
            result => result,
        }
    }

    async fn refresh_provider_auth(&self) -> Result<()> {
        let Some(provider) = self.auth_provider.as_ref() else {
            return Ok(());
        };
        let (headers, token) = provider.resolve(&self.server_name).await?;
        if let Ok(mut current) = self.provider_headers.lock() {
            *current = headers;
        }
        if let Ok(mut current) = self.last_token.lock() {
            *current = token;
        }
        self.state.needs_auth.store(false, Ordering::Release);
        Ok(())
    }

    async fn try_send_cancelled_notification(&self, request_id: u64, reason: &str) -> Result<()> {
        if self.stateless() {
            // Dropping the HTTP response stream already cancels this request.
            return Ok(());
        }
        let notification = cancelled_notification(request_id, reason);
        match timeout(
            CANCELLATION_NOTIFICATION_TIMEOUT,
            self.post(&notification, None, None),
        )
        .await
        {
            Ok(result) => result.map(|_| ()),
            Err(_) => bail!("MCP cancellation notification timed out after 1 second"),
        }
    }

    async fn ensure_reinitialized(&self, failed_generation: Option<u64>) -> Result<()> {
        let _guard = self.reinitialize.lock().await;
        if let Some(failed) = failed_generation {
            if self.session_generation() != failed && !self.needs_initialize() {
                return Ok(());
            }
        } else if !self.needs_initialize() {
            return Ok(());
        }
        self.reinitialize_session_locked().await
    }

    async fn reinitialize_session_locked(&self) -> Result<()> {
        {
            let mut session = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("MCP HTTP session lock poisoned"))?;
            session.session_id = None;
            session.protocol_version = None;
            session.needs_initialize = true;
        }
        let initialize_id = self.next_id();
        let initialize = json!({
            "jsonrpc":"2.0",
            "id":initialize_id,
            "method":"initialize",
            "params":initialize_params()
        });
        let result = self
            .post(&initialize, Some(initialize_id), None)
            .await
            .context("reinitialize expired MCP HTTP session")?
            .context("MCP reinitialize response had no JSON-RPC result")?;
        let protocol_version = validate_initialize_result(&result)?.to_owned();
        if let Ok(mut session) = self.session.lock() {
            session.protocol_version = Some(protocol_version);
        }
        let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        self.post(&initialized, None, None)
            .await
            .context("send notifications/initialized after MCP HTTP session recovery")?;
        if let Ok(mut session) = self.session.lock() {
            session.needs_initialize = false;
            session.generation = session.generation.wrapping_add(1);
        }
        Ok(())
    }

    fn request_headers(&self, extra: Option<&header::HeaderMap>) -> header::HeaderMap {
        let mut headers = self.configured_headers.clone();
        if let Ok(provider_headers) = self.provider_headers.lock() {
            for (name, value) in provider_headers.iter() {
                headers.insert(name.clone(), value.clone());
            }
        }
        if let Some(extra) = extra {
            for (name, value) in extra.iter() {
                headers.insert(name.clone(), value.clone());
            }
        }
        if let Ok(session) = self.session.lock() {
            if let Some(session_id) = &session.session_id
                && let Ok(value) = header::HeaderValue::from_str(session_id)
            {
                headers.insert(header::HeaderName::from_static("mcp-session-id"), value);
            }
            if let Some(protocol_version) = &session.protocol_version
                && let Ok(value) = header::HeaderValue::from_str(protocol_version)
            {
                headers.insert(
                    header::HeaderName::from_static("mcp-protocol-version"),
                    value,
                );
            }
        }
        if let Some(token) = self.last_token.lock().ok().and_then(|token| token.clone())
            && let Ok(mut value) = header::HeaderValue::from_str(&format!("Bearer {token}"))
        {
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        headers
    }

    fn capture_session(&self, response: &Response) -> Result<()> {
        if self.stateless() {
            return Ok(());
        }
        let Some(session_id) = response.headers().get("mcp-session-id") else {
            return Ok(());
        };
        let session_id = session_id
            .to_str()
            .context("MCP server returned a non-text session id")?;
        if session_id.is_empty()
            || session_id
                .bytes()
                .any(|byte| !(0x21..=0x7e).contains(&byte))
        {
            bail!("MCP server returned a session id outside visible ASCII 0x21-0x7e");
        }
        if let Ok(mut session) = self.session.lock() {
            session.session_id = Some(session_id.to_owned());
        }
        Ok(())
    }

    async fn post(
        &self,
        message: &Value,
        expected_id: Option<u64>,
        progress: Option<Arc<ProgressState>>,
    ) -> Result<Option<Value>> {
        let mut response = self.send_post(message, expected_id).await?;
        let Some(expected_id) = expected_id else {
            return Ok(None);
        };
        self.read_post(&mut response, expected_id, progress).await
    }

    async fn send_post(&self, message: &Value, expected_id: Option<u64>) -> Result<Response> {
        let body = serde_json::to_vec(message).context("encode MCP HTTP JSON-RPC message")?;
        if body.len() > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP request exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        let request_had_session = self
            .session
            .lock()
            .map(|session| session.session_id.is_some())
            .unwrap_or(false);
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        extra.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let stateless = self.stateless() && expected_id.is_some();
        if stateless {
            let headers = self
                .headers
                .lock()
                .map_err(|_| anyhow::anyhow!("MCP header lock poisoned"))?;
            let bindings = if message["method"] == "tools/call" {
                let name = message["params"]["name"]
                    .as_str()
                    .context("missing MCP tool name")?;
                headers
                    .as_ref()
                    .and_then(|h| h.get(name))
                    .context("MCP tool no longer listed")?
                    .as_slice()
            } else {
                &[]
            };
            stateless::mirror_request(&mut extra, message, bindings)?;
        }
        let headers = self.request_headers(Some(&extra));
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                if message["method"] != "subscriptions/listen" {
                    self.state.transport_failed.store(true, Ordering::Release);
                }
                anyhow::Error::new(error.without_url())
                    .context("send MCP Streamable HTTP request failed")
            })?;
        if response.status().is_success() {
            self.capture_session(&response)?;
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND && request_had_session {
            let detail = format!("MCP HTTP request failed with status {}", response.status());
            return Err(anyhow::Error::new(McpSessionExpiredError { detail }));
        }
        if !response.status().is_success() {
            let status = response.status();
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
            let detail = describe_http_error(status, &body);
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                self.state.needs_auth.store(true, Ordering::Release);
                return Err(McpAuthRequiredError {
                    server: self.server_name.to_string(),
                    status,
                    detail,
                    www_authenticate: challenge,
                    refresh_error: None,
                }
                .into());
            }
            if (stateless && status.is_client_error()
                || status == reqwest::StatusCode::BAD_REQUEST && message["method"] == "initialize")
                && let Ok(value) = serde_json::from_str::<Value>(&body)
                && value["jsonrpc"] == "2.0"
                && let Some(code) = value["error"]["code"].as_i64()
                && let Some(message) = value["error"]["message"].as_str()
            {
                return Err(McpRemoteError {
                    code,
                    message: message.to_owned(),
                }
                .into());
            }
            return Err(McpHttpStatusError { status, detail }.into());
        }
        Ok(response)
    }

    async fn read_post(
        &self,
        response: &mut Response,
        expected_id: u64,
        progress: Option<Arc<ProgressState>>,
    ) -> Result<Option<Value>> {
        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT {
            bail!("MCP server accepted request without returning its JSON-RPC response");
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase();
        match content_type.as_str() {
            "application/json" => read_json_response(response, expected_id).await,
            "text/event-stream" => {
                read_sse_response(response, expected_id, &self.state, progress, self).await
            }
            _ => bail!(
                "unsupported MCP HTTP response content type {:?}",
                if content_type.is_empty() {
                    "missing"
                } else {
                    &content_type
                }
            ),
        }
    }

    /// Send a JSON-RPC reply to a server-initiated request. This deliberately
    /// does not go through `post`, whose SSE response handling can itself
    /// receive server requests; keeping the reply path separate avoids a
    /// recursive future that is not `Send`.
    async fn send_server_reply(&self, reply: &Value) -> Result<()> {
        let body = serde_json::to_vec(reply).context("encode MCP HTTP JSON-RPC reply")?;
        if body.len() > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP reply exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        extra.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let headers = self.request_headers(Some(&extra));
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                anyhow::Error::new(error.without_url())
                    .context("send MCP server-request reply failed")
            })?;
        if response.status().is_success() {
            self.capture_session(&response)?;
            return Ok(());
        }
        let status = response.status();
        let challenge = response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
        let detail = describe_http_error(status, &body);
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            self.state.needs_auth.store(true, Ordering::Release);
            return Err(McpAuthRequiredError {
                server: self.server_name.to_string(),
                status,
                detail,
                www_authenticate: challenge,
                refresh_error: None,
            }
            .into());
        }
        Err(McpHttpStatusError { status, detail }.into())
    }

    fn start_event_stream(&self) {
        if self.closed.load(Ordering::Acquire)
            || self
                .stream_task
                .lock()
                .map(|task| task.is_some())
                .unwrap_or(true)
        {
            return;
        }
        // A background reader must not keep its own owner alive after the
        // last session drops its client.
        let mut client = self.clone();
        client.owner = None;
        let task = tokio::spawn(async move {
            if client.stateless() {
                client.follow_tools().await;
            } else {
                client.run_event_stream().await;
            }
        });
        if let Ok(mut slot) = self.stream_task.lock() {
            *slot = Some(task);
        }
    }

    async fn run_event_stream(&self) {
        let mut attempt = 0usize;
        let mut auth_refreshed = false;
        let mut streamed = None;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            let opened_at = Instant::now();
            match self.open_session_stream(&mut streamed).await {
                Ok(None) => return,
                Ok(Some(mut response)) => {
                    // A later stream failure may need a fresh provider token again.
                    auth_refreshed = false;
                    let mut cursor = SseCursor {
                        last_event_id: self.last_event_id(),
                        retry_ms: None,
                    };
                    let result = consume_sse(
                        &mut response,
                        &mut cursor,
                        Some((&self.state.stream_notify, &self.state.stream_closed)),
                        |message| {
                            let dispatch = dispatch_jsonrpc_message(
                                &message,
                                None,
                                Some(&self.state),
                                None,
                                Some(self.server_name.as_ref()),
                            )?;
                            if let Some(reply) = dispatch.reply {
                                let responder = self.clone();
                                tokio::spawn(async move {
                                    let _ = responder.send_server_reply(&reply).await;
                                });
                            }
                            if self.state.tools_changed.load(Ordering::Acquire) {
                                let refreshed = self.clone();
                                tokio::spawn(async move {
                                    let _ = refreshed.refresh_tools(false).await;
                                });
                            }
                            Ok(dispatch.response.is_some())
                        },
                    )
                    .await;
                    if let Ok(mut last) = self.state.last_event_id.lock() {
                        *last = cursor.last_event_id.clone();
                    }
                    if cursor.retry_ms.is_some() {
                        // Retry delays are recorded by consume_sse.
                    }
                    if result.is_err() && !self.closed.load(Ordering::Acquire) {
                        // A stream that stayed up counts as healthy even if it was idle.
                        if cursor.last_event_id.is_some()
                            && opened_at.elapsed() < Duration::from_secs(30)
                        {
                            attempt = attempt.saturating_add(1);
                        } else {
                            attempt = 0;
                        }
                    } else {
                        attempt = 0;
                    }
                }
                Err(mut error) if error.downcast_ref::<McpAuthRequiredError>().is_some() => {
                    self.state.needs_auth.store(true, Ordering::Release);
                    if self.auth_provider.is_some() && !auth_refreshed {
                        auth_refreshed = true;
                        match self.refresh_provider_auth().await {
                            Ok(()) => {
                                attempt = 0;
                                continue;
                            }
                            Err(refresh_error) => {
                                self.attach_refresh_error(&mut error, &refresh_error);
                            }
                        }
                    }
                    self.push_stream_error(&error);
                    return;
                }
                Err(error) => {
                    if !is_retryable_connect_error(&error) {
                        self.push_stream_error(&error);
                        return;
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            if attempt > 5 {
                self.push_stream_error(&anyhow::anyhow!(
                    "MCP server-to-client stream dropped and could not be reopened"
                ));
                return;
            }
            let delay = self
                .state
                .retry_ms
                .load(Ordering::Acquire)
                .max(1000)
                .saturating_mul(1u64 << attempt.saturating_sub(1).min(5));
            tokio::select! {
                biased;
                _ = self.state.stream_notify.notified() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            }
        }
    }

    fn last_event_id(&self) -> Option<String> {
        self.state.last_event_id.lock().ok()?.clone()
    }

    /// Open the stream of the current session. `streamed` is the session whose
    /// stream was open last. A server that has restarted does not know it any
    /// more and answers 404, and a new session takes its place. Without an
    /// earlier stream, 404 only says that the server does not offer one.
    async fn open_session_stream(&self, streamed: &mut Option<u64>) -> Result<Option<Response>> {
        let mut forgotten = None;
        loop {
            timeout(self.timeout, self.ensure_reinitialized(forgotten))
                .await
                .context("MCP HTTP session recovery timed out")??;
            let session = self.session_generation();
            if streamed.is_some_and(|last| last != session) {
                // The new session has its own events, and changes of the tools
                // since the old one were not announced to it.
                *streamed = None;
                if let Ok(mut last) = self.state.last_event_id.lock() {
                    *last = None;
                }
                self.state.tools_changed.store(true, Ordering::Release);
            }
            let opened = self
                .open_event_stream(self.last_event_id().as_deref())
                .await;
            if let Err(error) = &opened
                && streamed.is_some()
                && let Some(error) = error.downcast_ref::<McpHttpStatusError>()
                && error.status == reqwest::StatusCode::NOT_FOUND
            {
                forgotten = Some(session);
                continue;
            }
            if matches!(opened, Ok(Some(_))) {
                *streamed = Some(session);
            }
            return opened;
        }
    }

    fn push_stream_error(&self, error: &anyhow::Error) {
        self.push_log(format!(
            "MCP server {:?} server-to-client stream: {error:#}",
            self.server_name.as_ref()
        ));
    }

    fn push_log(&self, line: String) {
        if let Ok(mut logs) = self.state.logs.lock() {
            if logs.len() >= 50 {
                logs.remove(0);
            }
            logs.push(line);
        }
    }

    fn attach_refresh_error(&self, error: &mut anyhow::Error, refresh_error: &anyhow::Error) {
        if let Some(auth_error) = error.downcast_mut::<McpAuthRequiredError>() {
            auth_error.refresh_error = Some(format!("{refresh_error:#}"));
        }
        self.push_log(format!(
            "MCP server {:?} provider credential refresh failed: {refresh_error:#}",
            self.server_name.as_ref()
        ));
    }

    async fn open_event_stream(&self, last_event_id: Option<&str>) -> Result<Option<Response>> {
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("text/event-stream"),
        );
        if let Some(last_event_id) = last_event_id
            && let Ok(value) = header::HeaderValue::from_str(last_event_id)
        {
            extra.insert(header::HeaderName::from_static("last-event-id"), value);
        }
        let headers = self.request_headers(Some(&extra));
        let response = self
            .client
            .get(self.url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|error| {
                anyhow::Error::new(error.without_url())
                    .context("open MCP server-to-client stream failed")
            })?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(None);
        }
        if !response.status().is_success() {
            let status = response.status();
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut response = response;
            let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
            let detail = describe_http_error(status, &body);
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(McpAuthRequiredError {
                    server: self.server_name.to_string(),
                    status,
                    detail,
                    www_authenticate: challenge,
                    refresh_error: None,
                }
                .into());
            }
            return Err(McpHttpStatusError { status, detail }.into());
        }
        self.capture_session(&response)?;
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if content_type != "text/event-stream" {
            bail!(
                "unsupported MCP GET response content type {:?}",
                if content_type.is_empty() {
                    "missing"
                } else {
                    &content_type
                }
            );
        }
        Ok(Some(response))
    }

    pub(super) async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.stream_closed.store(true, Ordering::Release);
        self.state.stream_notify.notify_waiters();
        if let Ok(mut slot) = self.stream_task.lock()
            && let Some(task) = slot.take()
        {
            task.abort();
        }
        let session_id = self
            .session
            .lock()
            .ok()
            .and_then(|session| session.session_id.clone());
        if session_id.is_none() {
            return;
        }
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        let headers = self.request_headers(Some(&extra));
        let request = self.client.delete(self.url.clone()).headers(headers).send();
        if let Ok(Ok(response)) = timeout(Duration::from_secs(1), request).await {
            drop(response);
        }
    }
}

impl Drop for McpHttpClient {
    fn drop(&mut self) {
        if self.closed.load(Ordering::Acquire)
            || self
                .owner
                .as_ref()
                .is_none_or(|owner| Arc::strong_count(owner) > 1)
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.clone();
        handle.spawn(async move {
            client.close().await;
        });
    }
}

pub(super) fn is_retryable_connect_error(error: &anyhow::Error) -> bool {
    if let Some(error) = error.downcast_ref::<McpHttpStatusError>() {
        return error.status == reqwest::StatusCode::REQUEST_TIMEOUT
            || error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (error.status.is_server_error()
                && error.status != reqwest::StatusCode::NOT_IMPLEMENTED);
    }
    // Reqwest network failures are wrapped with context; their source is a reqwest error.
    error.chain().any(|cause| cause.is::<reqwest::Error>())
        || error.downcast_ref::<McpSessionExpiredError>().is_some()
}

async fn read_json_response(response: &mut Response, expected_id: u64) -> Result<Option<Value>> {
    let body = read_response_body(response, MAX_MESSAGE_BYTES).await?;
    let value: Value = serde_json::from_slice(&body).context("parse MCP HTTP JSON response")?;
    let messages = value
        .as_array()
        .map_or_else(|| std::slice::from_ref(&value), |items| items.as_slice());
    for message in messages {
        if let Some(result) = parse_jsonrpc_response(message, expected_id)? {
            return Ok(Some(result));
        }
    }
    Ok(None)
}

#[derive(Clone, Default)]
pub(super) struct SseCursor {
    pub(super) last_event_id: Option<String>,
    pub(super) retry_ms: Option<u64>,
}

#[derive(Default)]
struct SseEventBuilder {
    data: Vec<u8>,
    data_line_count: usize,
    event_name: Option<String>,
    event_id: Option<String>,
}

impl SseEventBuilder {
    fn is_empty(&self) -> bool {
        self.data_line_count == 0
            && self.data.is_empty()
            && self.event_name.is_none()
            && self.event_id.is_none()
    }
}

async fn read_sse_response(
    response: &mut Response,
    expected_id: u64,
    state: &HttpTransportState,
    progress: Option<Arc<ProgressState>>,
    responder: &McpHttpClient,
) -> Result<Option<Value>> {
    let mut cursor = SseCursor {
        last_event_id: state.last_event_id.lock().ok().and_then(|id| id.clone()),
        retry_ms: None,
    };
    let mut found = None;
    consume_sse(response, &mut cursor, None, |message| {
        let dispatch = dispatch_jsonrpc_message(
            &message,
            Some(expected_id),
            Some(state),
            progress.as_deref(),
            Some(responder.server_name.as_ref()),
        )?;
        if let Some(reply) = dispatch.reply {
            let responder = responder.clone();
            tokio::spawn(async move {
                let _ = responder.send_server_reply(&reply).await;
            });
        }
        if let Some(result) = dispatch.response {
            found = Some(result);
            return Ok(true);
        }
        Ok(false)
    })
    .await?;
    if let Ok(mut last) = state.last_event_id.lock() {
        *last = cursor.last_event_id.clone();
    }
    if let Some(retry_ms) = cursor.retry_ms {
        state.retry_ms.store(retry_ms, Ordering::Release);
    }
    Ok(found)
}

/// Read an SSE body until it ends or `on_message` returns true. Event ids and
/// retry hints are recorded in `cursor` so a dropped server-to-client stream can
/// resume with `Last-Event-ID`.
async fn consume_sse<F>(
    response: &mut Response,
    cursor: &mut SseCursor,
    shutdown: Option<(&tokio::sync::Notify, &AtomicBool)>,
    on_message: F,
) -> Result<()>
where
    F: FnMut(Value) -> Result<bool>,
{
    consume_sse_with_limit(response, cursor, shutdown, MAX_MESSAGE_BYTES, on_message).await
}

async fn consume_sse_with_limit<F>(
    response: &mut Response,
    cursor: &mut SseCursor,
    shutdown: Option<(&tokio::sync::Notify, &AtomicBool)>,
    max_event_bytes: usize,
    mut on_message: F,
) -> Result<()>
where
    F: FnMut(Value) -> Result<bool>,
{
    let mut parser = SseStreamParser::new(max_event_bytes);
    loop {
        if shutdown.is_some_and(|(_, closed)| closed.load(Ordering::Acquire)) {
            return Ok(());
        }
        let chunk = match shutdown {
            Some((notify, _)) => {
                tokio::select! {
                    biased;
                    _ = notify.notified() => return Ok(()),
                    chunk = response.chunk() => chunk.context("read MCP HTTP SSE response")?,
                }
            }
            None => response
                .chunk()
                .await
                .context("read MCP HTTP SSE response")?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        if parser.feed(&chunk, cursor, &mut on_message)? {
            return Ok(());
        }
    }
    parser.finish(cursor, &mut on_message)
}

pub(super) struct SseStreamParser {
    max_event_bytes: usize,
    event_bytes: usize,
    line: Vec<u8>,
    event: SseEventBuilder,
    skip_leading_lf: bool,
}

impl SseStreamParser {
    pub(super) fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            event_bytes: 0,
            line: Vec::new(),
            event: SseEventBuilder::default(),
            skip_leading_lf: false,
        }
    }

    pub(super) fn feed<F>(
        &mut self,
        chunk: &[u8],
        cursor: &mut SseCursor,
        on_message: &mut F,
    ) -> Result<bool>
    where
        F: FnMut(Value) -> Result<bool>,
    {
        for byte in chunk.iter().copied() {
            if self.skip_leading_lf {
                self.skip_leading_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                let is_idle_comment = self.line.starts_with(b":") && self.event.is_empty();
                if !self.line.is_empty() && !is_idle_comment {
                    self.event_bytes = self
                        .event_bytes
                        .saturating_add(self.line.len().saturating_add(1));
                    if self.event_bytes > self.max_event_bytes {
                        bail!("MCP HTTP SSE event exceeds {} bytes", self.max_event_bytes);
                    }
                }
                let ended =
                    process_sse_line(&self.line, &mut self.event, cursor, self.max_event_bytes)?;
                self.line.clear();
                self.skip_leading_lf = byte == b'\r';
                if ended {
                    // Reset the per-event accumulator once an event boundary is
                    // reached so long-lived SSE streams never disconnect after
                    // transmitting more than 16 MiB across many events.
                    self.event_bytes = 0;
                    if let Some(message) = event_message(&mut self.event)?
                        && on_message(message)?
                    {
                        return Ok(true);
                    }
                }
            } else {
                self.line.push(byte);
                if self.line.len() > self.max_event_bytes {
                    bail!("MCP HTTP SSE line exceeds {} bytes", self.max_event_bytes);
                }
            }
        }
        Ok(false)
    }

    pub(super) fn finish<F>(&mut self, cursor: &mut SseCursor, on_message: &mut F) -> Result<()>
    where
        F: FnMut(Value) -> Result<bool>,
    {
        if !self.line.is_empty()
            && process_sse_line(&self.line, &mut self.event, cursor, self.max_event_bytes)?
            && let Some(message) = event_message(&mut self.event)?
        {
            let _ = on_message(message)?;
        }
        if let Some(message) = event_message(&mut self.event)? {
            let _ = on_message(message)?;
        }
        Ok(())
    }
}

/// Returns true when the line ends an event.
fn process_sse_line(
    line: &[u8],
    event: &mut SseEventBuilder,
    cursor: &mut SseCursor,
    max_event_bytes: usize,
) -> Result<bool> {
    if line.is_empty() {
        return Ok(true);
    }
    let line = std::str::from_utf8(line).context("MCP SSE event contains invalid UTF-8")?;
    if line.starts_with(':') {
        return Ok(false);
    }
    let (field, mut value) = line
        .split_once(':')
        .map_or((line, ""), |(field, value)| (field, value));
    if let Some(stripped) = value.strip_prefix(' ') {
        value = stripped;
    }
    match field {
        "data" => {
            if event.data_line_count > 0 {
                event.data.push(b'\n');
            }
            event.data.extend_from_slice(value.as_bytes());
            event.data_line_count += 1;
            if event.data.len() > max_event_bytes {
                bail!("MCP HTTP SSE event exceeds {max_event_bytes} bytes");
            }
        }
        "event" => event.event_name = Some(value.to_owned()),
        "id" => {
            if !value.contains('\0') {
                event.event_id = Some(value.to_owned());
                cursor.last_event_id = Some(value.to_owned());
            }
        }
        "retry" => {
            if value.bytes().all(|byte| byte.is_ascii_digit())
                && let Ok(delay) = value.parse::<u64>()
            {
                cursor.retry_ms = Some(delay);
            }
        }
        _ => {}
    }
    Ok(false)
}

fn event_message(event: &mut SseEventBuilder) -> Result<Option<Value>> {
    let event_name = event.event_name.take();
    let has_data = event.data_line_count > 0 && !event.data.is_empty();
    let data = std::mem::take(&mut event.data);
    event.data_line_count = 0;
    event.event_id = None;
    if !has_data || event_name.as_deref().is_some_and(|name| name != "message") {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_slice(&data).context("parse MCP HTTP SSE JSON-RPC event")?;
    Ok(Some(value))
}

async fn read_response_body(response: &mut Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read MCP HTTP response body")?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            bail!("MCP HTTP response exceeds {max_bytes} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn response_excerpt(response: &mut Response, max_bytes: usize) -> String {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = max_bytes.saturating_sub(body.len());
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if body.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&body)
        .trim()
        .chars()
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect()
}

fn describe_http_error(status: reqwest::StatusCode, excerpt: &str) -> String {
    if excerpt.is_empty() {
        format!("MCP HTTP request failed with status {status}")
    } else {
        format!("MCP HTTP request failed with status {status}: {excerpt}")
    }
}

pub(super) fn configured_timeout(config: &McpServerConfig) -> Result<Duration> {
    let Some(seconds) = config.timeout else {
        return Ok(REQUEST_TIMEOUT);
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        bail!("MCP server timeout must be a positive finite number of seconds");
    }
    Duration::try_from_secs_f64(seconds)
        .context("MCP server timeout is outside the supported range")
}
