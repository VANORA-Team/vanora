//! Execution and lifecycle management for shell commands.

#[cfg(windows)]
mod windows_job;

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io::{Read as StdRead, Write as StdWrite},
    path::{Path, PathBuf},
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use portable_pty::{MasterPty, PtySize, native_pty_system};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, Notify, mpsc},
    time::{Instant, sleep_until, timeout, timeout_at},
};

use crate::runtime::{
    BackgroundInput, CancellationToken,
    queue::BackgroundInputSender,
    subagent_workspace::REDIRECTING_GIT_VARIABLES,
    tool_fs::ToolPath,
    tool_shell::{ToolShell, tool_shell},
};

#[cfg(windows)]
use windows_job::CommandJob;

/// What ends a command's processes on Windows; Unix uses the process group,
/// so no value exists there.
#[cfg(not(windows))]
#[derive(Debug)]
enum CommandJob {}

#[cfg(not(windows))]
impl CommandJob {
    fn terminate(&self) -> bool {
        match *self {}
    }
}

const MAX_SESSION_OUTPUT_BYTES: usize = 512 * 1024;
/// Upper bound on in-memory stdout/stderr/combined capture for one-shot commands
/// so a runaway subprocess cannot exhaust host memory while we drain its pipes.
pub(super) const MAX_CAPTURED_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Reads a pty reader thread may queue before it waits for its session task.
/// The bound turns a stalled session into backpressure on the child instead of
/// unbounded buffering; at 8 KiB per read it still covers the retained output.
const PTY_READ_QUEUE_CHUNKS: usize = 64;
pub(super) const MAX_ACTIVE_SESSIONS: usize = 32;
/// When the session table is full, keep this many of the most recently used
/// exited sessions and evict older ones, so a model cannot wedge itself by
/// leaving drained-looking sessions behind.
pub(super) const MAX_PROTECTED_EXITED_SESSIONS: usize = 8;
const POST_EXIT_OUTPUT_IDLE: Duration = Duration::from_millis(100);
const PROCESS_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// A terminal's cursor position query. ConPTY sends it before the command
/// starts, because portable-pty lets the pseudoconsole inherit the cursor,
/// and starts the command only once the terminal answers.
const CURSOR_POSITION_QUERY: &[u8] = b"\x1b[6n";
/// The answer Vanora gives as the terminal: the top left corner.
const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";
/// Initial check delay when the caller supplied no estimate.
///
/// The estimate is mandatory, not optional: `expectedMs` says how long the
/// command is expected to run, so the session is woken to re-estimate while
/// the command is still going instead of waiting blindly. When a caller
/// names no estimate this floor stands in for one, and the completion
/// notification stays the report that ends the wait.
pub(crate) const DEFAULT_BACKGROUND_CHECK_IN_WAIT: Duration = Duration::from_secs(10 * 60);
/// How long a Windows pseudoconsole stays open after its command exits, so
/// it can pass on the command's last output before it closes.
#[cfg(windows)]
const PSEUDOCONSOLE_CLOSE_DELAY: Duration = Duration::from_millis(250);

/// Boxed future used to keep ToolCommandExecutor object-safe.
pub type ToolCommandFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Synchronous callback for output observed from a running command.
pub type ToolCommandOutputCallback<'a> = dyn FnMut(&[u8]) -> Result<()> + Send + 'a;

/// A sandbox decision attached to a single command by the tool gate.
#[derive(Clone, Debug, Default)]
pub enum SandboxPermissions {
    /// Use the session sandbox.
    #[default]
    UseDefault,
    /// An immutable grant that remains inside the sandbox.
    WithAdditionalPermissions(Arc<super::sandbox::resources::ScopedGrant>),
    /// Run outside the sandbox after an approval.
    RequireEscalated,
}

impl SandboxPermissions {
    pub(crate) fn is_escalated(&self) -> bool {
        match self {
            Self::UseDefault | Self::WithAdditionalPermissions(_) => false,
            Self::RequireEscalated => true,
        }
    }

    pub(crate) fn grant(&self) -> Option<Arc<super::sandbox::resources::ScopedGrant>> {
        match self {
            Self::WithAdditionalPermissions(grant) => Some(Arc::clone(grant)),
            Self::RequireEscalated | Self::UseDefault => None,
        }
    }

    pub(crate) fn require_unscoped(&self) -> Result<()> {
        if self.grant().is_some() {
            bail!("capability_unavailable: scoped permissions require the issuing sandbox");
        }
        Ok(())
    }
}

/// One shell command and the executor-local working directory it should use.
#[derive(Clone, Debug)]
pub struct ToolCommandRequest {
    /// Shell command text.
    pub command: String,
    /// Working directory in the selected executor's path namespace.
    pub working_directory: ToolPath,
    /// Optional maximum time allowed for the one-shot command.
    pub timeout: Option<Duration>,
    /// Whether this command must leave the session sandbox.
    pub sandbox_permissions: SandboxPermissions,
}

/// Captured process output and its exit code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// None means the process ended without a normal exit code.
    pub exit_code: Option<i32>,
    /// Whether a stream reached the capture limit, so that its rest is missing.
    pub truncated: bool,
}

impl ToolCommandOutput {
    /// Streams that were captured up to [`MAX_CAPTURED_OUTPUT_BYTES`].
    pub(super) fn captured(stdout: Vec<u8>, stderr: Vec<u8>, exit_code: Option<i32>) -> Self {
        let truncated = stdout.len().max(stderr.len()) >= MAX_CAPTURED_OUTPUT_BYTES;
        Self {
            stdout,
            stderr,
            exit_code,
            truncated,
        }
    }
}

/// Information returned when a persistent command session is started.
#[derive(Clone, Debug)]
pub struct ToolCommandSessionStart {
    pub command: String,
    pub working_directory: ToolPath,
    /// Wait briefly after spawning before returning the first output snapshot.
    pub initial_wait: Duration,
    /// Optional maximum runtime for the session. The process group is
    /// terminated when it expires, and later snapshots report `timed_out`.
    pub timeout: Option<Duration>,
    /// Allocate a pseudoterminal instead of separate stdout/stderr pipes.
    pub tty: bool,
    /// Whether this command must leave the session sandbox.
    pub sandbox_permissions: SandboxPermissions,
}

/// Settings supplied by the owner of a graphical test environment.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DesktopLaunch {
    CurrentSession {},
    X11 {
        display: String,
        xauthority: PathBuf,
        #[serde(
            rename = "accessibilityBus",
            default,
            deserialize_with = "local_accessibility_bus"
        )]
        accessibility_bus: Option<String>,
    },
}

fn local_accessibility_bus<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::{Deserialize, de::Error};

    let value = Option::<String>::deserialize(deserializer)?;
    if let Some(address) = &value {
        let local = address.starts_with("unix:path=/")
            || address
                .strip_prefix("unix:abstract=")
                .is_some_and(|name| !name.is_empty() && !name.starts_with(','));
        if !local || address.contains(';') || address.chars().any(char::is_control) {
            return Err(D::Error::custom(
                "accessibilityBus must be one local Unix socket address",
            ));
        }
    }
    Ok(value)
}

/// Status of a persistent command session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolCommandSessionStatus {
    Running,
    Exited { exit_code: Option<i32> },
}

/// A note that accompanies the first report of a command's failure.
///
/// The shell tool, later reads of a running command and its completion
/// notification can all report the same exit. They share the note, so the
/// model reads it once.
#[derive(Clone, Debug, Default)]
pub(crate) struct FailureNote(Arc<StdMutex<Option<String>>>);

impl FailureNote {
    pub(crate) fn new(note: Option<String>) -> Self {
        Self(Arc::new(StdMutex::new(note)))
    }

    /// The note, if this exit is a failure of the command itself and no
    /// earlier report carried it. A timeout ends a command from outside.
    pub(crate) fn take_for_exit(&self, exit_code: Option<i32>, timed_out: bool) -> Option<String> {
        if timed_out || exit_code.is_none_or(|code| code == 0) {
            return None;
        }
        self.take()
    }

    pub(crate) fn take(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// Sends a terminal process result to the conversation that started it.
pub struct ToolCommandCompletion {
    pub(crate) target: BackgroundInputSender,
    pub(crate) failure_note: FailureNote,
    /// Delay from the handoff to the initial background check.
    pub(crate) expected_wait: Option<Duration>,
}

impl ToolCommandCompletion {
    /// Use the retained output on exit without draining the command session.
    pub(crate) fn watch(
        self,
        id: String,
        tracker: BackgroundProcessTracker,
        exit: impl Future<Output = (Option<i32>, bool)> + Send + 'static,
    ) -> bool {
        let Self {
            target,
            failure_note,
            expected_wait,
        } = self;
        let watched_tracker = tracker.clone();
        let watched_id = id.clone();
        let notification_id = id.clone();
        let notification_tracker = tracker.clone();
        // The estimate is the caller's judgment of the command's duration;
        // the default floor stands in when none was named. Both decide when
        // the mid-run check-in wakes the session to re-estimate.
        let first_wait = expected_wait.unwrap_or(DEFAULT_BACKGROUND_CHECK_IN_WAIT);
        let check = crate::runtime::queue::ProcessCheck {
            expected_ms: first_wait.as_millis() as u64,
            started_at_ms: tracker.started_at_ms(&id),
            progress: {
                let tracker = tracker.clone();
                let id = id.clone();
                Box::new(move || tracker.retained_output(&id))
            },
        };
        let watched = target.watch_process(
            id.clone(),
            first_wait,
            check,
            move || watched_tracker.is_running(&watched_id),
            async move {
                let (exit_code, timed_out) = exit.await;
                let (output, output_truncated) =
                    notification_tracker.retained_output(&notification_id);
                move || BackgroundInput::ProcessCompleted {
                    session_id: notification_id,
                    exit_code,
                    timed_out,
                    output,
                    output_truncated,
                    sandbox_note: failure_note.take_for_exit(exit_code, timed_out),
                }
            },
        );
        if watched {
            tracker.mark_completion_watched(&id);
        }
        watched
    }
}

/// Output collected since the previous session read, plus its current status.
#[derive(Clone, Debug)]
pub struct ToolCommandSessionSnapshot {
    pub id: String,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Output in the order the executor observed it across stdout and stderr.
    /// Executors that cannot retain a combined order may leave this unavailable.
    pub combined_output: Option<Vec<u8>>,
    /// `combined_output` decoded as UTF-8 while retaining an incomplete trailing
    /// sequence for the session's next read. Executors that decode incrementally
    /// should populate this instead of making callers decode each snapshot alone.
    pub combined_output_text: Option<String>,
    pub stdout_truncated_bytes: usize,
    pub stderr_truncated_bytes: usize,
    pub status: ToolCommandSessionStatus,
    /// Whether the session was terminated because it reached its timeout.
    pub timed_out: bool,
}

/// What an executor actually enforces for the commands it runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandConfinement {
    /// Commands run with the user's own access.
    Unconfined,
    /// Commands run inside the OS sandbox in this mode.
    Sandbox(crate::runtime::SandboxMode),
}

impl CommandConfinement {
    /// Whether commands really run inside the OS sandbox.
    pub fn is_sandboxed(self) -> bool {
        matches!(self, Self::Sandbox(_))
    }

    /// The mode the sandbox enforces, when there is one.
    pub fn sandbox_mode(self) -> Option<crate::runtime::SandboxMode> {
        match self {
            Self::Unconfined => None,
            Self::Sandbox(mode) => Some(mode),
        }
    }
}

/// Runs shell commands and controls their sessions.
pub trait ToolCommandExecutor: Send + Sync {
    /// Only the native executor can bind approvals to an effective host policy.
    fn sandbox_authority(&self) -> Option<Arc<super::sandbox::resources::SandboxAuthority>> {
        None
    }

    /// What this executor actually enforces for the commands it runs.
    ///
    /// The session trusts this report instead of a hand-written flag, so an
    /// executor that runs with the user's access must say so.
    fn confinement(&self) -> CommandConfinement {
        CommandConfinement::Unconfined
    }

    /// The network access a confined command has without a grant of its own,
    /// or `None` when this executor does not know it.
    fn sandbox_network(&self) -> Option<agent_sandbox::NetworkMode> {
        self.sandbox_authority()
            .map(|authority| authority.command_network())
    }

    /// Enable or disable stripping sensitive host environment variables from
    /// spawned subprocesses during multi-user collaboration.
    fn set_strip_sensitive_env(&self, _strip: bool) {}

    /// Set the environment variables every command of this session starts
    /// with, after sensitive host variables are stripped. The names were
    /// approved with the session's Project; the backend's own allowlist still
    /// bounds what reaches a confined command.
    fn set_project_environment(&self, _variables: Vec<(String, String)>) {}

    /// Why this executor refuses shell commands rather than running them unconfined.
    fn sandbox_refusal(&self) -> Option<&str> {
        None
    }

    /// User-facing diagnostic for a sandbox that could not start, or that lets
    /// commands do less than the session's mode. The first call returns the
    /// diagnostic and later calls return `None`, so the frontend reports the
    /// details once per executor.
    fn take_sandbox_notice(&self) -> Option<String> {
        None
    }

    /// Whether this executor stands in for an OS sandbox that could not
    /// start and may be replaced now: it runs no command session that the
    /// replacement would end. The session tries the sandbox again before each
    /// prompt, so a sandbox installed or repaired meanwhile takes over
    /// without a new session.
    fn awaits_sandbox(&self) -> bool {
        false
    }

    /// Construct an executor whose process sessions are isolated from the
    /// parent agent and whose commands use `local_root` as their working root.
    /// `git_checkout` is the Git repository Vanora made for the subagent,
    /// which contains `local_root`; an executor whose commands run as another
    /// user may let Git trust it. Custom executors must opt in explicitly;
    /// otherwise subagent execution fails closed.
    fn isolated_for(
        &self,
        _local_root: &Path,
        _git_checkout: &Path,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        Err(anyhow::anyhow!(
            "command executor does not support isolated subagent workspaces"
        ))
    }

    /// Give a workflow step its own process sessions in an authorized directory.
    fn for_workflow_step(
        &self,
        _root: &Path,
        _mode: crate::runtime::SandboxMode,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        anyhow::bail!("command executor does not support workflow working directories")
    }

    /// Resolve a local working directory into this executor's path namespace.
    fn working_directory<'a>(&'a self, local_path: &'a Path) -> ToolCommandFuture<'a, ToolPath> {
        Box::pin(async move { Ok(ToolPath::new(local_path.to_string_lossy().into_owned())) })
    }

    /// Execute one shell command and capture its standard output streams.
    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput>;

    /// Execute one shell command into a single stream. Executors that can only
    /// capture stdout and stderr separately use stdout-first as a fallback;
    /// local executors can override this to retain observed chunk order.
    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        Box::pin(async move {
            let mut output = self.execute(request).await?;
            output.stdout.append(&mut output.stderr);
            Ok((output.stdout, output.exit_code))
        })
    }

    /// Execute a command and report observed combined-output chunks as they
    /// arrive. Executors without streaming support emit the completed output
    /// once before returning. Output is delivered only through the callback so
    /// implementations can avoid retaining an unbounded second copy.
    fn execute_combined_stream<'a>(
        &'a self,
        request: ToolCommandRequest,
        on_output: &'a mut ToolCommandOutputCallback<'a>,
    ) -> ToolCommandFuture<'a, Option<i32>> {
        Box::pin(async move {
            let (output, exit_code) = self.execute_combined(request).await?;
            on_output(&output)?;
            Ok(exit_code)
        })
    }

    /// Start a process that remains available for later reads and stdin writes.
    fn start_session<'a>(
        &'a self,
        _request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }

    /// Start a process on a preauthorized graphical test desktop. Custom
    /// executors must opt in explicitly because the application and helper must
    /// share a display and login session. The executor must terminate processes
    /// it launched for the desktop when the grant is cancelled, even after the
    /// shell that started them exits.
    fn start_session_with_desktop<'a>(
        &'a self,
        request: ToolCommandSessionStart,
        desktop: Option<(&'a DesktopLaunch, &'a CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if desktop.is_none() {
            return self.start_session(request);
        }
        Box::pin(async { bail!("this command executor cannot launch on a test desktop") })
    }

    /// Whether a previously advertised session can still supply input or output.
    /// Backends that cannot inspect their registry use the last reported status.
    fn session_available(&self, _id: &str) -> bool {
        true
    }

    /// Read output produced since the previous read, waiting at most `wait`.
    fn read_session<'a>(
        &'a self,
        _id: &'a str,
        _wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("persistent command sessions are not supported by this executor") })
    }

    /// Read a session after it exits or the wait budget expires. Output never
    /// ends this wait early and stays buffered until the result is read.
    fn wait_session<'a>(
        &'a self,
        _id: &'a str,
        _wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("this command executor does not support waiting for session exit") })
    }

    /// Register a completion notification. Returns false if this backend
    /// cannot monitor the session without reading from it.
    fn watch_session_completion<'a>(
        &'a self,
        _id: &'a str,
        _completion: ToolCommandCompletion,
    ) -> ToolCommandFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    /// Whether an active background completion watcher will deliver this session's exit.
    fn has_completion_watcher(&self, _id: &str) -> bool {
        false
    }

    /// Complete once the command of a session has ended, however it ended.
    /// Backends that cannot observe that complete at once.
    fn session_ended(&self, _id: &str) -> ToolCommandFuture<'static, ()> {
        Box::pin(async { Ok(()) })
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

    /// Mark a started persistent session as handed off to the background so UI
    /// snapshots include it.
    fn mark_session_backgrounded(&self, _id: &str) {}

    /// Remove tracking for a persistent session that finished or aborted inside
    /// the foreground `bash` call before yielding a background session ID.
    fn discard_foreground_session(&self, _id: &str) {}

    /// Read-only snapshots of background shell sessions owned by this executor.
    fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        Vec::new()
    }

    /// Request termination of a background shell session without blocking on a
    /// turn lock. Returns `Ok(false)` when the session has already exited.
    fn stop_background_session(&self, _id: &str) -> Result<bool> {
        bail!("persistent command sessions are not supported by this executor")
    }

    /// End command processes owned by the current conversation before it is
    /// replaced. Remote executors should override this to enforce the same
    /// session boundary.
    fn reset_sessions(&self) {}

    /// Stop persistent processes and verify they have exited before a checkout is captured.
    fn settle_sessions(&self) -> ToolCommandFuture<'_, ()> {
        Box::pin(async {
            self.reset_sessions();
            Ok(())
        })
    }

    /// Switch modes in place and retire sessions exceeding the new permissions.
    /// Return false if the caller must reset sessions and rebuild the executor.
    fn set_sandbox_mode(&self, _mode: crate::runtime::SandboxMode) -> bool {
        false
    }
}

const MAX_PROCESS_PREVIEW_BYTES: usize = 32 * 1024;
const MAX_RETAINED_BACKGROUND_PROCESSES: usize = 32;
const MAX_UNBACKGROUNDED_EXITED_PROCESSES: usize = 64;

/// A retired executor can still deliver an exit to its conversation. A new
/// executor must use a different ID for any new command it starts there.
pub(crate) fn next_session_sequence() -> u64 {
    static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn trim_incomplete_utf8_suffix(bytes: &[u8]) -> &[u8] {
    let tail_start = bytes.len().saturating_sub(4);
    if let Err(error) = std::str::from_utf8(&bytes[tail_start..])
        && error.error_len().is_none()
    {
        return &bytes[..tail_start + error.valid_up_to()];
    }
    bytes
}

fn decode_preview_tail(preview: &VecDeque<u8>, truncated_front: bool) -> String {
    if preview.is_empty() {
        return String::new();
    }
    let bytes = preview.iter().copied().collect::<Vec<_>>();
    let skip_front = if truncated_front {
        bytes
            .iter()
            .take(3)
            .take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000)
            .count()
    } else {
        0
    };
    let slice = trim_incomplete_utf8_suffix(&bytes[skip_front..]);
    String::from_utf8_lossy(slice).into_owned()
}

struct BackgroundProcessEntry {
    sequence: u64,
    command: String,
    working_directory: String,
    started_at_ms: u64,
    ended_at_ms: Option<u64>,
    exit_code: Option<Option<i32>>,
    timed_out: bool,
    backgrounded: bool,
    completion_watched: bool,
    truncated_front: bool,
    preview: VecDeque<u8>,
}

#[derive(Default)]
struct BackgroundProcessTrackerInner {
    next_sequence: u64,
    entries: HashMap<String, BackgroundProcessEntry>,
}

/// Non-destructive mirror of persistent shell sessions so `/sidebar` and tool
/// cards can inspect background output and exit codes without draining
/// `write_stdin`.
#[derive(Clone, Default)]
pub(crate) struct BackgroundProcessTracker {
    inner: Arc<StdMutex<BackgroundProcessTrackerInner>>,
}

impl BackgroundProcessTracker {
    /// The epoch milliseconds at which the session's command started, for
    /// check-ins that report elapsed time. Zero when unknown.
    pub(crate) fn started_at_ms(&self, id: &str) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(id)
            .map_or(0, |entry| entry.started_at_ms)
    }

    pub(crate) fn register(&self, id: &str, command: &str, working_directory: &str) {
        let started_at_ms = now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let sequence = inner.next_sequence;
        inner.next_sequence = inner.next_sequence.saturating_add(1);
        inner.entries.insert(
            id.to_owned(),
            BackgroundProcessEntry {
                sequence,
                command: command.to_owned(),
                working_directory: working_directory.to_owned(),
                started_at_ms,
                ended_at_ms: None,
                exit_code: None,
                timed_out: false,
                backgrounded: false,
                completion_watched: false,
                truncated_front: false,
                preview: VecDeque::new(),
            },
        );
        Self::prune_locked(&mut inner);
    }

    pub(crate) fn append_output(&self, id: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = inner.entries.get_mut(id) else {
            return;
        };
        let keep = &bytes[bytes.len().saturating_sub(MAX_PROCESS_PREVIEW_BYTES)..];
        if keep.len() < bytes.len() {
            entry.truncated_front = true;
        }
        entry.preview.extend(keep.iter().copied());
        if entry.preview.len() > MAX_PROCESS_PREVIEW_BYTES {
            let excess = entry.preview.len() - MAX_PROCESS_PREVIEW_BYTES;
            entry.preview.drain(..excess);
            entry.truncated_front = true;
        }
    }

    pub(crate) fn mark_timed_out(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(id) {
            entry.timed_out = true;
        }
    }

    pub(crate) fn record_exit(&self, id: &str, exit_code: Option<i32>, timed_out: bool) {
        let ended_at_ms = now_epoch_ms();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(id) {
            if entry.exit_code.is_none() {
                entry.exit_code = Some(exit_code);
                entry.ended_at_ms = Some(ended_at_ms.max(entry.started_at_ms));
            }
            entry.timed_out |= timed_out;
            Self::prune_locked(&mut inner);
        }
    }

    pub(crate) fn mark_backgrounded(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(id) {
            entry.backgrounded = true;
            Self::prune_locked(&mut inner);
        }
    }

    pub(crate) fn mark_completion_watched(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(id) {
            entry.completion_watched = true;
        }
    }

    pub(crate) fn is_completion_watched(&self, id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .entries
            .get(id)
            .is_some_and(|entry| entry.completion_watched && entry.exit_code.is_none())
    }

    fn is_running(&self, id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .entries
            .get(id)
            .is_some_and(|entry| entry.exit_code.is_none())
    }

    pub(crate) fn remove(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.entries.remove(id);
    }

    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.entries.clear();
    }

    /// Validate that `id` names a background process in this tracker and report
    /// whether it is still running (`Ok(true)`) or has already settled (`Ok(false)`).
    pub(crate) fn begin_stop(&self, id: &str) -> Result<bool> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = inner
            .entries
            .get(id)
            .filter(|entry| entry.backgrounded)
            .with_context(|| format!("unknown background process {id:?}"))?;
        Ok(entry.exit_code.is_none())
    }

    fn retained_output(&self, id: &str) -> (String, bool) {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .entries
            .get(id)
            .map(|entry| {
                (
                    decode_preview_tail(&entry.preview, entry.truncated_front),
                    entry.truncated_front,
                )
            })
            .unwrap_or_default()
    }

    pub(crate) fn snapshots(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut items = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.backgrounded)
            .map(|(session_id, entry)| {
                let (status, exit_code) = match entry.exit_code {
                    None => (crate::protocol::BackgroundProcessStatus::Running, None),
                    Some(code) => (crate::protocol::BackgroundProcessStatus::Exited, code),
                };
                (
                    entry.sequence,
                    crate::protocol::BackgroundProcessSnapshot {
                        session_id: session_id.clone(),
                        command: entry.command.clone(),
                        working_directory: entry.working_directory.clone(),
                        status,
                        exit_code,
                        timed_out: entry.timed_out,
                        started_at_ms: entry.started_at_ms,
                        ended_at_ms: entry.ended_at_ms,
                        output_preview: decode_preview_tail(&entry.preview, entry.truncated_front),
                    },
                )
            })
            .collect::<Vec<_>>();
        items.sort_by_key(|(sequence, snapshot)| {
            std::cmp::Reverse((snapshot.started_at_ms, *sequence))
        });
        items.into_iter().map(|(_, snapshot)| snapshot).collect()
    }

    fn prune_locked(inner: &mut BackgroundProcessTrackerInner) {
        let mut settled_bg = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.backgrounded && entry.exit_code.is_some())
            .map(|(id, entry)| (entry.sequence, id.clone()))
            .collect::<Vec<_>>();
        if settled_bg.len() > MAX_RETAINED_BACKGROUND_PROCESSES {
            settled_bg.sort_by_key(|(sequence, _)| *sequence);
            let evict = settled_bg.len() - MAX_RETAINED_BACKGROUND_PROCESSES;
            for (_, id) in settled_bg.into_iter().take(evict) {
                inner.entries.remove(&id);
            }
        }

        let mut exited_fg = inner
            .entries
            .iter()
            .filter(|(_, entry)| !entry.backgrounded && entry.exit_code.is_some())
            .map(|(id, entry)| (entry.sequence, id.clone()))
            .collect::<Vec<_>>();
        if exited_fg.len() > MAX_UNBACKGROUNDED_EXITED_PROCESSES {
            exited_fg.sort_by_key(|(sequence, _)| *sequence);
            let evict = exited_fg.len() - MAX_UNBACKGROUNDED_EXITED_PROCESSES;
            for (_, id) in exited_fg.into_iter().take(evict) {
                inner.entries.remove(&id);
            }
        }
    }
}

/// Local shell executor for commands that are explicitly allowed to run
/// without an OS sandbox.
pub struct LocalToolCommandExecutor {
    shell: &'static ToolShell,
    sessions: Arc<StdMutex<HashMap<String, Arc<LocalCommandSession>>>>,
    tracker: BackgroundProcessTracker,
    strip_sensitive_env: AtomicBool,
    /// Whether the commands work in a repository that Vanora made for a
    /// subagent. Variables that Vanora inherited must not send their Git to
    /// another one.
    own_repository: bool,
    /// The Project's environment variables, applied to every command after
    /// sensitive host variables are stripped. Names are uppercase.
    project_environment: std::sync::RwLock<std::sync::Arc<[(String, String)]>>,
}

impl Default for LocalToolCommandExecutor {
    fn default() -> Self {
        Self::with_shell(tool_shell())
    }
}

impl ToolCommandExecutor for LocalToolCommandExecutor {
    fn set_strip_sensitive_env(&self, strip: bool) {
        self.strip_sensitive_env.store(strip, Ordering::Release);
    }

    fn set_project_environment(&self, variables: Vec<(String, String)>) {
        *self
            .project_environment
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = variables.into();
    }

    fn for_workflow_step(
        &self,
        _root: &Path,
        mode: crate::runtime::SandboxMode,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        if crate::runtime::sandbox::OS_SANDBOX_DISABLED
            && mode != crate::runtime::SandboxMode::DangerFullAccess
        {
            return Ok(crate::runtime::sandbox::refuse_restricted_shell_without_sandbox());
        }
        let mut child = Self::with_shell(self.shell);
        child.own_repository = self.own_repository;
        child.set_strip_sensitive_env(self.strip_sensitive_env.load(Ordering::Acquire));
        Ok(Arc::new(child))
    }

    fn isolated_for(
        &self,
        _local_root: &Path,
        _git_checkout: &Path,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        let mut child = Self::with_shell(self.shell);
        child.own_repository = true;
        child.set_strip_sensitive_env(self.strip_sensitive_env.load(Ordering::Acquire));
        Ok(Arc::new(child))
    }

    fn set_sandbox_mode(&self, mode: crate::runtime::SandboxMode) -> bool {
        // A local executor can keep its sessions only while the session still wants an
        // unconfined command runner.
        mode == crate::runtime::SandboxMode::DangerFullAccess
    }

    fn mark_session_backgrounded(&self, id: &str) {
        self.tracker.mark_backgrounded(id);
    }

    fn discard_foreground_session(&self, id: &str) {
        self.tracker.remove(id);
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        // A command that ended by itself leaves the processes it put in the
        // background running, such as a server started with `&`. Its Windows
        // job or process group still holds them, so ending that would end them
        // too. What an application on the desktop started ends with its session.
        if let Some(session) = session {
            let ended_by_itself =
                session.desktop.is_none() && session.exited.load(Ordering::Acquire);
            if !ended_by_itself {
                session.terminate_process_tree();
            }
            #[cfg(unix)]
            if ended_by_itself {
                session.group.release();
            }
        }
    }

    fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        self.tracker.snapshots()
    }

    fn has_completion_watcher(&self, id: &str) -> bool {
        self.tracker.is_completion_watched(id)
    }

    fn stop_background_session(&self, id: &str) -> Result<bool> {
        if !self.tracker.begin_stop(id)? {
            return Ok(false);
        }
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned();
        if let Some(session) = session {
            session.terminate_process_tree();
        }
        Ok(true)
    }

    fn reset_sessions(&self) {
        let sessions = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *sessions)
        };
        self.tracker.clear();
        for session in sessions.values() {
            session.terminate_process_tree();
        }
    }

    fn settle_sessions(&self) -> ToolCommandFuture<'_, ()> {
        Box::pin(async move {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for session in &sessions {
                session.terminate_process_tree();
            }
            let exited = futures_util::future::join_all(
                sessions
                    .iter()
                    .map(|session| wait_for_session_termination(session, Duration::from_secs(1))),
            )
            .await;
            anyhow::ensure!(
                exited.into_iter().all(|exited| exited),
                "a local Host task process did not terminate before the checkout was captured"
            );
            Ok(())
        })
    }

    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        let strip_env = self.strip_sensitive_env.load(Ordering::Acquire);
        let project_environment = self.project_environment();
        Box::pin(async move {
            let output = execute_local_command(
                self.shell,
                request,
                OutputCapture::Separate,
                strip_env,
                self.own_repository,
                project_environment,
            )
            .await?;
            Ok(ToolCommandOutput::captured(
                output.stdout,
                output.stderr,
                exit_code_from_status(output.status),
            ))
        })
    }

    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        let strip_env = self.strip_sensitive_env.load(Ordering::Acquire);
        let project_environment = self.project_environment();
        Box::pin(async move {
            let output = execute_local_command(
                self.shell,
                request,
                OutputCapture::Combined,
                strip_env,
                self.own_repository,
                project_environment,
            )
            .await?;
            Ok((
                output
                    .combined
                    .context("combined shell output was not captured")?,
                exit_code_from_status(output.status),
            ))
        })
    }

    fn execute_combined_stream<'a>(
        &'a self,
        request: ToolCommandRequest,
        on_output: &'a mut ToolCommandOutputCallback<'a>,
    ) -> ToolCommandFuture<'a, Option<i32>> {
        let strip_env = self.strip_sensitive_env.load(Ordering::Acquire);
        let project_environment = self.project_environment();
        Box::pin(async move {
            let output = execute_local_command_stream(
                self.shell,
                request,
                OutputCapture::StreamOnly,
                Some(on_output),
                strip_env,
                self.own_repository,
                project_environment,
            )
            .await?;
            Ok(exit_code_from_status(output.status))
        })
    }

    fn start_session<'a>(
        &'a self,
        request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        self.start_session_with_desktop(request, None)
    }

    fn start_session_with_desktop<'a>(
        &'a self,
        request: ToolCommandSessionStart,
        desktop: Option<(&'a DesktopLaunch, &'a CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            request.sandbox_permissions.require_unscoped()?;
            if request.tty {
                return self.start_pty_session(request, desktop).await;
            }
            let (id, session, stdout, stderr, child, terminate_rx) = {
                let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                prune_sessions(&mut sessions, None);
                if sessions.len() >= MAX_ACTIVE_SESSIONS {
                    evict_exited_sessions(&mut sessions);
                }
                if sessions.len() >= MAX_ACTIVE_SESSIONS {
                    bail!(
                        "at most {MAX_ACTIVE_SESSIONS} running command sessions can be retained at once; read or terminate existing sessions before starting another"
                    );
                }

                let sequence = next_session_sequence();
                let id = format!("cmd-{}-{sequence}", std::process::id());
                let mut command = shell_command(self.shell, &request.command, self.own_repository);
                if self.strip_sensitive_env.load(Ordering::Acquire) {
                    crate::runtime::privacy::strip_sensitive_env(&mut command);
                }
                for (name, value) in self.project_environment().iter() {
                    command.env(name, value);
                }
                if let Some((
                    DesktopLaunch::X11 {
                        display,
                        xauthority,
                        accessibility_bus,
                    },
                    _,
                )) = desktop
                {
                    command
                        .env("DISPLAY", display)
                        .env("XAUTHORITY", xauthority);
                    if let Some(bus) = accessibility_bus {
                        command.env("AT_SPI_BUS_ADDRESS", bus);
                    }
                    command
                        .env_remove("WAYLAND_DISPLAY")
                        .env_remove("WAYLAND_SOCKET")
                        .env_remove("XDG_SESSION_TYPE");
                }
                command
                    .current_dir(local_path(&request.working_directory))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let (mut child, job) =
                    spawn_shell(self.shell, &mut command).context("start persistent command")?;
                let process_id = child.id();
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
                self.tracker
                    .register(&id, &request.command, request.working_directory.as_str());
                let session = Arc::new(LocalCommandSession::new(
                    id.clone(),
                    self.tracker.clone(),
                    stdin,
                    terminate,
                    process_id,
                    job,
                    sequence,
                    desktop.map(|(_, lease)| DesktopLifetime::new(lease)),
                ));
                sessions.insert(id.clone(), Arc::clone(&session));
                (id, session, stdout, stderr, child, terminate_rx)
            };

            spawn_reader(stdout, Arc::clone(&session), OutputStream::Stdout);
            spawn_reader(stderr, Arc::clone(&session), OutputStream::Stderr);
            spawn_child_waiter(child, Arc::clone(&session), terminate_rx);
            #[cfg(not(unix))]
            watch_desktop_lease(&session);
            let mut start_guard = StartedSessionGuard::new(
                id.clone(),
                Arc::clone(&session),
                Arc::clone(&self.sessions),
            );

            if let Some(timeout) = request.timeout {
                spawn_session_deadline(Arc::clone(&session), timeout);
            }
            wait_for_session_output(&session, request.initial_wait).await;
            let snapshot = snapshot(&id, &session).await;
            start_guard.disarm();
            Ok(snapshot)
        })
    }

    fn session_available(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(id)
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

    fn wait_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(read_after_session_exit(self, id, wait))
    }

    fn write_session<'a>(
        &'a self,
        id: &'a str,
        input: Vec<u8>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            if session.state.lock().await.exit_code.is_some() {
                bail!("command session {id:?} has already exited");
            }
            timeout(PROCESS_WRITE_TIMEOUT, async {
                let _write_guard = session.write_lock.lock().await;
                let writer = session
                    .pty_writer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(writer) = writer {
                    let session = Arc::clone(&session);
                    tokio::task::spawn_blocking(move || {
                        let mut writer = writer;
                        let result = writer.write_all(&input).and_then(|()| writer.flush());
                        // An outer timeout can stop waiting for this write. The
                        // blocking worker still restores the handle when it exits.
                        *session.pty_writer.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(writer);
                        result
                    })
                    .await
                    .context("command session write task failed")?
                    .context("write to command session standard input")?;
                } else {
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
                Ok::<(), anyhow::Error>(())
            })
            .await
            .with_context(|| {
                format!(
                    "writing to command session timed out after {} seconds; input may have been partially delivered",
                    PROCESS_WRITE_TIMEOUT.as_secs()
                )
            })??;
            Ok(snapshot(id, &session).await)
        })
    }

    fn watch_session_completion<'a>(
        &'a self,
        id: &'a str,
        completion: ToolCommandCompletion,
    ) -> ToolCommandFuture<'a, bool> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            Ok(
                completion.watch(id.to_owned(), session.tracker.clone(), async move {
                    let exit = loop {
                        let changed = session.notify.notified();
                        {
                            let state = session.state.lock().await;
                            if let Some(exit_code) = state.exit_code {
                                break (exit_code, state.timed_out);
                            }
                        }
                        changed.await;
                    };
                    // An exit can reach the watcher before the pipe readers publish
                    // their last bytes to the retained output.
                    wait_for_exit_readers(&session).await;
                    exit
                }),
            )
        })
    }

    fn session_ended(&self, id: &str) -> ToolCommandFuture<'static, ()> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned();
        Box::pin(async move {
            // A session leaves the table after its end, or when it is ended.
            let Some(session) = session else {
                return Ok(());
            };
            loop {
                let changed = session.notify.notified();
                if session.state.lock().await.exit_code.is_some() {
                    return Ok(());
                }
                changed.await;
            }
        })
    }

    fn terminate_session<'a>(
        &'a self,
        id: &'a str,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        Box::pin(async move {
            let session = self.get_session(id).await?;
            // The shell leader can exit while same-group background children
            // still hold the output pipes. Terminate the command group even in
            // that state, then give the readers a bounded chance to drain.
            session.terminate_process_tree();
            wait_for_session_termination(&session, Duration::from_secs(1)).await;
            Ok(snapshot(id, &session).await)
        })
    }
}

pub(crate) async fn read_after_session_exit(
    executor: &dyn ToolCommandExecutor,
    id: &str,
    wait: Duration,
) -> Result<ToolCommandSessionSnapshot> {
    if !wait.is_zero()
        && let Ok(ended) = timeout(wait, executor.session_ended(id)).await
    {
        ended?;
    }
    executor.read_session(id, Duration::ZERO).await
}

impl LocalToolCommandExecutor {
    pub(crate) fn with_shell(shell: &'static ToolShell) -> Self {
        Self {
            shell,
            sessions: Arc::default(),
            tracker: BackgroundProcessTracker::default(),
            strip_sensitive_env: AtomicBool::new(false),
            own_repository: false,
            project_environment: std::sync::RwLock::new(std::sync::Arc::default()),
        }
    }

    /// A consistent snapshot of this executor's Project environment, which a
    /// command launches with even when the settings change mid-flight.
    fn project_environment(&self) -> std::sync::Arc<[(String, String)]> {
        self.project_environment
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn start_pty_session(
        &self,
        request: ToolCommandSessionStart,
        desktop: Option<(&DesktopLaunch, &CancellationToken)>,
    ) -> Result<ToolCommandSessionSnapshot> {
        let (id, session, reader, child) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            prune_sessions(&mut sessions, None);
            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                evict_exited_sessions(&mut sessions);
            }
            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                bail!(
                    "at most {MAX_ACTIVE_SESSIONS} running command sessions can be retained at once; read or terminate existing sessions before starting another"
                );
            }

            let sequence = next_session_sequence();
            let id = format!("cmd-{}-{sequence}", std::process::id());
            let pair = native_pty_system()
                .openpty(PtySize::default())
                .context("open a pseudoterminal")?;
            let mut command = self.shell.pty_command(&request.command);
            if self.strip_sensitive_env.load(Ordering::Acquire) {
                crate::runtime::privacy::strip_sensitive_pty_env(&mut command);
            }
            for (name, value) in self.project_environment().iter() {
                command.env(name, value);
            }
            if self.own_repository {
                for name in REDIRECTING_GIT_VARIABLES {
                    command.env_remove(name);
                }
            }
            if let Some((
                DesktopLaunch::X11 {
                    display,
                    xauthority,
                    accessibility_bus,
                },
                _,
            )) = desktop
            {
                command.env("DISPLAY", display);
                command.env("XAUTHORITY", xauthority);
                if let Some(bus) = accessibility_bus {
                    command.env("AT_SPI_BUS_ADDRESS", bus);
                }
                command.env_remove("WAYLAND_DISPLAY");
                command.env_remove("WAYLAND_SOCKET");
                command.env_remove("XDG_SESSION_TYPE");
            }
            // A pty passes the folder on as it is written, and `cmd` starts in
            // the Windows folder instead of one with the `\\?\` prefix.
            command.cwd(dunce::simplified(&local_path(&request.working_directory)));
            let child = pair
                .slave
                .spawn_command(command)
                .context("start pty command")?;
            let process_id = child.process_id();
            let job = pty_job(process_id);
            let reader = pair
                .master
                .try_clone_reader()
                .context("read from the pty")?;
            let writer = pair.master.take_writer().context("write to the pty")?;
            let (terminate, _terminate_rx) = mpsc::unbounded_channel();
            self.tracker
                .register(&id, &request.command, request.working_directory.as_str());
            let session = Arc::new(LocalCommandSession::new_pty(
                id.clone(),
                self.tracker.clone(),
                writer,
                pair.master,
                terminate,
                process_id,
                job,
                sequence,
                desktop.map(|(_, lease)| DesktopLifetime::new(lease)),
            ));
            sessions.insert(id.clone(), Arc::clone(&session));
            (id, session, reader, child)
        };

        spawn_pty_reader(reader, Arc::clone(&session));
        spawn_pty_child_waiter(child, Arc::clone(&session));
        #[cfg(not(unix))]
        watch_desktop_lease(&session);
        let mut start_guard =
            StartedSessionGuard::new(id.clone(), Arc::clone(&session), Arc::clone(&self.sessions));

        if let Some(timeout) = request.timeout {
            spawn_session_deadline(Arc::clone(&session), timeout);
        }
        wait_for_session_output(&session, request.initial_wait).await;
        let snapshot = snapshot(&id, &session).await;
        start_guard.disarm();
        Ok(snapshot)
    }

    async fn get_session(&self, id: &str) -> Result<Arc<LocalCommandSession>> {
        let session = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            prune_sessions(&mut sessions, Some(id));
            sessions.get(id).cloned()
        };
        session.with_context(|| format!("unknown or expired command session {id:?}"))
    }
}

/// Drop exited sessions whose output has been fully read. `keep` protects the
/// session a caller is about to use so a drained session can still report its
/// final status once.
fn prune_sessions(sessions: &mut HashMap<String, Arc<LocalCommandSession>>, keep: Option<&str>) {
    sessions.retain(|id, session| keep == Some(id.as_str()) || session_is_live(session));
}

/// Whether ending `session` now would end something: processes on a test
/// desktop, a running command, background processes still holding its
/// output open, or output nobody has read. A busy state counts as live.
fn session_is_live(session: &LocalCommandSession) -> bool {
    if session.has_desktop_processes() {
        return true;
    }
    match session.state.try_lock() {
        Ok(state) => {
            state.exit_code.is_none() || state.has_buffered_output() || state.readers_remaining > 0
        }
        Err(_) => true,
    }
}

/// Evict the oldest exited sessions once the table is full. Running sessions,
/// and the most recent exited ones, are retained so the model can still read
/// their pending output.
fn evict_exited_sessions(sessions: &mut HashMap<String, Arc<LocalCommandSession>>) {
    let mut exited = sessions
        .iter()
        .filter_map(|(id, session)| {
            if session.has_desktop_processes() {
                return None;
            }
            let state = session.state.try_lock().ok()?;
            state
                .exit_code
                .is_some()
                .then(|| (session.sequence, id.clone(), Arc::clone(session)))
        })
        .collect::<Vec<_>>();
    if exited.len() <= MAX_PROTECTED_EXITED_SESSIONS {
        return;
    }
    exited.sort_by_key(|(sequence, _, _)| *sequence);
    let evict = exited.len() - MAX_PROTECTED_EXITED_SESSIONS;
    for (_, id, session) in exited.into_iter().take(evict) {
        session.terminate_process_tree();
        sessions.remove(&id);
    }
}

impl Drop for LocalToolCommandExecutor {
    fn drop(&mut self) {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        for session in sessions.values() {
            session.terminate_process_tree();
        }
    }
}

/// A process started for a tool call must not outlive the call if cancellation
/// drops `start_session` before it can return the session ID to the model.
struct StartedSessionGuard {
    id: String,
    session: Arc<LocalCommandSession>,
    sessions: Arc<StdMutex<HashMap<String, Arc<LocalCommandSession>>>>,
    armed: bool,
}

impl StartedSessionGuard {
    fn new(
        id: String,
        session: Arc<LocalCommandSession>,
        sessions: Arc<StdMutex<HashMap<String, Arc<LocalCommandSession>>>>,
    ) -> Self {
        Self {
            id,
            session,
            sessions,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartedSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        self.session.terminate_process_tree();
        self.session.tracker.remove(&self.id);
        let id = self.id.clone();
        let session = Arc::clone(&self.session);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        remove_started_session(&mut sessions, &id, &session);
    }
}

fn remove_started_session(
    sessions: &mut HashMap<String, Arc<LocalCommandSession>>,
    id: &str,
    session: &Arc<LocalCommandSession>,
) {
    if sessions
        .get(id)
        .is_some_and(|registered| Arc::ptr_eq(registered, session))
    {
        sessions.remove(id);
    }
}

struct LocalCommandSession {
    id: String,
    tracker: BackgroundProcessTracker,
    stdin: Mutex<Option<ChildStdin>>,
    pty_writer: StdMutex<Option<Box<dyn StdWrite + Send>>>,
    // Keeping the master alive keeps the pty pair open for the reader and
    // writer handles cloned from it. On Windows it is closed once the command
    // exits; see `spawn_pty_child_waiter`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pty_master: StdMutex<Option<Box<dyn MasterPty + Send>>>,
    write_lock: Mutex<()>,
    state: Mutex<LocalCommandSessionState>,
    notify: Notify,
    terminate: mpsc::UnboundedSender<()>,
    process_id: Option<u32>,
    /// The Windows job holding the command's processes, when it has one.
    job: Option<CommandJob>,
    #[cfg(unix)]
    group: ProcessGroup,
    /// Set once the shell process has exited, before its handle is closed
    /// and its process ID can name another process.
    exited: AtomicBool,
    sequence: u64,
    desktop: Option<DesktopLifetime>,
}

struct DesktopLifetime {
    lease: CancellationToken,
    stop: CancellationToken,
    released: AtomicBool,
}

impl DesktopLifetime {
    fn new(lease: &CancellationToken) -> Self {
        Self {
            lease: lease.clone(),
            stop: CancellationToken::new(),
            released: AtomicBool::new(false),
        }
    }

    async fn end_requested(&self) {
        tokio::select! {
            () = self.lease.cancelled() => {},
            () = self.stop.cancelled() => {},
        }
    }
}

/// The process group of a session's shell and of what the shell started.
///
/// Its ID is the process ID of the shell. That number stays reserved after the
/// shell has exited, until the shell is reaped, and can name unrelated processes
/// afterwards. An exited shell is therefore kept unreaped while its group may
/// still have to be signalled (see [`retain_process_group`]).
#[cfg(unix)]
struct ProcessGroup {
    /// `None` once the shell may be reaped.
    id: StdMutex<Option<u32>>,
    /// Cancelled when no later signal is wanted.
    done: CancellationToken,
}

#[cfg(unix)]
impl ProcessGroup {
    fn new(id: Option<u32>) -> Self {
        Self {
            id: StdMutex::new(id),
            done: CancellationToken::new(),
        }
    }

    /// Kill the group. Returns false when that was not possible.
    fn end(&self) -> bool {
        let id = self.id.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = id.is_some_and(terminate_process_tree);
        self.done.cancel();
        ended
    }

    /// Leave whatever is still in the group alone, so that the shell can be
    /// reaped.
    fn release(&self) {
        self.id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.done.cancel();
    }
}

/// Ends the group of a session whose waiter is dropped before the shell was
/// reaped, which happens when the runtime shuts down.
#[cfg(unix)]
struct ProcessGroupGuard(Arc<LocalCommandSession>);

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.0.group.end();
        self.0.group.release();
    }
}

struct WaitableChild<T> {
    // Drop the process-group guard before the child can be reaped.
    #[cfg(unix)]
    _group: ProcessGroupGuard,
    child: T,
}

impl<T> WaitableChild<T> {
    fn new(child: T, session: &Arc<LocalCommandSession>) -> Self {
        #[cfg(not(unix))]
        let _ = session;
        Self {
            #[cfg(unix)]
            _group: ProcessGroupGuard(Arc::clone(session)),
            child,
        }
    }

    fn child(&mut self) -> &mut T {
        &mut self.child
    }
}

struct LocalCommandSessionState {
    output_chunks: VecDeque<SessionOutputChunk>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_truncated_bytes: usize,
    stderr_truncated_bytes: usize,
    readers_remaining: usize,
    exit_code: Option<Option<i32>>,
    exit_observed_at: Option<Instant>,
    timed_out: bool,
    combined_decoder: Utf8StreamDecoder,
}

impl LocalCommandSessionState {
    fn has_buffered_output(&self) -> bool {
        !self.output_chunks.is_empty()
    }
}

struct SessionOutputChunk {
    stream: OutputStream,
    /// A ring buffer, so trimming the oldest output once the session buffer is
    /// full costs the bytes removed rather than a move of the whole chunk while
    /// the session lock is held.
    bytes: VecDeque<u8>,
}

impl LocalCommandSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: String,
        tracker: BackgroundProcessTracker,
        stdin: ChildStdin,
        terminate: mpsc::UnboundedSender<()>,
        process_id: Option<u32>,
        job: Option<CommandJob>,
        sequence: u64,
        desktop: Option<DesktopLifetime>,
    ) -> Self {
        Self {
            id,
            tracker,
            stdin: Mutex::new(Some(stdin)),
            pty_writer: StdMutex::new(None),
            pty_master: StdMutex::new(None),
            write_lock: Mutex::new(()),
            state: Mutex::new(LocalCommandSessionState {
                output_chunks: VecDeque::new(),
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_truncated_bytes: 0,
                stderr_truncated_bytes: 0,
                readers_remaining: 2,
                exit_code: None,
                exit_observed_at: None,
                timed_out: false,
                combined_decoder: Utf8StreamDecoder::default(),
            }),
            notify: Notify::new(),
            terminate,
            process_id,
            #[cfg(unix)]
            group: ProcessGroup::new(process_id),
            job,
            exited: AtomicBool::new(false),
            sequence,
            desktop,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new_pty(
        id: String,
        tracker: BackgroundProcessTracker,
        writer: Box<dyn StdWrite + Send>,
        master: Box<dyn MasterPty + Send>,
        terminate: mpsc::UnboundedSender<()>,
        process_id: Option<u32>,
        job: Option<CommandJob>,
        sequence: u64,
        desktop: Option<DesktopLifetime>,
    ) -> Self {
        Self {
            id,
            tracker,
            stdin: Mutex::new(None),
            pty_writer: StdMutex::new(Some(writer)),
            pty_master: StdMutex::new(Some(master)),
            write_lock: Mutex::new(()),
            state: Mutex::new(LocalCommandSessionState {
                output_chunks: VecDeque::new(),
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_truncated_bytes: 0,
                stderr_truncated_bytes: 0,
                // A pty merges both output streams into one reader.
                readers_remaining: 1,
                exit_code: None,
                exit_observed_at: None,
                timed_out: false,
                combined_decoder: Utf8StreamDecoder::default(),
            }),
            notify: Notify::new(),
            terminate,
            process_id,
            #[cfg(unix)]
            group: ProcessGroup::new(process_id),
            job,
            exited: AtomicBool::new(false),
            sequence,
            desktop,
        }
    }

    fn has_desktop_processes(&self) -> bool {
        self.desktop
            .as_ref()
            .is_some_and(|scope| !scope.released.load(Ordering::Acquire))
    }

    fn release_desktop_processes(&self) {
        if let Some(scope) = &self.desktop {
            scope.released.store(true, Ordering::Release);
            self.notify.notify_waiters();
        }
    }

    async fn record_exit(&self, exit_code: Option<i32>) {
        let mut state = self.state.lock().await;
        if state.exit_code.is_none() {
            state.exit_code = Some(exit_code);
            state.exit_observed_at = Some(Instant::now());
            self.tracker
                .record_exit(&self.id, exit_code, state.timed_out);
            drop(state);
            self.notify.notify_waiters();
        }
    }

    /// Wait until no process holds the command's output open any more.
    #[cfg(unix)]
    async fn output_closed(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().await.readers_remaining == 0 {
                return;
            }
            notified.await;
        }
    }

    fn terminate_process_tree(&self) {
        #[cfg(unix)]
        let ended = self.group.end();
        if let Some(desktop) = &self.desktop {
            desktop.stop.cancel();
        }
        #[cfg(unix)]
        if ended {
            return;
        }
        if self.job.as_ref().is_some_and(CommandJob::terminate) {
            return;
        }
        #[cfg(not(unix))]
        {
            // Once the shell process has exited, its ID can already name an
            // unrelated process.
            if self.exited.load(Ordering::Acquire) {
                return;
            }
            if self.process_id.is_some_and(terminate_process_tree) {
                return;
            }
        }
        let _ = self.terminate.send(());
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
        while let Ok(read) = reader.read(&mut buffer).await {
            if read == 0 {
                break;
            }
            let mut state = session.state.lock().await;
            append_session_output(&mut state, stream, &buffer[..read]);
            drop(state);
            session.tracker.append_output(&session.id, &buffer[..read]);
            session.notify.notify_waiters();
        }
        let mut state = session.state.lock().await;
        state.readers_remaining = state.readers_remaining.saturating_sub(1);
        drop(state);
        session.notify.notify_waiters();
    });
}

fn spawn_pty_reader(mut reader: Box<dyn StdRead + Send>, session: Arc<LocalCommandSession>) {
    let (sender, mut receiver) = mpsc::channel::<Vec<u8>>(PTY_READ_QUEUE_CHUNKS);
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    // This plain thread is outside the runtime, so it may block
                    // until the session task drains the queue. That task only
                    // holds the session lock briefly and never waits on this
                    // thread, so the wait cannot deadlock, and every chunk is
                    // delivered before the sender drops at end of output.
                    if sender.blocking_send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    tokio::spawn(async move {
        // Only ConPTY asks before it starts the command; elsewhere a query
        // belongs to the command and stays in its output.
        let mut cursor_queries = cfg!(windows).then(CursorQueryFilter::default);
        while let Some(bytes) = receiver.recv().await {
            let bytes = match &mut cursor_queries {
                Some(filter) => {
                    let (bytes, queries) = filter.push(&bytes);
                    if queries > 0 {
                        reply_to_cursor_queries(&session, queries).await;
                    }
                    bytes
                }
                None => bytes,
            };
            if bytes.is_empty() {
                continue;
            }
            let mut state = session.state.lock().await;
            append_session_output(&mut state, OutputStream::Stdout, &bytes);
            drop(state);
            session.tracker.append_output(&session.id, &bytes);
            session.notify.notify_waiters();
        }
        let rest = cursor_queries
            .as_mut()
            .map(CursorQueryFilter::finish)
            .unwrap_or_default();
        let mut state = session.state.lock().await;
        if !rest.is_empty() {
            append_session_output(&mut state, OutputStream::Stdout, &rest);
        }
        state.readers_remaining = state.readers_remaining.saturating_sub(1);
        drop(state);
        if !rest.is_empty() {
            session.tracker.append_output(&session.id, &rest);
        }
        session.notify.notify_waiters();
    });
}

/// Takes cursor position queries out of a terminal output stream, including
/// one split across reads, and counts them.
#[derive(Default)]
struct CursorQueryFilter {
    /// The end of the previous read, when it may begin a query.
    pending: Vec<u8>,
}

impl CursorQueryFilter {
    /// `bytes` without the queries in it, and how many there were.
    fn push(&mut self, bytes: &[u8]) -> (Vec<u8>, usize) {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let mut output = Vec::with_capacity(data.len());
        let mut queries = 0;
        let mut index = 0;
        while index < data.len() {
            let rest = &data[index..];
            if rest.starts_with(CURSOR_POSITION_QUERY) {
                queries += 1;
                index += CURSOR_POSITION_QUERY.len();
            } else if rest.len() < CURSOR_POSITION_QUERY.len()
                && CURSOR_POSITION_QUERY.starts_with(rest)
            {
                self.pending = rest.to_vec();
                break;
            } else {
                output.push(data[index]);
                index += 1;
            }
        }
        (output, queries)
    }

    /// What the stream ended with that only looked like the start of a query.
    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

/// Answers `count` cursor position queries on the session's terminal input,
/// in turn with the model's writes.
async fn reply_to_cursor_queries(session: &LocalCommandSession, count: usize) {
    let _write_guard = session.write_lock.lock().await;
    let writer = session
        .pty_writer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(mut writer) = writer else {
        return;
    };
    let reply = CURSOR_POSITION_REPLY.repeat(count);
    if let Ok(writer) = tokio::task::spawn_blocking(move || {
        let _ = writer.write_all(&reply).and_then(|()| writer.flush());
        writer
    })
    .await
    {
        *session
            .pty_writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(writer);
    }
}

fn spawn_pty_child_waiter(
    child: Box<dyn portable_pty::Child + Send + Sync>,
    session: Arc<LocalCommandSession>,
) {
    let mut child = WaitableChild::new(child, &session);
    tokio::spawn(async move {
        #[cfg(unix)]
        retain_process_group(&session, true).await;
        let waiter_session = Arc::clone(&session);
        let Ok(status) = tokio::task::spawn_blocking(move || {
            let status = child.child().wait();
            // Before `child`, and with it the process handle, is dropped.
            waiter_session.exited.store(true, Ordering::Release);
            status
        })
        .await
        else {
            return;
        };
        let exit_code = status.ok().and_then(|status| {
            status
                .signal()
                .is_none()
                .then(|| i32::try_from(status.exit_code()).ok())
                .flatten()
        });
        session.record_exit(exit_code).await;
        #[cfg(unix)]
        session.release_desktop_processes();
        // ConPTY keeps its output pipe open until the pseudoconsole closes,
        // so the reader would never see the end of an exited command and the
        // session would never be pruned. Close it once the last output had
        // time to come through.
        #[cfg(windows)]
        {
            tokio::time::sleep(PSEUDOCONSOLE_CLOSE_DELAY).await;
            let master = session
                .pty_master
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(master) = master {
                // Closing waits for the pseudoconsole to flush.
                let _ = tokio::task::spawn_blocking(move || drop(master)).await;
            }
        }
    });
}

fn spawn_child_waiter(
    child: Child,
    session: Arc<LocalCommandSession>,
    mut terminate_rx: mpsc::UnboundedReceiver<()>,
) {
    let mut child = WaitableChild::new(child, &session);
    tokio::spawn(async move {
        #[cfg(unix)]
        retain_process_group(&session, false).await;
        let status = loop {
            tokio::select! {
                status = child.child().wait() => break status,
                signal = terminate_rx.recv() => {
                    if signal.is_some() {
                        terminate_child_tree(child.child());
                    }
                }
            }
        };
        // Before `child`, and with it the process handle, is dropped.
        session.exited.store(true, Ordering::Release);
        session
            .record_exit(status.ok().and_then(exit_code_from_status))
            .await;
        #[cfg(unix)]
        session.release_desktop_processes();
    });
}

/// Wait for the shell to exit and record that without reaping it. Returns when
/// the shell can be reaped, because nothing that it left behind has to be ended
/// with the session any more.
#[cfg(unix)]
async fn retain_process_group(session: &LocalCommandSession, tty: bool) {
    use rustix::{
        io::Errno,
        process::{Pid, WaitId, WaitIdOptions, waitid},
    };
    use tokio::signal::unix::{SignalKind, signal};

    let Some(pid) = session
        .process_id
        .and_then(|raw| Pid::from_raw(i32::try_from(raw).ok()?))
    else {
        return;
    };
    let mut exits = signal(SignalKind::child()).ok();
    let desktop_end = async {
        match &session.desktop {
            Some(desktop) => desktop.end_requested().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(desktop_end);
    loop {
        // Some Unix platforms expose a non-Send status. Keep only the exit code across the awaits.
        let exit = waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .map(|result| {
            result.map(|status| {
                // `waitid` can report the whole number that was passed to
                // `exit`. Every other wait keeps its lowest byte.
                let code = status.exit_status().map(|code| code & 0xff);
                code.or_else(|| {
                    if tty {
                        None
                    } else {
                        status.terminating_signal().map(|signal| 128 + signal)
                    }
                })
            })
        });
        match exit {
            Ok(Some(code)) => {
                session.exited.store(true, Ordering::Release);
                session.record_exit(code).await;
                break;
            }
            Ok(None) => {}
            Err(Errno::INTR) => continue,
            Err(_) => {
                // Without a waitable shell there is no owned group to signal.
                session.group.release();
                return;
            }
        }
        tokio::select! {
            biased;
            () = &mut desktop_end => break,
            () = async {
                if let Some(exits) = &mut exits {
                    exits.recv().await;
                } else {
                    tokio::time::sleep(POST_EXIT_OUTPUT_IDLE).await;
                }
            } => {},
        }
    }
    match &session.desktop {
        // A GUI process can outlive its launcher and close both output pipes.
        Some(desktop) => {
            desktop.end_requested().await;
            session.group.end();
        }
        // A process that a command leaves in the background belongs to the
        // session while it holds the session's output open.
        None => tokio::select! {
            () = session.output_closed() => {},
            () = session.group.done.cancelled() => {},
        },
    }
    session.group.release();
}

#[cfg(not(unix))]
fn watch_desktop_lease(session: &Arc<LocalCommandSession>) {
    if session.desktop.is_some() {
        let session = Arc::clone(session);
        tokio::spawn(async move {
            let Some(desktop) = session.desktop.as_ref() else {
                return;
            };
            desktop.end_requested().await;
            if desktop.lease.is_cancelled() {
                session.terminate_process_tree();
            }
            session.release_desktop_processes();
        });
    }
}

struct CollectedChildOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    combined: Option<Vec<u8>>,
    status: ExitStatus,
}

#[derive(Clone, Copy)]
enum OutputCapture {
    Separate,
    Combined,
    StreamOnly,
}

async fn execute_local_command(
    shell: &ToolShell,
    request: ToolCommandRequest,
    capture: OutputCapture,
    strip_sensitive_env: bool,
    own_repository: bool,
    project_environment: Arc<[(String, String)]>,
) -> Result<CollectedChildOutput> {
    execute_local_command_stream(
        shell,
        request,
        capture,
        None,
        strip_sensitive_env,
        own_repository,
        project_environment,
    )
    .await
}

async fn execute_local_command_stream<'a>(
    shell: &ToolShell,
    request: ToolCommandRequest,
    capture: OutputCapture,
    on_output: Option<&'a mut ToolCommandOutputCallback<'a>>,
    strip_sensitive_env: bool,
    own_repository: bool,
    project_environment: Arc<[(String, String)]>,
) -> Result<CollectedChildOutput> {
    request.sandbox_permissions.require_unscoped()?;
    let mut command = shell_command(shell, &request.command, own_repository);
    if strip_sensitive_env {
        crate::runtime::privacy::strip_sensitive_env(&mut command);
    }
    // The Project's variables are set after the host's sensitive ones are
    // stripped: a Project value replaces what the process inherited, while a
    // value the session never configured stays stripped.
    for (name, value) in project_environment.iter() {
        command.env(name, value);
    }
    command
        .current_dir(local_path(&request.working_directory))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (mut child, job) = spawn_shell(shell, &mut command).context("start shell command")?;
    let mut termination_guard = ChildTerminationGuard::new(child.id(), job);
    let output = if let Some(command_timeout) = request.timeout {
        timeout(
            command_timeout,
            collect_child_output(&mut child, capture, on_output),
        )
        .await
        .with_context(|| {
            format!(
                "shell command exceeded the {} second timeout",
                command_timeout.as_secs_f64()
            )
        })??
    } else {
        collect_child_output(&mut child, capture, on_output).await?
    };
    // Match Pi's bash lifecycle: after the shell exits, a 100 ms quiet window
    // ends collection even if a deliberately backgrounded child still holds a
    // pipe. Successful completion leaves that child running; timeout or
    // cancellation keeps this guard armed and kills only the command group.
    termination_guard.disarm();
    Ok(output)
}

async fn collect_child_output<'a>(
    child: &mut Child,
    capture: OutputCapture,
    mut on_output: Option<&'a mut ToolCommandOutputCallback<'a>>,
) -> Result<CollectedChildOutput> {
    let mut stdout_reader = child
        .stdout
        .take()
        .context("capture shell command standard output")?;
    let mut stderr_reader = child
        .stderr
        .take()
        .context("capture shell command standard error")?;
    let wait = child.wait();
    tokio::pin!(wait);

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut combined = match capture {
        OutputCapture::Separate => None,
        OutputCapture::Combined => Some(Vec::new()),
        OutputCapture::StreamOnly => None,
    };
    let mut stdout_buffer = [0_u8; 8192];
    let mut stderr_buffer = [0_u8; 8192];
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut status = None;
    let mut output_idle_deadline = None;

    loop {
        if status.is_some() && !stdout_open && !stderr_open {
            break;
        }

        tokio::select! {
            result = &mut wait, if status.is_none() => {
                status = Some(result.context("wait for shell command")?);
                output_idle_deadline = Some(Instant::now() + POST_EXIT_OUTPUT_IDLE);
            }
            read = stdout_reader.read(&mut stdout_buffer), if stdout_open => {
                match read {
                    Ok(0) => stdout_open = false,
                    Ok(read) => {
                        let bytes = &stdout_buffer[..read];
                        if let Some(on_output) = on_output.as_deref_mut() {
                            on_output(bytes)?;
                        }
                        match capture {
                            OutputCapture::Separate => {
                                append_capped(&mut stdout, bytes, MAX_CAPTURED_OUTPUT_BYTES);
                            }
                            OutputCapture::Combined => append_capped(
                                combined
                                    .as_mut()
                                    .expect("combined mode allocates a merged output buffer"),
                                bytes,
                                MAX_CAPTURED_OUTPUT_BYTES,
                            ),
                            OutputCapture::StreamOnly => {}
                        }
                        if status.is_some() {
                            output_idle_deadline = Some(Instant::now() + POST_EXIT_OUTPUT_IDLE);
                        }
                    }
                    Err(error) => return Err(error).context("read shell command standard output"),
                }
            }
            read = stderr_reader.read(&mut stderr_buffer), if stderr_open => {
                match read {
                    Ok(0) => stderr_open = false,
                    Ok(read) => {
                        let bytes = &stderr_buffer[..read];
                        if let Some(on_output) = on_output.as_deref_mut() {
                            on_output(bytes)?;
                        }
                        match capture {
                            OutputCapture::Separate => {
                                append_capped(&mut stderr, bytes, MAX_CAPTURED_OUTPUT_BYTES);
                            }
                            OutputCapture::Combined => append_capped(
                                combined
                                    .as_mut()
                                    .expect("combined mode allocates a merged output buffer"),
                                bytes,
                                MAX_CAPTURED_OUTPUT_BYTES,
                            ),
                            OutputCapture::StreamOnly => {}
                        }
                        if status.is_some() {
                            output_idle_deadline = Some(Instant::now() + POST_EXIT_OUTPUT_IDLE);
                        }
                    }
                    Err(error) => return Err(error).context("read shell command standard error"),
                }
            }
            _ = wait_for_output_idle(output_idle_deadline), if status.is_some() => break,
        }
    }

    Ok(CollectedChildOutput {
        stdout,
        stderr,
        combined,
        status: status.context("shell command exited without a status")?,
    })
}

pub(super) fn append_capped(buffer: &mut Vec<u8>, bytes: &[u8], cap: usize) {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining == 0 {
        return;
    }
    buffer.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
}

async fn wait_for_output_idle(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Ends a command's processes unless disarmed on normal completion.
pub(super) struct ChildTerminationGuard {
    process_id: Option<u32>,
    job: Option<CommandJob>,
    armed: bool,
}

impl ChildTerminationGuard {
    fn new(process_id: Option<u32>, job: Option<CommandJob>) -> Self {
        Self {
            process_id,
            job,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Even when the launcher exits on its own a helper may still hold the
    /// server's stdout open. Stop the entire group as soon as either side exits.
    pub(super) async fn supervise_server(
        mut self,
        mut child: Child,
        shutdown: tokio::sync::oneshot::Receiver<()>,
    ) {
        tokio::select! {
            _ = child.wait() => {
                // A Windows PID may be reused after wait. Only the job handle
                // (or the surviving process group on Unix) is still safe.
                if cfg!(windows) {
                    self.process_id = None;
                }
            }
            _ = shutdown => {
                drop(self);
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
    }
}

impl Drop for ChildTerminationGuard {
    fn drop(&mut self) {
        if !self.armed || self.job.as_ref().is_some_and(CommandJob::terminate) {
            return;
        }
        if let Some(process_id) = self.process_id {
            terminate_process_tree(process_id);
        }
    }
}

fn terminate_child_tree(child: &mut Child) {
    if let Some(process_id) = child.id()
        && terminate_process_tree(process_id)
    {
        return;
    }
    let _ = child.start_kill();
}

#[cfg(unix)]
fn terminate_process_tree(process_id: u32) -> bool {
    let Ok(process_group_id) = i32::try_from(process_id) else {
        return false;
    };
    let Some(process_group_id) = rustix::process::Pid::from_raw(process_group_id) else {
        return false;
    };

    // Every shell is spawned into a fresh process group. Its PGID remains the
    // shell PID after the leader exits while same-group descendants remain, so
    // this targets only that command group. Descendants that deliberately leave
    // the group are outside this boundary and are not followed into other groups.
    // macOS signals group members one at a time; stopping the group first keeps
    // the shell from starting another command when a child exits during SIGKILL
    // delivery. This mirrors Pi's killProcessTree behavior.
    #[cfg(target_os = "macos")]
    let _ = rustix::process::kill_process_group(process_group_id, rustix::process::Signal::STOP);
    rustix::process::kill_process_group(process_group_id, rustix::process::Signal::KILL).is_ok()
}

/// The fallback for a command without a job (see the `windows_job` module).
#[cfg(windows)]
fn terminate_process_tree(process_id: u32) -> bool {
    use std::os::windows::process::CommandExt;

    // This is best effort: taskkill walks parent process IDs from the supplied
    // PID, which miss a Git Bash command's programs whose bash parent exited
    // after starting them, and finds nothing once the shell itself is gone.
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let executable = PathBuf::from(system_root)
        .join("System32")
        .join("taskkill.exe");
    let process_id = process_id.to_string();
    std::process::Command::new(executable)
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
        .args(["/F", "/T", "/PID", &process_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .is_ok()
}

#[cfg(not(any(unix, windows)))]
fn terminate_process_tree(_process_id: u32) -> bool {
    false
}

/// Terminate a session when its configured runtime expires. The task exits as
/// soon as the process does, so completed sessions leave no timer behind.
fn spawn_session_deadline(session: Arc<LocalCommandSession>, timeout: Duration) {
    tokio::spawn(async move {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = session.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if session.state.lock().await.exit_code.is_some() {
                return;
            }
            match timeout_at(deadline, notified).await {
                Ok(()) => {}
                Err(_) => {
                    {
                        let mut state = session.state.lock().await;
                        if state.exit_code.is_some() {
                            return;
                        }
                        state.timed_out = true;
                    }
                    session.tracker.mark_timed_out(&session.id);
                    session.terminate_process_tree();
                    return;
                }
            }
        }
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

async fn wait_for_session_termination(session: &LocalCommandSession, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let notified = session.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = session.state.lock().await;
            if state.exit_code.is_some()
                && state.readers_remaining == 0
                && !session.has_desktop_processes()
            {
                return true;
            }
        }
        if timeout_at(deadline, notified).await.is_err() {
            return false;
        }
    }
}

async fn snapshot(id: &str, session: &LocalCommandSession) -> ToolCommandSessionSnapshot {
    wait_for_exit_readers(session).await;
    let mut state = session.state.lock().await;
    let status = if state.exit_code.is_some()
        && (state.readers_remaining == 0
            || state
                .exit_observed_at
                .is_none_or(|at| Instant::now() >= at + POST_EXIT_OUTPUT_IDLE))
    {
        ToolCommandSessionStatus::Exited {
            exit_code: state.exit_code.flatten(),
        }
    } else {
        ToolCommandSessionStatus::Running
    };
    let chunks = std::mem::take(&mut state.output_chunks);
    state.stdout_bytes = 0;
    state.stderr_bytes = 0;
    let combined_capacity = chunks.iter().map(|chunk| chunk.bytes.len()).sum();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut combined_output = Vec::with_capacity(combined_capacity);
    for chunk in chunks {
        let (front, back) = chunk.bytes.as_slices();
        for part in [front, back] {
            combined_output.extend_from_slice(part);
            match chunk.stream {
                OutputStream::Stdout => stdout.extend_from_slice(part),
                OutputStream::Stderr => stderr.extend_from_slice(part),
            }
        }
    }
    let combined_output_text = state.combined_decoder.push(&combined_output);
    ToolCommandSessionSnapshot {
        id: id.to_owned(),
        stdout,
        stderr,
        combined_output: Some(combined_output),
        combined_output_text: Some(combined_output_text),
        stdout_truncated_bytes: std::mem::take(&mut state.stdout_truncated_bytes),
        stderr_truncated_bytes: std::mem::take(&mut state.stderr_truncated_bytes),
        status,
        timed_out: state.timed_out,
    }
}

/// Give the output readers a short chance to drain after the child exits. A
/// session is not finished while readers still hold buffered output, matching
/// Pi's 100 ms post-exit quiet window. The wait is bounded so a background
/// child that keeps a pipe open cannot make an exited session look running.
async fn wait_for_exit_readers(session: &LocalCommandSession) {
    loop {
        let deadline = {
            let state = session.state.lock().await;
            if state.exit_code.is_none() || state.readers_remaining == 0 {
                return;
            }
            let Some(exit_observed_at) = state.exit_observed_at else {
                return;
            };
            exit_observed_at + POST_EXIT_OUTPUT_IDLE
        };
        if Instant::now() >= deadline {
            return;
        }
        let notified = session.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = session.state.lock().await;
            if state.exit_code.is_none()
                || state.readers_remaining == 0
                || state
                    .exit_observed_at
                    .is_none_or(|at| Instant::now() >= at + POST_EXIT_OUTPUT_IDLE)
            {
                return;
            }
        }
        let _ = timeout_at(deadline, notified).await;
    }
}

/// Incremental UTF-8 decoder that keeps an incomplete trailing sequence for the
/// next read instead of replacing it with U+FFFD at a chunk boundary.
#[derive(Default)]
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut output = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    output.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        output.push_str(
                            std::str::from_utf8(&self.pending[..valid])
                                .expect("valid UTF-8 prefix"),
                        );
                    }
                    if let Some(invalid_len) = error.error_len() {
                        output.push('\u{fffd}');
                        self.pending.drain(..valid + invalid_len);
                    } else {
                        self.pending.drain(..valid);
                        break;
                    }
                }
            }
        }
        output
    }
}

fn exit_code_from_status(status: ExitStatus) -> Option<i32> {
    if let Some(code) = status.code() {
        return Some(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|signal| 128 + signal)
    }
    #[cfg(not(unix))]
    None
}

fn append_session_output(state: &mut LocalCommandSessionState, stream: OutputStream, bytes: &[u8]) {
    let (retained_bytes, truncated_bytes) = match stream {
        OutputStream::Stdout => (&mut state.stdout_bytes, &mut state.stdout_truncated_bytes),
        OutputStream::Stderr => (&mut state.stderr_bytes, &mut state.stderr_truncated_bytes),
    };
    let skipped_input = bytes.len().saturating_sub(MAX_SESSION_OUTPUT_BYTES);
    *truncated_bytes = truncated_bytes.saturating_add(skipped_input);
    let bytes = &bytes[skipped_input..];
    let overflow = retained_bytes
        .saturating_add(bytes.len())
        .saturating_sub(MAX_SESSION_OUTPUT_BYTES);
    if overflow > 0 {
        let mut remaining = overflow;
        let mut index = 0;
        while remaining > 0 && index < state.output_chunks.len() {
            if !same_output_stream(state.output_chunks[index].stream, stream) {
                index += 1;
                continue;
            }
            let chunk_len = state.output_chunks[index].bytes.len();
            let removed = remaining.min(chunk_len);
            if removed == chunk_len {
                state.output_chunks.remove(index);
            } else {
                state.output_chunks[index].bytes.drain(..removed);
                index += 1;
            }
            remaining -= removed;
        }
        *retained_bytes = retained_bytes.saturating_sub(overflow);
        *truncated_bytes = truncated_bytes.saturating_add(overflow);
    }
    *retained_bytes = retained_bytes.saturating_add(bytes.len());
    if let Some(last) = state
        .output_chunks
        .back_mut()
        .filter(|last| same_output_stream(last.stream, stream))
    {
        last.bytes.extend(bytes);
    } else {
        state.output_chunks.push_back(SessionOutputChunk {
            stream,
            bytes: VecDeque::from(bytes.to_vec()),
        });
    }
}

fn same_output_stream(left: OutputStream, right: OutputStream) -> bool {
    matches!(
        (left, right),
        (OutputStream::Stdout, OutputStream::Stdout) | (OutputStream::Stderr, OutputStream::Stderr)
    )
}

fn local_path(path: &ToolPath) -> PathBuf {
    PathBuf::from(path.as_str())
}

fn shell_command(shell: &ToolShell, command: &str, own_repository: bool) -> Command {
    let mut process = shell.command(command);
    if own_repository {
        for name in REDIRECTING_GIT_VARIABLES {
            process.env_remove(name);
        }
    }
    configure_process_group(&mut process);
    process
}

/// Spawns a shell command; on Windows, inside a job that holds every process
/// it starts (see the `windows_job` module).
fn spawn_shell(
    shell: &ToolShell,
    command: &mut Command,
) -> std::io::Result<(Child, Option<CommandJob>)> {
    #[cfg(windows)]
    {
        windows_job::spawn_in_job(command, shell.creation_flags(), false)
    }
    #[cfg(not(windows))]
    {
        let _ = shell;
        command.spawn().map(|child| (child, None))
    }
}

/// Server helpers belong to the lifetime of the connection, unlike shell
/// commands which may deliberately leave background processes running.
pub(super) fn spawn_managed_server(
    command: &mut Command,
) -> std::io::Result<(Child, ChildTerminationGuard)> {
    configure_process_group(command);
    #[cfg(windows)]
    let (child, job) = windows_job::spawn_in_job(command, 0, true)?;
    #[cfg(not(windows))]
    let (child, job) = (command.spawn()?, None);
    let guard = ChildTerminationGuard::new(child.id(), job);
    Ok((child, guard))
}

/// A job for a command a pseudoterminal started, on Windows.
fn pty_job(process_id: Option<u32>) -> Option<CommandJob> {
    #[cfg(windows)]
    {
        process_id.and_then(windows_job::job_for_process)
    }
    #[cfg(not(windows))]
    {
        let _ = process_id;
        None
    }
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.as_std_mut().process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Runs commands in the local shell but reports an offline sandbox, so a
    /// test sees what a confined command tells the model on any machine.
    pub(crate) struct ReportedSandbox {
        mode: crate::runtime::SandboxMode,
        local: LocalToolCommandExecutor,
    }

    impl ReportedSandbox {
        pub(crate) fn new(mode: crate::runtime::SandboxMode) -> Self {
            Self {
                mode,
                local: LocalToolCommandExecutor::default(),
            }
        }
    }

    impl ToolCommandExecutor for ReportedSandbox {
        fn confinement(&self) -> CommandConfinement {
            CommandConfinement::Sandbox(self.mode)
        }

        fn sandbox_network(&self) -> Option<agent_sandbox::NetworkMode> {
            Some(agent_sandbox::NetworkMode::Offline)
        }

        fn execute(&self, request: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
            self.local.execute(request)
        }

        fn start_session(
            &self,
            request: ToolCommandSessionStart,
        ) -> ToolCommandFuture<'_, ToolCommandSessionSnapshot> {
            Box::pin(async move {
                self.local.start_session(request).await.map_err(|error| {
                    crate::runtime::sandbox::SandboxStartError(error.to_string()).into()
                })
            })
        }

        fn read_session<'a>(
            &'a self,
            id: &'a str,
            wait: Duration,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            self.local.read_session(id, wait)
        }

        fn wait_session<'a>(
            &'a self,
            id: &'a str,
            wait: Duration,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            self.local.wait_session(id, wait)
        }

        fn write_session<'a>(
            &'a self,
            id: &'a str,
            input: Vec<u8>,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            self.local.write_session(id, input)
        }

        fn watch_session_completion<'a>(
            &'a self,
            id: &'a str,
            completion: ToolCommandCompletion,
        ) -> ToolCommandFuture<'a, bool> {
            self.local.watch_session_completion(id, completion)
        }

        fn has_completion_watcher(&self, id: &str) -> bool {
            self.local.has_completion_watcher(id)
        }

        fn mark_session_backgrounded(&self, id: &str) {
            self.local.mark_session_backgrounded(id);
        }

        fn discard_foreground_session(&self, id: &str) {
            self.local.discard_foreground_session(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn watched_process_checks_once_without_a_fresh_estimate() -> Result<()> {
        let queue = crate::runtime::queue::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let target = queue.background_sender().context("background input")?;
        let tracker = BackgroundProcessTracker::default();
        tracker.register("cmd-test-0", "sleep 1000", "/repo");
        let completion = ToolCommandCompletion {
            target,
            failure_note: FailureNote::default(),
            expected_wait: Some(Duration::from_secs(120)),
        };
        assert!(completion.watch(
            "cmd-test-0".to_owned(),
            tracker.clone(),
            std::future::pending::<(Option<i32>, bool)>(),
        ));
        tokio::time::advance(Duration::from_secs(119)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), queue.next_background_input())
                .await
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let first = queue.next_background_input().await;
        assert!(
            first
                .into_model_input(None, |_| None)
                .is_some_and(|input| input.text.contains("cmd-test-0")),
            "the estimate should wake the model with the process session ID"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(601), queue.next_background_input())
                .await
                .is_err(),
            "the runtime must not check again until the model supplies a new estimate"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_replacement_executor_can_watch_its_first_command_before_the_previous_exit()
    -> Result<()> {
        let queue = crate::runtime::queue::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let directory = tempfile::tempdir()?;
        let watch_command = async |executor: &LocalToolCommandExecutor| -> Result<String> {
            let started = executor
                .start_session(ToolCommandSessionStart {
                    command: "IFS= read -r line; printf '%s' \"$line\"".to_owned(),
                    working_directory: executor.working_directory(directory.path()).await?,
                    initial_wait: Duration::ZERO,
                    timeout: None,
                    tty: false,
                    sandbox_permissions: SandboxPermissions::UseDefault,
                })
                .await?;
            let completion = ToolCommandCompletion {
                target: queue.background_sender().context("background input")?,
                failure_note: FailureNote::default(),
                expected_wait: None,
            };
            assert!(
                executor
                    .watch_session_completion(&started.id, completion)
                    .await?
            );
            Ok(started.id)
        };

        let old_executor = LocalToolCommandExecutor::default();
        let old_id = watch_command(&old_executor).await?;
        let replacement = LocalToolCommandExecutor::default();
        let new_id = watch_command(&replacement).await?;
        assert_ne!(new_id, old_id);
        old_executor.reset_sessions();
        replacement
            .write_session(&new_id, b"new output\n".to_vec())
            .await?;
        let first = queue.next_background_input().await;
        let second = queue.next_background_input().await;
        assert!([first, second].into_iter().any(|input| matches!(
            input,
            BackgroundInput::ProcessCompleted { session_id, output, .. }
                if session_id == new_id && output == "new output"
        )));
        Ok(())
    }

    #[cfg(any(unix, windows))]
    async fn wait_for_session_state(
        session: &LocalCommandSession,
        ready: impl Fn(&LocalCommandSessionState) -> bool,
    ) {
        loop {
            let changed = session.notify.notified();
            {
                let state = session.state.lock().await;
                if ready(&state) {
                    return;
                }
            }
            changed.await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_handoff_keeps_a_split_utf8_sequence() -> Result<()> {
        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let started = executor
            .start_session(ToolCommandSessionStart {
                command: r"printf '\342'; IFS= read -r line; printf '\202\254'".to_owned(),
                working_directory: executor.working_directory(directory.path()).await?,
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        let id = started.id.clone();
        let session = executor.get_session(&id).await?;
        // The shell keeps the rest of the character behind a read from stdin.
        let prefix = if started.stdout.is_empty() {
            wait_for_session_state(&session, |state| {
                state.has_buffered_output() || state.exit_code.is_some()
            })
            .await;
            executor.read_session(&id, Duration::ZERO).await?
        } else {
            started
        };
        assert!(
            !prefix.stdout.is_empty(),
            "the shell did not emit the prefix"
        );
        let mut output = prefix.combined_output_text.context("foreground output")?;

        executor.mark_session_backgrounded(&id);
        let written = executor.write_session(&id, b"continue\n".to_vec()).await?;
        output.push_str(
            written
                .combined_output_text
                .as_deref()
                .context("write output")?,
        );
        wait_for_session_state(&session, |state| {
            state.exit_code.is_some() && state.readers_remaining == 0
        })
        .await;
        let final_read = executor.read_session(&id, Duration::ZERO).await?;
        output.push_str(
            final_read
                .combined_output_text
                .as_deref()
                .context("final output")?,
        );
        assert_eq!(output, "€");
        Ok(())
    }

    #[test]
    fn x11_accessibility_bus_requires_a_single_local_endpoint() {
        for (address, accepted) in [
            (
                "unix:path=/tmp/test-bus,guid=0123456789abcdef0123456789abcdef",
                true,
            ),
            ("unix:abstract=/tmp/test-bus", true),
            ("unix:path=test-bus", false),
            ("unix:abstract=", false),
            (
                "unix:path=/tmp/test-bus;tcp:host=example.org,port=1234",
                false,
            ),
            ("tcp:host=example.org,port=1234", false),
        ] {
            let launch = serde_json::from_value::<DesktopLaunch>(serde_json::json!({
                "kind": "x11",
                "display": ":91",
                "xauthority": "/tmp/Xauthority",
                "accessibilityBus": address,
            }));
            assert_eq!(launch.is_ok(), accepted, "{address}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn settling_local_process_sessions_waits_for_exit() -> Result<()> {
        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let process = executor
            .start_session(ToolCommandSessionStart {
                command: "IFS= read -r line".to_owned(),
                working_directory: executor.working_directory(directory.path()).await?,
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert_eq!(process.status, ToolCommandSessionStatus::Running);
        executor.settle_sessions().await?;
        let settled = executor.read_session(&process.id, Duration::ZERO).await?;
        assert!(matches!(
            settled.status,
            ToolCommandSessionStatus::Exited { .. }
        ));
        Ok(())
    }

    /// The shell of `server &` is gone long before the server is.
    #[cfg(unix)]
    #[tokio::test]
    async fn terminating_a_session_ends_what_its_exited_shell_left_running() -> Result<()> {
        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let started = executor
            .start_session(ToolCommandSessionStart {
                // The child waits for input from the pipe that the session holds.
                command: "cat <&0 & exit 3".to_owned(),
                working_directory: executor.working_directory(directory.path()).await?,
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        let session = executor.get_session(&started.id).await?;
        wait_for_session_state(&session, |state| state.exit_code.is_some()).await;
        assert_eq!(session.state.lock().await.exit_code, Some(Some(3)));

        executor.terminate_session(&started.id).await?;
        assert_eq!(
            session.state.lock().await.readers_remaining,
            0,
            "a background process still holds the output"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_revoking_desktop_kills_the_process_group_after_the_launcher_exits() -> Result<()>
    {
        use std::os::unix::process::ExitStatusExt;

        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let working_directory = executor.working_directory(directory.path()).await?;
        let desktop = DesktopLaunch::X11 {
            display: ":91".to_owned(),
            xauthority: directory.path().join("Xauthority"),
            accessibility_bus: None,
        };
        let lease = CancellationToken::new();
        let launcher = executor
            .start_session_with_desktop(
                ToolCommandSessionStart {
                    command: "IFS= read -r line".to_owned(),
                    working_directory: working_directory.clone(),
                    initial_wait: Duration::ZERO,
                    timeout: None,
                    tty: false,
                    sandbox_permissions: SandboxPermissions::UseDefault,
                },
                Some((&desktop, &lease)),
            )
            .await?;
        let session = executor.get_session(&launcher.id).await?;
        let process_group = i32::try_from(session.process_id.context("desktop launcher PID")?)?;
        // Keep a wait handle to a real member of the launcher's process group.
        let mut member = Command::new("cat")
            .process_group(process_group)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        executor
            .write_session(&launcher.id, b"exit\n".to_vec())
            .await?;
        wait_for_session_state(&session, |state| {
            state.exit_code.is_some() && state.readers_remaining == 0
        })
        .await;
        assert_eq!(
            executor
                .read_session(&launcher.id, Duration::ZERO)
                .await?
                .status,
            ToolCommandSessionStatus::Exited { exit_code: Some(0) }
        );

        // Another command prunes exited sessions with drained pipes. Desktop
        // cleanup must still own the launcher and its descendants afterward.
        executor
            .start_session(ToolCommandSessionStart {
                command: "exit 0".to_owned(),
                working_directory,
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert!(member.try_wait()?.is_none());
        lease.cancel();
        executor.settle_sessions().await?;
        // Closing stdin lets the child exit normally if the executor missed it.
        drop(member.stdin.take());
        assert_eq!(member.wait().await?.signal(), Some(libc::SIGKILL));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signal_termination_uses_the_shell_exit_code_convention() -> Result<()> {
        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let output = executor
            .execute(ToolCommandRequest {
                command: "kill -TERM $$".to_owned(),
                working_directory: ToolPath::new(directory.path().to_string_lossy().into_owned()),
                timeout: None,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert_eq!(output.exit_code, Some(143));
        Ok(())
    }

    /// The local executor runs commands in the shell that the tool
    /// descriptions and the system prompt name, in the working directory.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_commands_run_in_the_shell_the_model_is_told_about() -> Result<()> {
        use crate::runtime::tool_shell::ToolShellKind;

        let kind = tool_shell().kind();
        let command = match kind {
            ToolShellKind::WindowsBash => "echo \"bash:${BASH_VERSION%%.*}\" && cat marker.txt",
            ToolShellKind::WindowsPowerShell => {
                "Write-Output \"powershell:$($PSVersionTable.PSEdition)\"; Get-Content marker.txt"
            }
            ToolShellKind::UnixBash => panic!("Windows resolved Unix bash"),
        };
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("marker.txt"),
            "in the working directory\n",
        )?;
        let output = LocalToolCommandExecutor::default()
            .execute(ToolCommandRequest {
                command: command.to_owned(),
                working_directory: ToolPath::new(directory.path().to_string_lossy().into_owned()),
                timeout: Some(Duration::from_secs(60)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.exit_code,
            Some(0),
            "stdout {stdout:?}, stderr {stderr:?}"
        );
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        match kind {
            ToolShellKind::WindowsBash => {
                let version = lines[0].strip_prefix("bash:").unwrap_or_default();
                assert!(version.parse::<u32>().is_ok(), "{stdout:?}");
            }
            _ => assert_eq!(lines[0], "powershell:Desktop", "{stdout:?}"),
        }
        assert_eq!(lines[1], "in the working directory", "{stdout:?}");
        Ok(())
    }

    /// Git Bash writes UTF-8, which the executor decodes as such.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_bash_output_is_utf8() -> Result<()> {
        if tool_shell().kind() != crate::runtime::tool_shell::ToolShellKind::WindowsBash {
            return Ok(());
        }
        let directory = tempfile::tempdir()?;
        let output = LocalToolCommandExecutor::default()
            .execute(ToolCommandRequest {
                command: "echo 中文 €".to_owned(),
                working_directory: ToolPath::new(directory.path().to_string_lossy().into_owned()),
                timeout: Some(Duration::from_secs(60)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert_eq!(String::from_utf8(output.stdout)?.trim(), "中文 €");
        Ok(())
    }

    /// TTY sessions start the same shell through the PTY.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_tty_session_runs_the_tool_shell() -> Result<()> {
        use crate::runtime::tool_shell::ToolShellKind;

        let command = match tool_shell().kind() {
            ToolShellKind::WindowsBash => "echo \"tty:${BASH_VERSION%%.*}\"",
            _ => "Write-Output \"tty:$($PSVersionTable.PSEdition)\"",
        };
        let executor = LocalToolCommandExecutor::default();
        let directory = tempfile::tempdir()?;
        let started = executor
            .start_session(ToolCommandSessionStart {
                command: command.to_owned(),
                working_directory: ToolPath::new(directory.path().to_string_lossy().into_owned()),
                initial_wait: Duration::ZERO,
                timeout: Some(Duration::from_secs(60)),
                tty: true,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        let session = executor.get_session(&started.id).await?;
        // ConPTY may emit terminal setup sequences before the shell writes its output.
        wait_for_session_state(&session, |state| {
            state.exit_code.is_some() && state.readers_remaining == 0
        })
        .await;
        let finished = executor.read_session(&started.id, Duration::ZERO).await?;
        let mut text = started.combined_output_text.unwrap_or_default();
        text.push_str(finished.combined_output_text.as_deref().unwrap_or_default());
        assert_eq!(
            finished.status,
            ToolCommandSessionStatus::Exited { exit_code: Some(0) },
            "tty output was {text:?}"
        );
        let expected = match tool_shell().kind() {
            ToolShellKind::WindowsBash => "tty:",
            _ => "tty:Desktop",
        };
        assert!(text.contains(expected), "tty output was {text:?}");
        Ok(())
    }
}
