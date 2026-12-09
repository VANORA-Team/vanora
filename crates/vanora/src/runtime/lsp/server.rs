//! A single language server process and its JSON-RPC client state.

use std::collections::HashMap;
use std::future::{Future, pending};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::runtime::CancellationToken;
use crate::runtime::lsp::approval::{StartApproval, StartGate};
use crate::runtime::lsp::config::{LspConfig, LspServerConfig};
use crate::runtime::lsp::position::PositionEncoding;
use crate::runtime::lsp::protocol::{
    Diagnostic, PublishDiagnosticsParams, ServerCapabilities, error_message, read_message,
    response_error, response_result, write_message,
};
use crate::runtime::lsp::uri::{path_to_uri, uri_to_path};

const MAX_STDERR_BYTES: usize = 8 * 1024;
const DIAGNOSTIC_QUIET: Duration = Duration::from_millis(250);
const PROGRESS_QUIET: Duration = Duration::from_millis(250);
const CONTENT_MODIFIED: i64 = -32801;
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

async fn wait_for_io<T>(
    deadline: Instant,
    cancellation: Option<&CancellationToken>,
    operation: impl Future<Output = T>,
) -> Result<T> {
    let cancelled = async {
        match cancellation {
            Some(cancellation) => cancellation.cancelled().await,
            None => pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = cancelled => bail!("Operation aborted"),
        result = tokio::time::timeout_at(deadline.into(), operation) => {
            result.context("LSP I/O timed out")
        }
    }
}

#[derive(Clone)]
struct DocumentState {
    version: i64,
    text: String,
}

#[derive(Clone)]
struct PublishedDiagnostics {
    version: Option<i64>,
    items: Vec<Diagnostic>,
    updated: Instant,
}

#[derive(Clone, Debug)]
struct ProgressEntry {
    title: String,
    message: String,
    blocking: bool,
}

#[derive(Default)]
struct Progress {
    entries: HashMap<String, ProgressEntry>,
    last_blocking_end: Option<Instant>,
}

impl Progress {
    fn is_blocking(&self) -> bool {
        self.entries.values().any(|entry| entry.blocking)
    }
}

struct ResponseError {
    code: Option<i64>,
    message: String,
}

struct PulledDiagnostics {
    result_id: Option<String>,
    items: Vec<Diagnostic>,
}

pub(crate) struct ServerHandle {
    id: String,
    root: PathBuf,
    config: LspServerConfig,
    writer: AsyncMutex<Box<dyn AsyncWrite + Unpin + Send>>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, ResponseError>>>>,
    next_id: AtomicI64,
    alive: AtomicBool,
    capabilities: OnceLock<ServerCapabilities>,
    encoding: OnceLock<PositionEncoding>,
    documents: AsyncMutex<HashMap<String, DocumentState>>,
    published: Mutex<HashMap<String, PublishedDiagnostics>>,
    pulled: Mutex<HashMap<String, PulledDiagnostics>>,
    progress: Mutex<Progress>,
    first_ready_wait: OnceLock<Instant>,
    progress_notify: tokio::sync::Notify,
    started_at: Instant,
    stderr: Mutex<String>,
    child: Mutex<Option<Child>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
}

struct PendingRequest<'a> {
    server: &'a ServerHandle,
    id: i64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.server
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

struct FrameWrite<'a> {
    server: &'a ServerHandle,
    completed: bool,
}

impl Drop for FrameWrite<'_> {
    fn drop(&mut self) {
        if !self.completed {
            // A dropped future can have written only part of the JSON-RPC frame.
            self.server.alive.store(false, Ordering::SeqCst);
            self.server
                .fail_pending("LSP connection closed after an incomplete write");
            if let Some(mut child) = self
                .server
                .child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = child.start_kill();
            }
        }
    }
}

fn blocking_progress(title: &str, message: &str) -> bool {
    let text = format!("{title} {message}").to_ascii_lowercase();
    [
        "index",
        "loading",
        "prep",
        "analyz",
        "scan",
        "fetching",
        "building",
        "cargo check",
    ]
    .iter()
    .any(|keyword| text.contains(keyword))
}

impl ServerHandle {
    pub(crate) async fn spawn(
        config: LspServerConfig,
        root: &Path,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Arc<Self>> {
        let mut command = Command::new(&config.command);
        command
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .args(&config.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in &config.env {
            command.env(key, value);
        }
        let mut child = command.spawn().with_context(|| {
            format!(
                "could not start LSP server `{}` (`{}`)",
                config.id, config.command
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .context("LSP server stdin was not captured")?;
        let stdout = child
            .stdout
            .take()
            .context("LSP server stdout was not captured")?;
        let stderr = child
            .stderr
            .take()
            .context("LSP server stderr was not captured")?;
        let server = Arc::new(Self::new(
            config,
            root.to_path_buf(),
            Box::new(stdin),
            Some(child),
        ));
        server.start_reader(Box::new(stdout));
        server.start_stderr(stderr);
        match server.initialize(timeout, cancellation).await {
            Ok(()) => Ok(server),
            Err(error) => {
                server.alive.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    async fn connect(
        config: LspServerConfig,
        root: &Path,
        writer: Box<dyn AsyncWrite + Unpin + Send>,
        reader: Box<dyn AsyncRead + Unpin + Send>,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Arc<Self>> {
        let server = Arc::new(Self::new(config, root.to_path_buf(), writer, None));
        server.start_reader(reader);
        server.initialize(timeout, cancellation).await?;
        Ok(server)
    }

    fn new(
        config: LspServerConfig,
        root: PathBuf,
        writer: Box<dyn AsyncWrite + Unpin + Send>,
        child: Option<Child>,
    ) -> Self {
        Self {
            id: config.id.clone(),
            root,
            config,
            writer: AsyncMutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            alive: AtomicBool::new(true),
            capabilities: OnceLock::new(),
            encoding: OnceLock::new(),
            documents: AsyncMutex::new(HashMap::new()),
            published: Mutex::new(HashMap::new()),
            pulled: Mutex::new(HashMap::new()),
            progress: Mutex::new(Progress::default()),
            first_ready_wait: OnceLock::new(),
            progress_notify: tokio::sync::Notify::new(),
            started_at: Instant::now(),
            stderr: Mutex::new(String::new()),
            child: Mutex::new(child),
            reader_task: Mutex::new(None),
            stderr_task: Mutex::new(None),
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub(crate) fn encoding(&self) -> PositionEncoding {
        self.encoding
            .get()
            .copied()
            .unwrap_or(PositionEncoding::Utf16)
    }

    fn capabilities(&self) -> &ServerCapabilities {
        self.capabilities.get_or_init(ServerCapabilities::default)
    }

    fn start_reader(self: &Arc<Self>, reader: Box<dyn AsyncRead + Unpin + Send>) {
        let weak = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            loop {
                match read_message(&mut reader).await {
                    Ok(Some(message)) => {
                        let Some(server) = weak.upgrade() else {
                            break;
                        };
                        server.handle_message(message).await;
                    }
                    Ok(None) => break,
                    Err(error) => {
                        if let Some(server) = weak.upgrade() {
                            server.push_stderr(&format!("LSP read error: {error:#}"));
                        }
                        break;
                    }
                }
            }
            if let Some(server) = weak.upgrade() {
                server.alive.store(false, Ordering::SeqCst);
                server.fail_pending("LSP server closed the connection");
            }
        });
        if let Ok(mut slot) = self.reader_task.lock() {
            *slot = Some(task);
        }
    }

    fn start_stderr(self: &Arc<Self>, mut stderr: tokio::process::ChildStderr) {
        let weak = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            let mut pending = Vec::new();
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) => {
                        if !pending.is_empty()
                            && let Some(server) = weak.upgrade()
                        {
                            server.push_stderr(&String::from_utf8_lossy(&pending));
                        }
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                    Ok(read) => {
                        let mut slice = &chunk[..read];
                        while let Some(newline) = slice.iter().position(|&byte| byte == b'\n') {
                            let take =
                                (MAX_STDERR_BYTES.saturating_sub(pending.len())).min(newline);
                            pending.extend_from_slice(&slice[..take]);
                            if let Some(server) = weak.upgrade() {
                                server.push_stderr(&String::from_utf8_lossy(&pending));
                            }
                            pending.clear();
                            slice = &slice[newline + 1..];
                        }
                        while !slice.is_empty() {
                            let available = MAX_STDERR_BYTES.saturating_sub(pending.len());
                            if available == 0 {
                                if let Some(server) = weak.upgrade() {
                                    server.push_stderr(&String::from_utf8_lossy(&pending));
                                }
                                pending.clear();
                                continue;
                            }
                            let take = available.min(slice.len());
                            pending.extend_from_slice(&slice[..take]);
                            slice = &slice[take..];
                            if pending.len() >= MAX_STDERR_BYTES {
                                if let Some(server) = weak.upgrade() {
                                    server.push_stderr(&String::from_utf8_lossy(&pending));
                                }
                                pending.clear();
                            }
                        }
                    }
                }
            }
        });
        if let Ok(mut slot) = self.stderr_task.lock() {
            *slot = Some(task);
        }
    }

    async fn initialize(&self, timeout: Duration, cancellation: &CancellationToken) -> Result<()> {
        let root_uri = path_to_uri(&self.root)?;
        let root_name = self
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_owned();
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "vanora", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri.clone(),
            "workspaceFolders": [{"uri": root_uri, "name": root_name}],
            "capabilities": {
                "workspace": {"workspaceFolders": true, "symbol": {}},
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false, "willSave": false, "didSave": false},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "publishDiagnostics": {"versionSupport": true},
                    "diagnostic": {"dynamicRegistration": false, "relatedDocumentSupport": false}
                },
                "window": {"workDoneProgress": true},
                "general": {"positionEncodings": ["utf-16", "utf-8", "utf-32"]}
            }
        });
        if let Some(options) = &self.config.initialization_options {
            params["initializationOptions"] = options.clone();
        }
        let initialize_timeout = timeout.max(Duration::from_secs(30));
        let result = self
            .request("initialize", params, initialize_timeout, cancellation)
            .await
            .with_context(|| format!("initialize LSP server `{}`", self.id))?;
        let capabilities: ServerCapabilities = serde_json::from_value(
            result
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
        )
        .unwrap_or_default();
        let encoding = PositionEncoding::from_lsp(capabilities.position_encoding.as_deref());
        let _ = self.capabilities.set(capabilities);
        let _ = self.encoding.set(encoding);
        let deadline = Instant::now() + initialize_timeout;
        self.notify("initialized", json!({}), deadline, Some(cancellation))
            .await?;
        if let Some(settings) = &self.config.settings
            && let Err(error) = self
                .notify(
                    "workspace/didChangeConfiguration",
                    json!({"settings": settings}),
                    deadline,
                    Some(cancellation),
                )
                .await
        {
            self.push_stderr(&format!("could not send configuration: {error:#}"));
        }
        Ok(())
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        let navigation = matches!(
            method,
            "textDocument/definition"
                | "textDocument/references"
                | "textDocument/hover"
                | "textDocument/documentSymbol"
                | "workspace/symbol"
        );
        let read_only = navigation || method == "textDocument/diagnostic";
        let mut retries = 0;
        loop {
            let reply = self
                .request_once(method, &params, deadline, timeout, cancellation)
                .await?;
            let retry = match &reply {
                Ok(value) => {
                    navigation
                        && (value.is_null() || value.as_array().is_some_and(Vec::is_empty))
                        && self.is_warming_up()
                }
                Err(error) => read_only && error.code == Some(CONTENT_MODIFIED),
            };
            let delay = Duration::from_millis(200 * (retries + 1));
            if !retry || retries >= 5 || deadline.saturating_duration_since(Instant::now()) <= delay
            {
                return reply.map_err(|error| {
                    anyhow::anyhow!(
                        "`{method}` failed on LSP server `{}`: {}{}",
                        self.id,
                        error.message,
                        self.stderr_hint()
                    )
                });
            }
            retries += 1;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn request_once(
        &self,
        method: &str,
        params: &Value,
        deadline: Instant,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Result<Value, ResponseError>> {
        if !self.is_alive() {
            bail!(
                "LSP server `{}` is not running{}",
                self.id,
                self.stderr_hint()
            );
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        let _pending = PendingRequest { server: self, id };
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.send_value(message, deadline, Some(cancellation)).await {
            bail!(
                "could not send `{method}` to LSP server `{}`: {error:#}",
                self.id
            );
        }
        let outcome = tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = tokio::time::timeout_at(deadline.into(), receiver) => Some(result),
        };
        match outcome {
            None => {
                self.abandon_request(id, method).await;
                bail!("Operation aborted");
            }
            Some(Err(_elapsed)) => {
                self.abandon_request(id, method).await;
                bail!(
                    "LSP server `{}` timed out after {} ms handling `{method}`{}",
                    self.id,
                    timeout.as_millis(),
                    self.stderr_hint()
                );
            }
            Some(Ok(Err(_closed))) => {
                bail!(
                    "LSP server `{}` closed while handling `{method}`{}",
                    self.id,
                    self.stderr_hint()
                );
            }
            Some(Ok(Ok(reply))) => Ok(reply),
        }
    }

    async fn abandon_request(&self, id: i64, method: &str) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if let Err(error) = self
            .notify(
                "$/cancelRequest",
                json!({"id": id}),
                Instant::now() + CONTROL_WRITE_TIMEOUT,
                None,
            )
            .await
        {
            self.push_stderr(&format!(
                "could not cancel `{method}` request {id}: {error:#}"
            ));
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        self.send_value(
            json!({"jsonrpc": "2.0", "method": method, "params": params}),
            deadline,
            cancellation,
        )
        .await
    }

    async fn send_value(
        &self,
        value: Value,
        deadline: Instant,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        let mut writer = wait_for_io(deadline, cancellation, self.writer.lock()).await?;
        if !self.is_alive() {
            bail!("LSP server `{}` is not running", self.id);
        }
        let mut write = FrameWrite {
            server: self,
            completed: false,
        };
        wait_for_io(deadline, cancellation, write_message(&mut *writer, &value)).await??;
        write.completed = true;
        Ok(())
    }

    fn fail_pending(&self, reason: &str) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(ResponseError {
                code: None,
                message: reason.to_owned(),
            }));
        }
    }

    fn push_stderr(&self, text: &str) {
        let mut stderr = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = text.trim_end();
        if text.is_empty() {
            return;
        }
        if !stderr.is_empty() {
            stderr.push('\n');
        }
        stderr.push_str(text);
        if stderr.len() > MAX_STDERR_BYTES {
            let mut cut = stderr.len() - MAX_STDERR_BYTES;
            while cut < stderr.len() && !stderr.is_char_boundary(cut) {
                cut += 1;
            }
            stderr.drain(..cut);
        }
    }

    fn stderr_hint(&self) -> String {
        let stderr = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stderr = stderr.trim();
        if stderr.is_empty() {
            String::new()
        } else {
            let mut end = stderr.len().min(1_000);
            while end > 0 && !stderr.is_char_boundary(end) {
                end -= 1;
            }
            format!("; server stderr: {}", &stderr[..end])
        }
    }

    async fn handle_message(self: &Arc<Self>, message: Value) {
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match (id, method) {
            (Some(id), Some(method)) => {
                let response = self.server_request_response(&method, &id, message.get("params"));
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    if let Err(error) = server
                        .send_value(response, Instant::now() + CONTROL_WRITE_TIMEOUT, None)
                        .await
                    {
                        server.push_stderr(&format!("could not answer `{method}`: {error:#}"));
                    }
                });
            }
            (Some(id), None) => {
                let Some(id) = id.as_i64() else {
                    return;
                };
                let Some(sender) = self
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id)
                else {
                    return;
                };
                let result = if let Some(error) = message.get("error") {
                    Err(ResponseError {
                        code: error.get("code").and_then(Value::as_i64),
                        message: error_message(error),
                    })
                } else {
                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = sender.send(result);
            }
            (None, Some(method)) => self.handle_notification(&method, message.get("params")),
            (None, None) => {}
        }
    }

    fn server_request_response(&self, method: &str, id: &Value, params: Option<&Value>) -> Value {
        match method {
            "client/registerCapability"
            | "client/unregisterCapability"
            | "window/workDoneProgress/create"
            | "window/showMessageRequest"
            | "workspace/diagnostic/refresh" => response_result(id.clone(), Value::Null),
            "workspace/configuration" => {
                let values = params
                    .and_then(|params| params.get("items"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                let section =
                                    item.get("section").and_then(Value::as_str).unwrap_or("");
                                self.setting(section)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                response_result(id.clone(), Value::Array(values))
            }
            "workspace/applyEdit" => response_result(
                id.clone(),
                json!({"applied": false, "failureReason": "Vanora does not apply workspace edits"}),
            ),
            _ => response_error(
                id.clone(),
                -32601,
                &format!("unsupported request `{method}`"),
            ),
        }
    }

    fn setting(&self, section: &str) -> Value {
        let Some(settings) = &self.config.settings else {
            return Value::Null;
        };
        if section.is_empty() {
            return settings.clone();
        }
        let mut current = settings;
        for part in section.split('.') {
            let Some(next) = current.get(part) else {
                return Value::Null;
            };
            current = next;
        }
        current.clone()
    }

    fn handle_notification(&self, method: &str, params: Option<&Value>) {
        match method {
            "textDocument/publishDiagnostics" => {
                let Some(params) = params else {
                    return;
                };
                let Ok(params) = serde_json::from_value::<PublishDiagnosticsParams>(params.clone())
                else {
                    return;
                };
                let uri = uri_to_path(&params.uri)
                    .and_then(|path| path_to_uri(&path))
                    .unwrap_or(params.uri);
                self.published
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        uri,
                        PublishedDiagnostics {
                            version: params.version,
                            items: params.diagnostics,
                            updated: Instant::now(),
                        },
                    );
            }
            "$/progress" => {
                let Some(params) = params else {
                    return;
                };
                let token = params
                    .get("token")
                    .map(|token| {
                        token
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| token.to_string())
                    })
                    .unwrap_or_default();
                let Some(value) = params.get("value") else {
                    return;
                };
                let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
                let mut progress = self
                    .progress
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match kind {
                    "begin" => {
                        let title = value
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let message = value
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let blocking = blocking_progress(&title, &message);
                        progress.entries.insert(
                            token,
                            ProgressEntry {
                                title,
                                message,
                                blocking,
                            },
                        );
                    }
                    "report" => {
                        let reported_message = value
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let entry =
                            progress
                                .entries
                                .entry(token)
                                .or_insert_with(|| ProgressEntry {
                                    title: String::new(),
                                    message: String::new(),
                                    blocking: false,
                                });
                        if let Some(message) = reported_message {
                            entry.message = message;
                        }
                        if blocking_progress(&entry.title, &entry.message) {
                            entry.blocking = true;
                        }
                    }
                    "end" => {
                        let removed = progress.entries.remove(&token);
                        if removed.is_some_and(|entry| entry.blocking) && !progress.is_blocking() {
                            progress.last_blocking_end = Some(Instant::now());
                        }
                    }
                    _ => return,
                }
                drop(progress);
                self.progress_notify.notify_waiters();
            }
            "window/showMessage" => {
                let message = params
                    .and_then(|params| params.get("message"))
                    .and_then(Value::as_str);
                if let Some(message) = message {
                    self.push_stderr(message);
                }
            }
            _ => {}
        }
    }

    pub(crate) async fn ensure_document(
        &self,
        path: &Path,
        text: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<(String, i64)> {
        let uri = path_to_uri(path)?;
        let language_id = self.config.language_id_for(path);
        let deadline = Instant::now() + timeout;
        let mut documents =
            wait_for_io(deadline, Some(cancellation), self.documents.lock()).await?;
        match documents.get_mut(&uri) {
            Some(document) if document.text == text => Ok((uri, document.version)),
            Some(document) => {
                let version = document.version + 1;
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": uri, "version": version},
                        "contentChanges": [{"text": text}]
                    }),
                    deadline,
                    Some(cancellation),
                )
                .await
                .context("send textDocument/didChange")?;
                document.version = version;
                document.text = text.to_owned();
                Ok((uri, version))
            }
            None => {
                self.notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": language_id,
                            "version": 1,
                            "text": text
                        }
                    }),
                    deadline,
                    Some(cancellation),
                )
                .await
                .context("send textDocument/didOpen")?;
                documents.insert(
                    uri.clone(),
                    DocumentState {
                        version: 1,
                        text: text.to_owned(),
                    },
                );
                Ok((uri, 1))
            }
        }
    }

    /// Wait until progress notifications that describe indexing, loading, or
    /// analysis have finished. rust-analyzer returns empty navigation results
    /// while it is still indexing, so callers must not treat those as absent.
    pub(crate) async fn wait_until_ready(
        &self,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let grace = *self.first_ready_wait.get_or_init(Instant::now) + Duration::from_secs(1);
        loop {
            let notified = self.progress_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let ready_at = {
                let progress = self
                    .progress
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if progress.is_blocking() {
                    None
                } else {
                    // A server can end one progress token just before starting the next phase.
                    Some(match progress.last_blocking_end {
                        Some(end) => end + PROGRESS_QUIET,
                        None => grace.min(deadline),
                    })
                }
            };
            if ready_at.is_some_and(|when| when <= Instant::now()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "LSP server `{}` is still indexing after {} ms; retry the request{}",
                    self.id,
                    timeout.as_millis(),
                    self.stderr_hint()
                );
            }
            tokio::select! {
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                _ = notified => {}
                _ = tokio::time::sleep_until(ready_at.unwrap_or(deadline).min(deadline).into()) => {}
            }
        }
    }

    fn is_warming_up(&self) -> bool {
        let progress = self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (progress.last_blocking_end.is_none() || progress.is_blocking())
            && self.started_at.elapsed() < Duration::from_secs(15)
    }

    pub(crate) async fn diagnostics(
        &self,
        path: &Path,
        text: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Diagnostic>> {
        let (uri, version) = self
            .ensure_document(path, text, timeout, cancellation)
            .await?;
        if self.capabilities().pulls_diagnostics() {
            self.pull_diagnostics(&uri, timeout, cancellation).await
        } else {
            self.wait_for_published(&uri, version, timeout, cancellation)
                .await
        }
    }

    async fn pull_diagnostics(
        &self,
        uri: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Diagnostic>> {
        let previous = self
            .pulled
            .lock()
            .unwrap()
            .get(uri)
            .and_then(|report| report.result_id.clone());
        let mut params = json!({"textDocument": {"uri": uri}});
        if let Some(previous) = previous {
            params["previousResultId"] = Value::String(previous);
        }
        let report = self
            .request("textDocument/diagnostic", params, timeout, cancellation)
            .await?;
        let kind = report.get("kind").and_then(Value::as_str).unwrap_or("full");
        if kind == "unchanged" {
            return Ok(self
                .pulled
                .lock()
                .unwrap()
                .get(uri)
                .map(|report| report.items.clone())
                .unwrap_or_default());
        }
        let items: Vec<Diagnostic> = serde_json::from_value(
            report
                .get("items")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        )
        .context("parse LSP diagnostic report")?;
        let result_id = report
            .get("resultId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.pulled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                uri.to_owned(),
                PulledDiagnostics {
                    result_id,
                    items: items.clone(),
                },
            );
        Ok(items)
    }

    async fn wait_for_published(
        &self,
        uri: &str,
        minimum_version: i64,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Diagnostic>> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            if let Some(published) = self
                .published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(uri)
                .cloned()
            {
                let version_matches = published
                    .version
                    .map(|version| version >= minimum_version)
                    .unwrap_or(true);
                if version_matches && published.updated.elapsed() >= DIAGNOSTIC_QUIET {
                    return Ok(published.items);
                }
            }
            if Instant::now() >= deadline {
                bail!(
                    "LSP server `{}` did not publish diagnostics within {} ms{}",
                    self.id,
                    timeout.as_millis(),
                    self.stderr_hint()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.reader_task.lock()
            && let Some(task) = slot.take()
        {
            task.abort();
        }
        if let Ok(mut slot) = self.stderr_task.lock()
            && let Some(task) = slot.take()
        {
            task.abort();
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.take();
        }
        self.fail_pending("LSP server was stopped");
    }
}

pub(crate) struct WorkspaceLsp {
    root: PathBuf,
    /// Loaded once, when the session starts: the server a file maps to must
    /// not change under an approval, as it could if a later edit of the
    /// project's `.vanora/lsp.json` were read.
    config: LspConfig,
    servers: AsyncMutex<HashMap<String, RunningServer>>,
    /// Servers the user allowed for the rest of the session, each with the
    /// approval lifetime it was given under; a change of permissions cancels
    /// that lifetime and with it the grant.
    session_grants: Mutex<HashMap<String, CancellationToken>>,
}

struct RunningServer {
    handle: Arc<ServerHandle>,
    /// The approval lifetime the start was approved under, or `None` when it
    /// started without one (in a full-access session). A server is reused
    /// without asking only while that lifetime lasts.
    approved_under: Option<CancellationToken>,
}

impl WorkspaceLsp {
    pub(crate) fn new(root: &Path) -> Self {
        Self::with_config(root, LspConfig::load(root))
    }

    fn with_config(root: &Path, config: LspConfig) -> Self {
        Self {
            root: root.to_path_buf(),
            config,
            servers: AsyncMutex::new(HashMap::new()),
            session_grants: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.config.timeout()
    }

    pub(crate) async fn server_for(
        &self,
        path: &Path,
        timeout: Duration,
        cancellation: &CancellationToken,
        gate: &StartGate<'_>,
    ) -> Result<Arc<ServerHandle>> {
        let config = self.config.server_for(path).map_err(|error| {
            let notes = self.config.notes();
            if notes.is_empty() {
                error
            } else {
                anyhow::anyhow!("{error:#}; ignored LSP config: {}", notes.join("; "))
            }
        })?;
        // The lock is held across an approval prompt on purpose: a second
        // call for the same server waits for the answer instead of asking
        // again.
        let mut servers = self.servers.lock().await;
        if let Some(running) = servers.get_mut(&config.id)
            && running.handle.is_alive()
        {
            if self.may_reuse(running, &config.id, gate) {
                return Ok(Arc::clone(&running.handle));
            }
            // It started under other permissions, such as full access, and
            // keeps running code outside the confinement these impose.
            match gate.approve(config, &self.root, cancellation).await {
                Ok(approval) => {
                    self.record(&config.id, approval, gate);
                    running.approved_under = Some(gate.lifetime().clone());
                    return Ok(Arc::clone(&running.handle));
                }
                Err(error) => {
                    servers.remove(&config.id);
                    return Err(error);
                }
            }
        }
        servers.remove(&config.id);
        let approved_under = if gate.needs_approval() {
            if !self.granted(&config.id) {
                let approval = gate.approve(config, &self.root, cancellation).await?;
                self.record(&config.id, approval, gate);
            }
            Some(gate.lifetime().clone())
        } else {
            None
        };
        let handle = ServerHandle::spawn(config.clone(), &self.root, timeout, cancellation).await?;
        servers.insert(
            config.id.clone(),
            RunningServer {
                handle: Arc::clone(&handle),
                approved_under,
            },
        );
        Ok(handle)
    }

    fn may_reuse(&self, running: &RunningServer, id: &str, gate: &StartGate<'_>) -> bool {
        !gate.needs_approval()
            || running
                .approved_under
                .as_ref()
                .is_some_and(|lifetime| !lifetime.is_cancelled())
            || self.granted(id)
    }

    /// Whether the user allowed `id` for the rest of the session under the
    /// permissions still in force.
    fn granted(&self, id: &str) -> bool {
        self.session_grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .is_some_and(|lifetime| !lifetime.is_cancelled())
    }

    fn record(&self, id: &str, approval: StartApproval, gate: &StartGate<'_>) {
        if approval == StartApproval::Session {
            self.session_grants
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id.to_owned(), gate.lifetime().clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;

    fn server_config(root: &Path) -> LspServerConfig {
        LspConfig::load_from(root, None)
            .server_for(Path::new("a.rs"))
            .unwrap()
            .clone()
    }

    fn duplex() -> (DuplexStream, DuplexStream) {
        tokio::io::duplex(1 << 20)
    }

    async fn respond_initialize(
        writer: &mut tokio::io::WriteHalf<DuplexStream>,
        id: Value,
        capabilities: Value,
    ) {
        write_message(
            writer,
            &json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": capabilities}}),
        )
        .await
        .unwrap();
    }

    async fn connect(
        root: &Path,
        _capabilities: Value,
        behavior: impl FnOnce(
            tokio::io::ReadHalf<DuplexStream>,
            tokio::io::WriteHalf<DuplexStream>,
        ) -> tokio::task::JoinHandle<()>
        + Send
        + 'static,
    ) -> Arc<ServerHandle> {
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        let mock = behavior(server_read, server_write);
        let handle = ServerHandle::connect(
            server_config(root),
            root,
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .expect("connect");
        // The mock task exits when the client drops its half. Keep it detached.
        drop(mock);
        handle
    }

    fn initialize_loop(
        mut reader: tokio::io::ReadHalf<DuplexStream>,
        mut writer: tokio::io::WriteHalf<DuplexStream>,
        capabilities: Value,
        events: mpsc::UnboundedSender<String>,
        mut on_notification: impl FnMut(&str, &Value) + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut reader = BufReader::new(&mut reader);
            while let Ok(Some(message)) = read_message(&mut reader).await {
                if let Some(method) = message.get("method").and_then(Value::as_str) {
                    if let Some(id) = message.get("id").cloned() {
                        match method {
                            "initialize" => {
                                respond_initialize(&mut writer, id, capabilities.clone()).await;
                            }
                            "textDocument/definition" => {
                                write_message(
                                    &mut writer,
                                    &json!({"jsonrpc": "2.0", "id": id, "result": [
                                        {"uri": "file:///work/src/lib.rs", "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 7}}}
                                    ]}),
                                )
                                .await
                                .unwrap();
                            }
                            "textDocument/hover" => {
                                if events.send("hover".to_owned()).is_ok() {
                                    // Do not answer so timeout/cancel tests can act.
                                }
                            }
                            "textDocument/diagnostic" => {
                                let previous = message
                                    .get("params")
                                    .and_then(|params| params.get("previousResultId"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                if previous.as_deref() == Some("r1") {
                                    write_message(
                                        &mut writer,
                                        &json!({"jsonrpc": "2.0", "id": id, "result": {"kind": "unchanged", "resultId": "r1"}}),
                                    )
                                    .await
                                    .unwrap();
                                } else {
                                    write_message(
                                        &mut writer,
                                        &json!({"jsonrpc": "2.0", "id": id, "result": {
                                            "kind": "full",
                                            "resultId": "r1",
                                            "items": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "severity": 1, "message": "mismatched types"}]
                                        }}),
                                    )
                                    .await
                                    .unwrap();
                                }
                            }
                            "shutdown" => {
                                write_message(
                                    &mut writer,
                                    &json!({"jsonrpc": "2.0", "id": id, "result": null}),
                                )
                                .await
                                .unwrap();
                            }
                            _ => {
                                write_message(
                                    &mut writer,
                                    &response_error(id, -32601, "unsupported"),
                                )
                                .await
                                .unwrap();
                            }
                        }
                    } else {
                        on_notification(method, &message);
                        if method == "$/cancelRequest" {
                            let _ = events.send("cancel".to_owned());
                        }
                        let version = message
                            .get("params")
                            .and_then(|params| params.get("textDocument"))
                            .and_then(|document| document.get("version"))
                            .and_then(Value::as_i64);
                        if method == "textDocument/didChange" {
                            let _ = events.send(format!("didChange:{version:?}"));
                        }
                        if method == "textDocument/didOpen" {
                            let _ = events.send(format!("didOpen:{version:?}"));
                            let uri = message
                                .get("params")
                                .and_then(|params| params.get("textDocument"))
                                .and_then(|document| document.get("uri"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            write_message(
                                &mut writer,
                                &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
                                    "uri": uri,
                                    "version": version,
                                    "diagnostics": [{"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}, "severity": 2, "message": "unused variable"}]
                                }}),
                            )
                            .await
                            .unwrap();
                        }
                    }
                }
            }
        })
    }

    #[tokio::test]
    async fn negotiates_position_encoding() {
        let root = tempfile::tempdir().unwrap();
        let handle = connect(
            root.path(),
            json!({"positionEncoding": "utf-8"}),
            |reader, writer| {
                initialize_loop(
                    reader,
                    writer,
                    json!({"positionEncoding": "utf-8"}),
                    {
                        let (tx, _rx) = mpsc::unbounded_channel();
                        tx
                    },
                    |_, _| {},
                )
            },
        )
        .await;
        assert_eq!(handle.encoding(), PositionEncoding::Utf8);
        assert!(handle.is_alive());
    }

    #[tokio::test]
    async fn sends_full_document_sync_with_versions() {
        let root = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = connect(root.path(), json!({}), move |reader, writer| {
            initialize_loop(reader, writer, json!({}), tx, |method, message| {
                // Reuse the notification channel indirectly by forwarding in the helper.
                let _ = (method, message);
            })
        })
        .await;
        let path = root.path().join("a.rs");
        let cancellation = CancellationToken::new();
        let timeout = Duration::from_secs(2);
        handle
            .ensure_document(&path, "fn a() {}\n", timeout, &cancellation)
            .await
            .unwrap();
        handle
            .ensure_document(&path, "fn b() {}\n", timeout, &cancellation)
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, "didOpen:Some(1)");
        assert_eq!(second, "didChange:Some(2)");
        let documents = handle.documents.lock().await;
        assert_eq!(documents.len(), 1);
        assert_eq!(documents.values().next().unwrap().version, 2);
        drop(documents);
    }

    #[tokio::test]
    async fn pulls_full_and_reuses_unchanged_reports() {
        let root = tempfile::tempdir().unwrap();
        let handle = connect(
            root.path(),
            json!({"diagnosticProvider": {}}),
            |reader, writer| {
                initialize_loop(
                    reader,
                    writer,
                    json!({"diagnosticProvider": {}}),
                    {
                        let (tx, _rx) = mpsc::unbounded_channel();
                        tx
                    },
                    |_, _| {},
                )
            },
        )
        .await;
        let path = root.path().join("a.rs");
        let diagnostics = handle
            .diagnostics(
                &path,
                "fn a() {}\n",
                Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "mismatched types");
        let diagnostics = handle
            .diagnostics(
                &path,
                "fn a() {}\n",
                Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(diagnostics.len(), 1);
    }

    #[tokio::test]
    async fn waits_for_published_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let handle = connect(root.path(), json!({}), |reader, writer| {
            initialize_loop(
                reader,
                writer,
                json!({}),
                {
                    let (tx, _rx) = mpsc::unbounded_channel();
                    tx
                },
                |_, _| {},
            )
        })
        .await;
        let path = root.path().join("a.rs");
        let diagnostics = handle
            .diagnostics(
                &path,
                "fn a() {}\n",
                Duration::from_secs(2),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "unused variable");
    }

    #[tokio::test]
    async fn reports_timeouts() {
        let root = tempfile::tempdir().unwrap();
        let handle = connect(root.path(), json!({}), |reader, writer| {
            initialize_loop(
                reader,
                writer,
                json!({}),
                {
                    let (tx, _rx) = mpsc::unbounded_channel();
                    tx
                },
                |_, _| {},
            )
        })
        .await;
        let error = handle
            .request(
                "textDocument/hover",
                json!({}),
                Duration::from_millis(100),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error:#}");
    }

    #[tokio::test]
    async fn times_out_while_writing_to_a_stalled_server() {
        let root = tempfile::tempdir().unwrap();
        let (writer, _reader) = tokio::io::duplex(32);
        let handle = ServerHandle::new(
            server_config(root.path()),
            root.path().to_path_buf(),
            Box::new(writer),
            None,
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            handle.request(
                "textDocument/hover",
                json!({"text": "x".repeat(1024)}),
                Duration::from_millis(20),
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("the request must time out even when the writer stalls");
        assert!(format!("{:#}", result.unwrap_err()).contains("timed out"));
        assert!(!handle.is_alive());
        assert!(handle.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dropping_a_partial_write_retires_the_connection() {
        use tokio::io::AsyncReadExt;

        let root = tempfile::tempdir().unwrap();
        let (writer, mut reader) = tokio::io::duplex(32);
        let handle = Arc::new(ServerHandle::new(
            server_config(root.path()),
            root.path().to_path_buf(),
            Box::new(writer),
            None,
        ));
        let task = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move {
                handle
                    .request(
                        "textDocument/hover",
                        json!({"text": "x".repeat(1024)}),
                        Duration::from_secs(5),
                        &CancellationToken::new(),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), reader.read_u8())
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!handle.is_alive());
        assert!(handle.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_cancels_the_request() {
        let root = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = connect(root.path(), json!({}), move |reader, writer| {
            initialize_loop(reader, writer, json!({}), tx, |method, _| {
                assert_ne!(method, "textDocument/hover");
            })
        })
        .await;
        // The shared loop records hover; cancellation must send $/cancelRequest
        // and return without waiting for a response.
        let cancellation = CancellationToken::new();
        let token = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        });
        let error = handle
            .request(
                "textDocument/hover",
                json!({}),
                Duration::from_secs(5),
                &cancellation,
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Operation aborted");
        let mut saw_cancel = false;
        for _ in 0..10 {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Some(event)) if event == "cancel" => {
                    saw_cancel = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_cancel, "the client did not send $/cancelRequest");
    }

    #[tokio::test]
    async fn retries_content_modified_only_on_read_queries_and_within_the_deadline() {
        let root = tempfile::tempdir().unwrap();
        let (events, mut requests) = mpsc::unbounded_channel();
        let handle = connect(root.path(), json!({}), move |reader, mut writer| {
            tokio::spawn(async move {
                let mut reader = BufReader::new(reader);
                let mut definition_count = 0;
                while let Some(message) = read_message(&mut reader).await.unwrap() {
                    let Some(id) = message.get("id").cloned() else {
                        continue;
                    };
                    let method = message["method"].as_str().unwrap();
                    if method == "initialize" {
                        respond_initialize(&mut writer, id, json!({})).await;
                        continue;
                    }
                    events.send(method.to_owned()).unwrap();
                    let response = match method {
                        "textDocument/definition" => {
                            definition_count += 1;
                            if definition_count == 1 {
                                response_error(id, CONTENT_MODIFIED, "workspace changed")
                            } else {
                                response_result(id, json!([{"uri": "file:///a.rs"}]))
                            }
                        }
                        "textDocument/hover" => response_error(id, -32601, "unsupported"),
                        _ => response_error(id, CONTENT_MODIFIED, "workspace changed"),
                    };
                    write_message(&mut writer, &response).await.unwrap();
                }
            })
        })
        .await;
        let token = CancellationToken::new();
        let timeout = Duration::from_secs(2);
        let value = handle
            .request("textDocument/definition", json!({}), timeout, &token)
            .await
            .unwrap();
        assert_eq!(value[0]["uri"], "file:///a.rs");

        for (method, budget, expected) in [
            ("textDocument/rename", timeout, "workspace changed"),
            ("textDocument/hover", timeout, "unsupported"),
            (
                "textDocument/diagnostic",
                Duration::from_millis(100),
                "workspace changed",
            ),
        ] {
            let error = handle
                .request(method, json!({}), budget, &token)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        let mut observed = Vec::new();
        while let Ok(method) = requests.try_recv() {
            observed.push(method);
        }
        assert_eq!(
            observed,
            [
                "textDocument/definition",
                "textDocument/definition",
                "textDocument/rename",
                "textDocument/hover",
                "textDocument/diagnostic"
            ]
        );
    }

    #[tokio::test]
    async fn does_not_report_ready_between_workspace_loading_and_checking() {
        let root = tempfile::tempdir().unwrap();
        let handle = ServerHandle::new(
            server_config(root.path()),
            root.path().to_owned(),
            Box::new(tokio::io::sink()),
            None,
        );
        let progress = |token: &str, value: Value| {
            handle.handle_notification(
                "$/progress",
                Some(&json!({ "token": token, "value": value })),
            );
        };
        progress("fetch", json!({"kind": "begin", "title": "Fetching"}));
        assert!(handle.progress.lock().unwrap().is_blocking());
        progress("fetch", json!({"kind": "end"}));
        let token = CancellationToken::new();
        let ready = handle.wait_until_ready(Duration::from_secs(2), &token);
        tokio::pin!(ready);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut ready)
                .await
                .is_err()
        );
        progress("check", json!({"kind": "begin", "title": "cargo check"}));
        assert!(
            tokio::time::timeout(PROGRESS_QUIET, &mut ready)
                .await
                .is_err()
        );
        progress("check", json!({"kind": "end"}));
        ready.await.unwrap();
    }

    #[tokio::test]
    async fn waits_for_indexing_progress() {
        let root = tempfile::tempdir().unwrap();
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        let (begun, begun_rx) = oneshot::channel();
        let (finish, finish_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut writer = server_write;
            let Some(message) = read_message(&mut reader).await.unwrap() else {
                return;
            };
            let id = message.get("id").cloned().unwrap();
            respond_initialize(&mut writer, id, json!({})).await;
            write_message(
                &mut writer,
                &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "index", "value": {"kind": "begin", "title": "Indexing"}}}),
            )
            .await
            .unwrap();
            let _ = begun.send(());
            let _ = finish_rx.await;
            write_message(
                &mut writer,
                &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "index", "value": {"kind": "end", "title": "Indexing"}}}),
            )
            .await
            .unwrap();
        });
        let handle = ServerHandle::connect(
            server_config(root.path()),
            root.path(),
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        begun_rx.await.unwrap();
        for _ in 0..100 {
            if handle.progress.lock().unwrap().is_blocking() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(handle.progress.lock().unwrap().is_blocking());
        let error = handle
            .wait_until_ready(Duration::from_millis(100), &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("still indexing"), "{error:#}");
        finish.send(()).unwrap();
        let started = Instant::now();
        handle
            .wait_until_ready(Duration::from_secs(2), &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn answers_server_requests() {
        let root = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut writer = server_write;
            let Some(message) = read_message(&mut reader).await.unwrap() else {
                return;
            };
            let id = message.get("id").cloned().unwrap();
            respond_initialize(&mut writer, id, json!({})).await;
            write_message(
                &mut writer,
                &json!({"jsonrpc": "2.0", "id": 900, "method": "window/workDoneProgress/create", "params": {"token": "x"}}),
            )
            .await
            .unwrap();
            while let Ok(Some(message)) = read_message(&mut reader).await {
                if message.get("method").is_none() {
                    let _ = tx.send(message.get("id").cloned().unwrap_or(Value::Null));
                }
            }
        });
        let handle = ServerHandle::connect(
            server_config(root.path()),
            root.path(),
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response, 900);
        drop(handle);
    }

    #[tokio::test]
    async fn concurrent_progress_tokens_stay_blocking_until_all_end() {
        let root = tempfile::tempdir().unwrap();
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut writer = server_write;
            let Some(message) = read_message(&mut reader).await.unwrap() else {
                return;
            };
            let id = message.get("id").cloned().unwrap();
            respond_initialize(&mut writer, id, json!({})).await;
            std::future::pending::<()>().await;
        });
        let handle = ServerHandle::connect(
            server_config(root.path()),
            root.path(),
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        handle.handle_notification(
            "$/progress",
            Some(&json!({"token": "t1", "value": {"kind": "begin", "title": "Indexing"}})),
        );
        handle.handle_notification(
            "$/progress",
            Some(&json!({"token": "t2", "value": {"kind": "begin", "title": "Workspace"}})),
        );
        handle.handle_notification(
            "$/progress",
            Some(&json!({"token": "t2", "value": {"kind": "report", "message": "Loading crates"}})),
        );
        handle.handle_notification(
            "$/progress",
            Some(&json!({"token": "t1", "value": {"kind": "end"}})),
        );
        assert!(
            handle.progress.lock().unwrap().is_blocking(),
            "t2 must keep server blocking after t1 ends"
        );
        assert!(
            handle.is_warming_up(),
            "the server must remain busy while t2 is still active"
        );

        handle.handle_notification(
            "$/progress",
            Some(&json!({"token": "t2", "value": {"kind": "end"}})),
        );
        assert!(!handle.progress.lock().unwrap().is_blocking());
        assert!(!handle.is_warming_up());
        drop(handle);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_reader_tolerates_non_utf8_bytes_without_closing_pipe() {
        let root = tempfile::tempdir().unwrap();
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_read);
            let mut writer = server_write;
            let Some(message) = read_message(&mut reader).await.unwrap() else {
                return;
            };
            let id = message.get("id").cloned().unwrap();
            respond_initialize(&mut writer, id, json!({})).await;
            std::future::pending::<()>().await;
        });
        let handle = ServerHandle::connect(
            server_config(root.path()),
            root.path(),
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf 'bad \\377\\376\\nstill alive\\n' >&2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        handle.start_stderr(stderr);
        let status = child.wait().await.unwrap();
        assert!(status.success(), "child should not die from SIGPIPE");
        let stderr_task = handle.stderr_task.lock().unwrap().take();
        if let Some(task) = stderr_task {
            task.await.unwrap();
        }
        let captured = handle.stderr.lock().unwrap().clone();
        assert!(
            captured.contains("still alive"),
            "stderr should keep draining after invalid UTF-8 bytes: {captured:?}"
        );
        drop(handle);
    }

    #[tokio::test]
    async fn publish_diagnostics_normalizes_percent_encoding_for_lookup() {
        let root = tempfile::tempdir().unwrap();
        let (client, server) = duplex();
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_read);
            let mut writer = server_write;
            let Some(message) = read_message(&mut reader).await.unwrap() else {
                return;
            };
            let id = message.get("id").cloned().unwrap();
            respond_initialize(&mut writer, id, json!({})).await;
            std::future::pending::<()>().await;
        });
        let handle = ServerHandle::connect(
            server_config(root.path()),
            root.path(),
            Box::new(client_write),
            Box::new(client_read),
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        let file = root.path().join("my file.rs");
        let canonical_uri = path_to_uri(&file).unwrap();
        // Server emits lowercase hex percent-encoding (`%20` -> still `%20`, or `%23` -> `%23` vs `%23` / unencoded).
        let unnormalized_uri = format!(
            "file://{}/my%20file%2ers",
            root.path().to_str().unwrap().trim_end_matches('/')
        );
        handle.handle_notification(
            "textDocument/publishDiagnostics",
            Some(&json!({
                "uri": unnormalized_uri,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "message": "unused variable"
                }]
            })),
        );
        let stored = handle.published.lock().unwrap();
        assert!(
            stored.contains_key(&canonical_uri),
            "published diagnostics must be keyed under normalized URI {canonical_uri}; keys: {:?}",
            stored.keys().collect::<Vec<_>>()
        );
        drop(stored);
        drop(handle);
    }
}
