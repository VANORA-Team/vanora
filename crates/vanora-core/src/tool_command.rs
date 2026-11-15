//! Process execution boundary used by the built-in shell and process tools.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, Notify, mpsc},
    time::{Instant, timeout, timeout_at},
};

use crate::tool_fs::ToolPath;

const MAX_SESSION_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_ACTIVE_SESSIONS: usize = 32;

/// Boxed future used to keep ToolCommandExecutor object-safe.
pub type ToolCommandFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// One shell command and the executor-local working directory it should use.
#[derive(Clone, Debug)]
pub struct ToolCommandRequest {
    /// Shell command text.
    pub command: String,
    /// Working directory in the selected executor's path namespace.
    pub working_directory: ToolPath,
    /// Maximum time allowed for the one-shot command.
    pub timeout: Duration,
}

/// Captured process output and its exit code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// None means the process ended without a normal exit code.
    pub exit_code: Option<i32>,
}

/// Information returned when a persistent command session is started.
#[derive(Clone, Debug)]
pub struct ToolCommandSessionStart {
    pub command: String,
    pub working_directory: ToolPath,
    /// Wait briefly after spawning before returning the first output snapshot.
    pub initial_wait: Duration,
}

/// Status of a persistent command session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolCommandSessionStatus {
    Running,
    Exited { exit_code: Option<i32> },
}

/// Output collected since the previous session read, plus its current status.
#[derive(Clone, Debug)]
pub struct ToolCommandSessionSnapshot {
    pub id: String,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated_bytes: usize,
    pub stderr_truncated_bytes: usize,
    pub status: ToolCommandSessionStatus,
}

/// Process execution backend used by the built-in shell and process tools.
pub trait ToolCommandExecutor: Send + Sync {
    /// Resolve a local working directory into this executor's path namespace.
    fn working_directory<'a>(&'a self, local_path: &'a Path) -> ToolCommandFuture<'a, ToolPath> {
        Box::pin(async move { Ok(ToolPath::new(local_path.to_string_lossy().into_owned())) })
    }

    /// Execute one shell command and capture its standard output streams.
    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput>;

    /// Start a process that remains available for later reads and stdin writes.
    fn start_session<'a>(
        &'a self,
        _request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }

    /// Read output produced since the previous read, waiting at most `wait`.
    fn read_session<'a>(
        &'a self,
        _id: &'a str,
        _wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }

    /// Write bytes to the process's standard input.
    fn write_session<'a>(
        &'a self,
        _id: &'a str,
        _input: Vec<u8>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }

    /// Terminate a running process session.
    fn terminate_session<'a>(
        &'a self,
        _id: &'a str,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }
}

/// Local shell executor used by the CLI and as the default for headless
/// sessions.
#[derive(Default)]
pub struct LocalToolCommandExecutor {
    sessions: Mutex<HashMap<String, Arc<LocalCommandSession>>>,
    next_session_id: AtomicU64,
}

impl ToolCommandExecutor for LocalToolCommandExecutor {
    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        Box::pin(async move {
            let mut command = shell_command(&request.command);
            command
                .current_dir(local_path(&request.working_directory))
                .kill_on_drop(true);
            let output = timeout(request.timeout, command.output())
                .await
                .with_context(|| {
                    format!(
                        "shell command exceeded the {} second timeout",
                        request.timeout.as_secs()
                    )
                })?
                .context("start shell command")?;
            Ok(ToolCommandOutput {
                stdout: output.stdout,
                stderr: output.stderr,
                exit_code: output.status.code(),
            })
        })
    }

    fn start_session<'a>(
        &'a self,
        request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, session| match session.state.try_lock() {
                Ok(state) => {
                    state.exit_code.is_none()
                        || state.has_buffered_output()
                        || state.readers_remaining > 0
                }
                Err(_) => true,
            });
            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                bail!("at most {MAX_ACTIVE_SESSIONS} command sessions can be retained at once");
            }

            let id = format!(
                "cmd-{}-{}",
                std::process::id(),
                self.next_session_id.fetch_add(1, Ordering::Relaxed)
            );
            let mut command = shell_command(&request.command);
            command
                .current_dir(local_path(&request.working_directory))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let mut child = command.spawn().context("start persistent command")?;
            let stdin = child
                .stdin
                .take()
                .context("capture persistent command standard input")?;
            let stdout = child
                .stdout
                .take()
                .context("capture persistent command standard output")?;
            let stderr = child
                .stderr
                .take()
                .context("capture persistent command standard error")?;
            let (terminate, terminate_rx) = mpsc::unbounded_channel();
            let session = Arc::new(LocalCommandSession::new(stdin, terminate));
            sessions.insert(id.clone(), Arc::clone(&session));
            drop(sessions);

            spawn_reader(stdout, Arc::clone(&session), OutputStream::Stdout);
            spawn_reader(stderr, Arc::clone(&session), OutputStream::Stderr);
            spawn_child_waiter(child, Arc::clone(&session), terminate_rx);

            wait_for_session_output(&session, request.initial_wait).await;
            Ok(snapshot(&id, &session).await)
        })
    }

    fn read_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            wait_for_session_output(&session, wait).await;
            Ok(snapshot(id, &session).await)
        })
    }

    fn write_session<'a>(
        &'a self,
        id: &'a str,
        input: Vec<u8>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            {
                let mut stdin = session.stdin.lock().await;
                let stdin = stdin
                    .as_mut()
                    .context("command session standard input is closed")?;
                stdin
                    .write_all(&input)
                    .await
                    .context("write to command session standard input")?;
                stdin.flush().await.context("flush command session input")?;
            }
            Ok(snapshot(id, &session).await)
        })
    }

    fn terminate_session<'a>(
        &'a self,
        id: &'a str,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            let already_exited = session.state.lock().await.exit_code.is_some();
            if !already_exited {
                let _ = session.terminate.send(());
                wait_for_session_exit(&session, Duration::from_secs(1)).await;
            }
            Ok(snapshot(id, &session).await)
        })
    }
}

impl LocalToolCommandExecutor {
    async fn get_session(&self, id: &str) -> Result<Arc<LocalCommandSession>> {
        self.sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .with_context(|| format!("unknown or expired command session {id:?}"))
    }
}

impl Drop for LocalToolCommandExecutor {
    fn drop(&mut self) {
        for session in self.sessions.get_mut().values() {
            let _ = session.terminate.send(());
        }
    }
}

struct LocalCommandSession {
    stdin: Mutex<Option<ChildStdin>>,
    state: Mutex<LocalCommandSessionState>,
    notify: Notify,
    terminate: mpsc::UnboundedSender<()>,
}

struct LocalCommandSessionState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated_bytes: usize,
    stderr_truncated_bytes: usize,
    readers_remaining: usize,
    exit_code: Option<Option<i32>>,
}

impl LocalCommandSessionState {
    fn has_buffered_output(&self) -> bool {
        !self.stdout.is_empty() || !self.stderr.is_empty()
    }
}

impl LocalCommandSession {
    fn new(stdin: ChildStdin, terminate: mpsc::UnboundedSender<()>) -> Self {
        Self {
            stdin: Mutex::new(Some(stdin)),
            state: Mutex::new(LocalCommandSessionState {
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated_bytes: 0,
                stderr_truncated_bytes: 0,
                readers_remaining: 2,
                exit_code: None,
            }),
            notify: Notify::new(),
            terminate,
        }
    }
}

#[derive(Clone, Copy)]
enum OutputStream {
    Stdout,
    Stderr,
}

fn spawn_reader<R>(mut reader: R, session: Arc<LocalCommandSession>, stream: OutputStream)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buffer = [0_u8; 8192];
        loop {
            let read = match reader.read(&mut buffer).await {
                Ok(read) => read,
                Err(_) => break,
            };
            if read == 0 {
                break;
            }
            let mut state = session.state.lock().await;
            match stream {
                OutputStream::Stdout => append_tail(
                    &mut state.stdout,
                    &mut state.stdout_truncated_bytes,
                    &buffer[..read],
                ),
                OutputStream::Stderr => append_tail(
                    &mut state.stderr,
                    &mut state.stderr_truncated_bytes,
                    &buffer[..read],
                ),
            }
            drop(state);
            session.notify.notify_waiters();
        }
        let mut state = session.state.lock().await;
        state.readers_remaining = state.readers_remaining.saturating_sub(1);
        drop(state);
        session.notify.notify_waiters();
    });
}

fn spawn_child_waiter(
    mut child: Child,
    session: Arc<LocalCommandSession>,
    mut terminate_rx: mpsc::UnboundedReceiver<()>,
) {
    tokio::spawn(async move {
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                signal = terminate_rx.recv() => {
                    if signal.is_some() {
                        let _ = child.start_kill();
                    }
                }
            }
        };
        let mut state = session.state.lock().await;
        state.exit_code = Some(status.ok().and_then(|status| status.code()));
        drop(state);
        session.notify.notify_waiters();
    });
}

async fn wait_for_session_output(session: &LocalCommandSession, wait: Duration) {
    if wait.is_zero() {
        return;
    }
    let notified = session.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    {
        let state = session.state.lock().await;
        if state.has_buffered_output()
            || (state.exit_code.is_some() && state.readers_remaining == 0)
        {
            return;
        }
    }
    let _ = timeout(wait, notified).await;
}

async fn wait_for_session_exit(session: &LocalCommandSession, wait: Duration) {
    let deadline = Instant::now() + wait;
    loop {
        let notified = session.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if session.state.lock().await.exit_code.is_some() {
            return;
        }
        if timeout_at(deadline, notified).await.is_err() {
            return;
        }
    }
}

async fn snapshot(id: &str, session: &LocalCommandSession) -> ToolCommandSessionSnapshot {
    let mut state = session.state.lock().await;
    let status = state
        .exit_code
        .map_or(ToolCommandSessionStatus::Running, |exit_code| {
            ToolCommandSessionStatus::Exited { exit_code }
        });
    ToolCommandSessionSnapshot {
        id: id.to_owned(),
        stdout: std::mem::take(&mut state.stdout),
        stderr: std::mem::take(&mut state.stderr),
        stdout_truncated_bytes: std::mem::take(&mut state.stdout_truncated_bytes),
        stderr_truncated_bytes: std::mem::take(&mut state.stderr_truncated_bytes),
        status,
    }
}

fn append_tail(target: &mut Vec<u8>, truncated: &mut usize, bytes: &[u8]) {
    let overflow = target
        .len()
        .saturating_add(bytes.len())
        .saturating_sub(MAX_SESSION_OUTPUT_BYTES);
    if overflow > 0 {
        let remove_from_target = overflow.min(target.len());
        target.drain(..remove_from_target);
        *truncated = truncated.saturating_add(overflow);
    }
    target.extend_from_slice(&bytes[bytes.len().saturating_sub(MAX_SESSION_OUTPUT_BYTES)..]);
}

fn local_path(path: &ToolPath) -> PathBuf {
    PathBuf::from(path.as_str())
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("bash");
    process.arg("-lc").arg(command);
    process
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("powershell");
    process.arg("-NoProfile").arg("-Command").arg(command);
    process
}
