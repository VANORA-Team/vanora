//! OS sandbox backend for the command execution boundary.
//!
//! Commands are executed through the portable [`agent_sandbox::Sandbox`]
//! facade. The selected platform backend is an implementation detail of that
//! upstream crate; this module never names Linux or Windows types.
//!
//! The executor is deliberately separate from
//! [`crate::tool_command::LocalToolCommandExecutor`]: when the sandbox is
//! disabled or configured for `danger-full-access` it refuses to run instead
//! of silently falling back to an unsandboxed process.
#![allow(dead_code)]

pub mod admin;
mod runtime;
mod windows;

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use agent_sandbox::{
    Command, HostError, HostErrorStage, NetworkMode, Sandbox, SandboxConfig, SandboxEvent,
    WorkloadHandle,
};
use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use crate::{
    tool_command::{
        DesktopLaunch, SandboxPermissions, ToolCommandCompletion, ToolCommandExecutor,
        ToolCommandFuture, ToolCommandOutput, ToolCommandOutputCallback, ToolCommandRequest,
        ToolCommandSessionSnapshot, ToolCommandSessionStart, ToolCommandSessionStatus,
    },
    tool_fs::ToolPath,
};

const SETTINGS_FILE_NAME: &str = "sandbox.json";
/// Retained output per stream for a persistent session.
const MAX_SESSION_OUTPUT_BYTES: usize = 512 * 1024;
/// How long `terminate_session` waits for the worker to report the end.
const SESSION_TERMINATE_WAIT: Duration = Duration::from_secs(1);
/// How long a write may wait for the session worker to reach its input check.
const SESSION_WRITE_WAIT: Duration = Duration::from_secs(1);

use crate::permissions::SandboxMode;
use runtime::Overrides;

/// `~/.vanora/sandbox.json` as read by this executor.
///
/// The sandbox runner reads the same file for `toolRoots`; the other fields
/// choose the mode and network policy of the sessions this executor starts.
/// The Windows-only fields name the broker service that [`admin`] installs;
/// each has an environment override and a default.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SandboxSettings {
    pub enabled: bool,
    pub mode: SandboxMode,
    pub network_access: bool,
    pub runner_path: Option<PathBuf>,
    /// Folders whose tools sandboxed commands may run. On Linux the runner
    /// mounts them read-only; on Windows the sandbox account is granted
    /// read/execute on them by `vanora sandbox sync`.
    pub tool_roots: Vec<String>,
    /// The machine-managed provisioning folder
    /// (`VANORA_SANDBOX_INSTALL_ROOT`), `C:\ProgramData\Vanora\Sandbox` by
    /// default.
    pub install_root: Option<PathBuf>,
    /// The broker's control pipe (`VANORA_SANDBOX_PIPE`).
    pub pipe_name: Option<String>,
    /// The broker service (`VANORA_SANDBOX_SERVICE`).
    pub service_name: Option<String>,
    /// Folders whose Git repositories sandboxed Git may use on Windows,
    /// where it runs as an account that does not own them. Trusting a folder
    /// lets sandboxed Git run its repositories' hooks and configuration.
    pub git_trusted_folders: Vec<PathBuf>,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: SandboxMode::WorkspaceWrite,
            network_access: false,
            runner_path: None,
            tool_roots: Vec::new(),
            install_root: None,
            pipe_name: None,
            service_name: None,
            git_trusted_folders: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct SandboxPaths {
    config_file: PathBuf,
    legacy_config_file: PathBuf,
    /// Vanora's agent folder, which holds the downloaded runtime and the
    /// install and tool-root records.
    agent_dir: PathBuf,
    home: PathBuf,
}

impl SandboxPaths {
    fn from_environment() -> Result<Self> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// Locates the settings files from the environment variables `var`
    /// returns. The home folder is `HOME`, or `USERPROFILE` when `HOME` is
    /// unset, as for Vanora's other user files: Windows shells other than Git
    /// Bash do not set `HOME`.
    fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let home = var("HOME")
            .or_else(|| var("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .context(
                "HOME or USERPROFILE must be an absolute path to locate Vanora sandbox settings",
            )?;
        let vanora_dir = home.join(".vanora");
        let agent_dir = var("VANORA_AGENT_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| vanora_dir.join("agent"));
        Ok(Self {
            config_file: vanora_dir.join(SETTINGS_FILE_NAME),
            legacy_config_file: agent_dir.join(SETTINGS_FILE_NAME),
            agent_dir,
            home,
        })
    }
}

impl SandboxSettings {
    /// Loads the primary settings file, then the legacy agent-directory one.
    /// A missing file yields defaults; the returned path is the file the
    /// sandbox backend should read for `toolRoots`.
    pub fn load() -> Result<(Self, PathBuf)> {
        Self::load_from_paths(&SandboxPaths::from_environment()?)
    }

    fn load_from_paths(paths: &SandboxPaths) -> Result<(Self, PathBuf)> {
        for candidate in [&paths.config_file, &paths.legacy_config_file] {
            match std::fs::read_to_string(candidate) {
                Ok(text) => {
                    let settings = serde_json::from_str(&text).with_context(|| {
                        format!("invalid sandbox settings in {}", candidate.display())
                    })?;
                    return Ok((settings, candidate.clone()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot read sandbox settings {}", candidate.display())
                    });
                }
            }
        }
        Ok((Self::default(), paths.config_file.clone()))
    }
}

/// Everything the executor needs to build a sandbox host for one workspace.
///
/// The executor keeps this value immutable; `isolated_for` clones it with a
/// child workspace root and shares the same settings and runner.
#[derive(Clone, Debug)]
pub struct SandboxExecutorConfig {
    pub workspace_root: PathBuf,
    pub settings: SandboxSettings,
    pub runner: Option<PathBuf>,
    /// Repositories sandboxed Git may use although it does not run as their
    /// owner (git's `safe.directory`), as the sandbox expects them: absolute,
    /// with `/` separators.
    pub git_safe_directories: Vec<String>,
}

impl SandboxExecutorConfig {
    pub fn from_environment(workspace_root: impl Into<PathBuf>) -> Result<Self> {
        let (settings, _) = SandboxSettings::load()?;
        Ok(Self::from_settings(
            workspace_root.into(),
            settings,
            &Overrides::from_environment(),
            runtime::executable_directory().as_deref(),
        ))
    }

    fn from_settings(
        workspace_root: PathBuf,
        mut settings: SandboxSettings,
        overrides: &Overrides,
        exe_dir: Option<&Path>,
    ) -> Self {
        let runner = if cfg!(target_os = "linux") {
            overrides.linux_runner(&settings, exe_dir)
        } else {
            None
        };
        let git_safe_directories = if cfg!(windows) {
            settings.pipe_name = Some(overrides.pipe_name(&settings));
            trusted_git_safe_directories(&workspace_root, &settings.git_trusted_folders)
        } else {
            Vec::new()
        };
        Self {
            workspace_root,
            settings,
            runner,
            git_safe_directories,
        }
    }

    fn sdk_config(&self, mode: SandboxMode) -> Result<SandboxConfig> {
        if !self.workspace_root.is_absolute() {
            bail!(
                "sandbox workspace must be an absolute path: {}",
                self.workspace_root.display()
            );
        }
        self.ensure_enabled()?;
        if mode == SandboxMode::DangerFullAccess {
            bail!(
                "sandbox mode `danger-full-access` does not isolate commands; use the local command executor instead"
            );
        }
        let mut config = SandboxConfig::new(sandbox_path(&self.workspace_root))
            .read_only(mode == SandboxMode::ReadOnly);
        if let Some(runner) = &self.runner {
            config = config.runner(runner);
        }
        if let Some(pipe) = &self.settings.pipe_name {
            config = config.broker_pipe(pipe);
        }
        Ok(config)
    }

    fn ensure_enabled(&self) -> Result<()> {
        match self.settings.enabled {
            true => Ok(()),
            false => bail!("the sandbox is disabled; use the local command executor instead"),
        }
    }
}

/// Command executor backed by the OS sandbox.
pub struct SandboxCommandExecutor {
    config: Arc<SandboxExecutorConfig>,
    /// The mode new commands run under. Switching it leaves running sessions alone: a
    /// process that already started keeps the confinement it was given.
    mode: Arc<StdMutex<SandboxMode>>,
    sessions: Arc<StdMutex<HashMap<String, Arc<SandboxSession>>>>,
    next_session_id: AtomicU64,
    /// Used only for calls that passed the approval gate and requested
    /// escalation. A sandbox that cannot be built never selects this executor
    /// in the first place.
    local: Arc<dyn ToolCommandExecutor>,
}

impl SandboxCommandExecutor {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Result<Self> {
        Self::with_config(SandboxExecutorConfig::from_environment(workspace_root)?)
    }

    pub fn with_config(config: SandboxExecutorConfig) -> Result<Self> {
        // Probe the platform backend once so a missing runner or unavailable
        // sandbox falls back to the local executor at session construction.
        build_sandbox(&config, config.settings.mode)?;
        Ok(Self {
            mode: Arc::new(StdMutex::new(config.settings.mode)),
            config: Arc::new(config),
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            next_session_id: AtomicU64::new(0),
            local: Arc::new(crate::tool_command::LocalToolCommandExecutor::default()),
        })
    }

    fn current_mode(&self) -> SandboxMode {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session(&self, id: &str) -> Result<Arc<SandboxSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
            .with_context(|| format!("unknown or expired command session {id:?}"))
    }

    fn cancel_all_sessions(&self) {
        let sessions = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *sessions)
        };
        for session in sessions.values() {
            session.cancel();
        }
    }
}

impl std::fmt::Debug for SandboxCommandExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SandboxCommandExecutor")
            .field("workspace_root", &self.config.workspace_root)
            .finish_non_exhaustive()
    }
}

impl Drop for SandboxCommandExecutor {
    fn drop(&mut self) {
        self.cancel_all_sessions();
        self.local.reset_sessions();
    }
}

impl ToolCommandExecutor for SandboxCommandExecutor {
    fn for_workflow_step(
        &self,
        root: &Path,
        mode: SandboxMode,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        let mut config = (*self.config).clone();
        config.workspace_root = root.to_path_buf();
        config.settings.mode = if self.current_mode() == SandboxMode::ReadOnly {
            SandboxMode::ReadOnly
        } else {
            mode
        };
        config
            .git_safe_directories
            .retain(|directory| root.starts_with(Path::new(directory)));
        Ok(Arc::new(Self::with_config(config)?))
    }

    fn isolated_for(
        &self,
        local_root: &Path,
        git_checkout: &Path,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        let mut config = (*self.config).clone();
        config.workspace_root = local_root.to_path_buf();
        // Vanora cloned this repository for the subagent, and the sandbox
        // keeps its Git directory read-only or out of view, so its
        // configuration is Vanora's. On Windows sandboxed commands run as
        // another account, and Git refuses a repository that account does
        // not own unless it is a safe directory.
        config.git_safe_directories = vec![git_safe_directory(git_checkout)];
        let child = Self::with_config(config)?;
        Ok(Arc::new(child))
    }

    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        if request.sandbox_permissions != SandboxPermissions::UseDefault {
            return self.local.execute(request);
        }
        let config = Arc::clone(&self.config);
        let mode = self.current_mode();
        Box::pin(async move {
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let output = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    mode,
                    &request,
                    OneShotCapture::Separate,
                    &worker_stop,
                )
            })
            .await
            .context("sandbox command task failed")??;
            Ok(ToolCommandOutput {
                stdout: output.stdout,
                stderr: output.stderr,
                exit_code: output.exit_code,
            })
        })
    }

    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        if request.sandbox_permissions != SandboxPermissions::UseDefault {
            return self.local.execute_combined(request);
        }
        let config = Arc::clone(&self.config);
        let mode = self.current_mode();
        Box::pin(async move {
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let output = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    mode,
                    &request,
                    OneShotCapture::Combined,
                    &worker_stop,
                )
            })
            .await
            .context("sandbox command task failed")??;
            Ok((output.combined.unwrap_or_default(), output.exit_code))
        })
    }

    fn execute_combined_stream<'a>(
        &'a self,
        request: ToolCommandRequest,
        on_output: &'a mut ToolCommandOutputCallback<'a>,
    ) -> ToolCommandFuture<'a, Option<i32>> {
        if request.sandbox_permissions != SandboxPermissions::UseDefault {
            return self.local.execute_combined_stream(request, on_output);
        }
        let config = Arc::clone(&self.config);
        let mode = self.current_mode();
        Box::pin(async move {
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let worker = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    mode,
                    &request,
                    OneShotCapture::Stream { sender },
                    &worker_stop,
                )
            });
            let mut callback_error = None;
            while let Some(bytes) = receiver.recv().await {
                if let Err(error) = on_output(&bytes) {
                    stop.stop();
                    callback_error = Some(error);
                    break;
                }
            }
            drop(receiver);
            let result = worker.await.context("sandbox command task failed")?;
            if let Some(error) = callback_error {
                return Err(error);
            }
            result.map(|output| output.exit_code)
        })
    }

    fn start_session<'a>(
        &'a self,
        request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if request.sandbox_permissions != SandboxPermissions::UseDefault {
            return self.local.start_session(request);
        }
        Box::pin(async move {
            let id = format!(
                "sbx-{}-{}",
                std::process::id(),
                self.next_session_id.fetch_add(1, Ordering::Relaxed)
            );
            let config = Arc::clone(&self.config);
            let shared = Arc::new(SandboxSessionShared::new());
            let worker_shared = Arc::clone(&shared);
            let (input, input_rx) = mpsc::unbounded_channel();
            let command = request.command.clone();
            let working_directory = request.working_directory.clone();
            let tty = request.tty;
            let timeout = request.timeout;
            let mode = self.current_mode();
            let session = tokio::task::spawn_blocking(move || -> Result<SandboxSession> {
                let sandbox = build_sandbox(&config, mode)?;
                let command = sandbox_command(&config, &command, &working_directory, tty, timeout);
                let handle = sandbox.run(&command).map_err(start_error)?;
                let worker = spawn_session_worker(handle, worker_shared, input_rx)?;
                Ok(SandboxSession {
                    _sandbox: sandbox,
                    shared,
                    input,
                    worker: StdMutex::new(Some(worker)),
                })
            })
            .await
            .context("sandbox session task failed")??;
            let session = Arc::new(session);
            self.sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.clone(), Arc::clone(&session));
            let mut guard = StartedSandboxSessionGuard {
                id: id.clone(),
                session: Arc::clone(&session),
                sessions: Arc::clone(&self.sessions),
                armed: true,
            };
            let snapshot = session
                .shared
                .snapshot_after(&id, request.initial_wait)
                .await;
            guard.armed = false;
            Ok(snapshot)
        })
    }

    fn start_session_with_desktop<'a>(
        &'a self,
        request: ToolCommandSessionStart,
        desktop: Option<(&'a DesktopLaunch, &'a crate::CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if desktop.is_none() {
            return self.start_session(request);
        }
        if request.sandbox_permissions == SandboxPermissions::RequireEscalated {
            return self.local.start_session_with_desktop(request, desktop);
        }
        Box::pin(async {
            bail!(
                "this sandbox cannot connect to the configured test desktop; an explicitly approved desktop launch is required"
            )
        })
    }

    fn session_available(&self, id: &str) -> bool {
        if id.starts_with("sbx-") {
            self.session(id).is_ok()
        } else {
            self.local.session_available(id)
        }
    }

    fn read_session<'a>(
        &'a self,
        id: &'a str,
        wait: Duration,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if !id.starts_with("sbx-") {
            return self.local.read_session(id, wait);
        }
        Box::pin(async move {
            let session = self.session(id)?;
            Ok(session.shared.snapshot_after(id, wait).await)
        })
    }

    fn write_session<'a>(
        &'a self,
        id: &'a str,
        input: Vec<u8>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if !id.starts_with("sbx-") {
            return self.local.write_session(id, input);
        }
        Box::pin(async move {
            let session = self.session(id)?;
            if session.is_finished() {
                bail!("command session {id:?} has already exited");
            }
            let (reply, response) = oneshot::channel();
            session
                .input
                .send(SessionInput::Write {
                    bytes: input,
                    reply,
                })
                .map_err(|_| anyhow!("command session {id:?} is no longer running"))?;
            let result = match tokio::time::timeout(SESSION_WRITE_WAIT, response).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => bail!("command session {id:?} ended before reading its input"),
                Err(_) => bail!("timed out writing to command session {id:?}"),
            };
            result.map_err(|message| {
                anyhow!("cannot write to the sandboxed command's standard input: {message}")
            })?;
            Ok(session.shared.snapshot(id))
        })
    }

    fn watch_session_completion<'a>(
        &'a self,
        id: &'a str,
        completion: ToolCommandCompletion,
    ) -> ToolCommandFuture<'a, bool> {
        if !id.starts_with("sbx-") {
            return self.local.watch_session_completion(id, completion);
        }
        Box::pin(async move {
            let shared = Arc::clone(&self.session(id)?.shared);
            Ok(completion.watch(id.to_owned(), async move {
                loop {
                    let changed = shared.notify.notified();
                    {
                        let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if let ToolCommandSessionStatus::Exited { exit_code } = state.status {
                            return (exit_code, state.timed_out);
                        }
                    }
                    changed.await;
                }
            }))
        })
    }

    fn terminate_session<'a>(
        &'a self,
        id: &'a str,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if !id.starts_with("sbx-") {
            return self.local.terminate_session(id);
        }
        Box::pin(async move {
            let session = self.session(id)?;
            if !session.is_finished() {
                session.cancel();
            }
            session.wait_for_worker().await;
            Ok(session.shared.snapshot(id))
        })
    }

    fn confinement(&self) -> crate::tool_command::CommandConfinement {
        crate::tool_command::CommandConfinement::Sandbox(self.current_mode())
    }

    fn set_sandbox_mode(&self, mode: SandboxMode) -> bool {
        // `danger-full-access` is not a sandbox: the caller has to swap in the local
        // executor, which ends the running sessions.
        if mode == SandboxMode::DangerFullAccess {
            return false;
        }
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner) = mode;
        true
    }

    fn reset_sessions(&self) {
        self.cancel_all_sessions();
        self.local.reset_sessions();
    }

    fn settle_sessions(&self) -> ToolCommandFuture<'_, ()> {
        Box::pin(async {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for session in &sessions {
                session.cancel();
            }
            let (local, _) = tokio::join!(
                self.local.settle_sessions(),
                futures_util::future::join_all(
                    sessions.iter().map(|session| session.wait_for_worker()),
                ),
            );
            local?;
            anyhow::ensure!(
                sessions.iter().all(|session| session.is_finished()),
                "a Host task process did not terminate before the checkout was captured"
            );
            Ok(())
        })
    }
}

fn build_sandbox(config: &SandboxExecutorConfig, mode: SandboxMode) -> Result<Sandbox> {
    Sandbox::open(config.sdk_config(mode)?)
        .map_err(|error| host_error("cannot open the OS sandbox", error))
}

fn sandbox_command(
    config: &SandboxExecutorConfig,
    command: &str,
    working_directory: &ToolPath,
    tty: bool,
    timeout: Option<Duration>,
) -> Command {
    let mut command = sandbox_shell_command(command)
        .cwd(sandbox_path(Path::new(working_directory.as_str())))
        .tty(tty)
        .network(if config.settings.network_access {
            NetworkMode::Unrestricted
        } else {
            NetworkMode::Offline
        })
        .git_safe_directories(config.git_safe_directories.iter().cloned());
    if tty {
        command = command.env("TERM", "xterm-256color");
    }
    if cfg!(windows)
        && let Some(home) = home_dir()
        && let Some(rustup_home) = windows::rustup_home_for(
            std::env::var_os("RUSTUP_HOME").as_deref(),
            &home,
            &config.settings.tool_roots,
        )
    {
        command = command.env("RUSTUP_HOME", rustup_home.to_string_lossy());
    }
    if let Some(timeout) = timeout {
        command = command.timeout(timeout);
    }
    command
}

/// The shell tool the sandbox registers for Git Bash on Windows.
const SANDBOX_BASH: &str = "bash";

/// `script` in the shell that the tool descriptions and the system prompt
/// name ([`crate::tool_shell`]), so the model's syntax matches the shell that
/// runs it whether or not the command is sandboxed.
///
/// The sandbox's default shell is bash on Unix but PowerShell on Windows, so
/// a Git Bash session asks the sandbox for its registered bash, with the
/// script in the form the MSYS2 runtime reads back unchanged.
fn sandbox_shell_command(script: &str) -> Command {
    if crate::tool_shell::tool_shell().sandbox_needs_bash() {
        Command::shell_with(SANDBOX_BASH, crate::tool_shell::msys_argument(script))
    } else {
        Command::shell(script)
    }
}

/// Why a sandboxed command did not start.
fn start_error(error: HostError) -> anyhow::Error {
    if error.stage == HostErrorStage::ToolNotFound
        && crate::tool_shell::tool_shell().sandbox_needs_bash()
    {
        return anyhow!(
            "cannot start the sandboxed command: shell commands here run in Git Bash, which the installed sandbox has not registered. The sandbox registers the Git Bash it finds when it is provisioned, from a Git for Windows installed for all users or on PATH; install it that way and run `vanora sandbox reinstall` ({error})"
        );
    }
    host_error("cannot start the sandboxed command", error)
}

/// The user's home folder: `HOME`, or `USERPROFILE` when it is unset.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// The `safe.directory` values for the repository that contains `workspace`
/// when it lies in one of `trusted` folders, and none otherwise.
///
/// On Windows sandboxed commands run as another account, and Git refuses a
/// repository that account does not own unless it is a safe directory.
fn trusted_git_safe_directories(workspace: &Path, trusted: &[PathBuf]) -> Vec<String> {
    let workspace = sandbox_path(workspace);
    let Some(root) = windows::git_worktree_root(&workspace) else {
        return Vec::new();
    };
    if trusted
        .iter()
        .any(|folder| windows::path_is_within(&root, folder))
    {
        windows::git_safe_directories(&root)
    } else {
        Vec::new()
    }
}

/// `path` as the sandbox accepts it.
///
/// On Windows, `canonicalize` spells paths in the verbatim form
/// `\\?\C:\repo`, and the session's tool directory is canonicalized. The
/// Windows sandbox refuses verbatim paths as device paths, so opening the
/// workspace or running a command in it would fail and Vanora would fall back
/// to running commands unsandboxed. The prefix of a drive-letter path is
/// dropped whenever the plain form names the same file; other paths, such as
/// network shares (`\\?\UNC\...`), and every path elsewhere are unchanged.
fn sandbox_path(path: &Path) -> PathBuf {
    dunce::simplified(path).to_path_buf()
}

/// `path` as a `safe.directory` value. Git compares it with the
/// repository's path as Git spells it, which on Windows uses `/`.
fn git_safe_directory(path: &Path) -> String {
    let path = sandbox_path(path);
    let path = path.to_string_lossy();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}

fn host_error(context: &str, error: HostError) -> anyhow::Error {
    anyhow!("{context}: {error}")
}

/// A workload's exit code as a process's. Windows exit codes are 32-bit
/// values such as `0xC0000005` for an access violation, which read as
/// negative numbers, as `std::process::ExitStatus::code` reads them.
fn exit_code_from_u32(code: Option<u32>) -> Option<i32> {
    code.map(|code| code as i32)
}

/// Asks a one-shot command's worker to stop when the command's future is
/// dropped, as when the user cancels it, so a command that prints nothing
/// does not keep running in the sandbox until it exits by itself.
struct StopOnDrop {
    stop: Arc<AtomicBool>,
}

impl StopOnDrop {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The flag the worker checks.
    fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.stop();
    }
}

enum OneShotCapture {
    Separate,
    Combined,
    Stream {
        sender: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    },
}

struct OneShotOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    combined: Option<Vec<u8>>,
    exit_code: Option<i32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SandboxStream {
    Stdout,
    Stderr,
}

struct OneShotSink {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    combined: Option<Vec<u8>>,
}

impl OneShotSink {
    fn new(capture: &OneShotCapture) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            combined: matches!(capture, OneShotCapture::Combined).then(Vec::new),
        }
    }

    fn push(
        &mut self,
        capture: &OneShotCapture,
        stream: SandboxStream,
        bytes: Vec<u8>,
    ) -> Result<bool> {
        if bytes.is_empty() {
            return Ok(true);
        }
        match capture {
            OneShotCapture::Separate => match stream {
                SandboxStream::Stdout => self.stdout.extend_from_slice(&bytes),
                SandboxStream::Stderr => self.stderr.extend_from_slice(&bytes),
            },
            OneShotCapture::Combined => {
                if let Some(combined) = &mut self.combined {
                    combined.extend_from_slice(&bytes);
                }
            }
            OneShotCapture::Stream { sender } => {
                if sender.send(bytes).is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Runs one command in the sandbox until it exits, or until `stop` is set.
/// The loop sees `stop` between events; the Windows broker reports at least
/// one every half second, even when the command prints nothing.
fn run_one_shot(
    config: &SandboxExecutorConfig,
    mode: SandboxMode,
    request: &ToolCommandRequest,
    capture: OneShotCapture,
    stop: &AtomicBool,
) -> Result<OneShotOutput> {
    let sandbox = build_sandbox(config, mode)?;
    let command = sandbox_command(
        config,
        &request.command,
        &request.working_directory,
        false,
        request.timeout,
    );
    let mut workload = sandbox.run(&command).map_err(start_error)?;
    let mut sink = OneShotSink::new(&capture);
    let mut exit_code = None;
    let mut stopped = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
        match workload.next_event() {
            Ok(SandboxEvent::Stdout { bytes, .. }) => {
                if !sink.push(&capture, SandboxStream::Stdout, bytes)? {
                    stopped = true;
                    break;
                }
            }
            Ok(SandboxEvent::Stderr { bytes, .. }) => {
                if !sink.push(&capture, SandboxStream::Stderr, bytes)? {
                    stopped = true;
                    break;
                }
            }
            Ok(SandboxEvent::Started { .. }) | Ok(SandboxEvent::NoEvent) => {}
            Ok(SandboxEvent::Exited { code, .. }) => {
                exit_code = exit_code_from_u32(code);
                break;
            }
            Ok(SandboxEvent::Failed { error, .. }) => {
                let message = format!("{error}");
                let _ = sink.push(
                    &capture,
                    SandboxStream::Stderr,
                    format!("vanora-sandbox: {message}\n").into_bytes(),
                );
                let _ = workload.cancel("workload failed");
                let _ = sandbox.close();
                return Err(anyhow!("sandboxed command failed: {message}"));
            }
            Err(error) => {
                let error = host_error("sandboxed command failed", error);
                let _ = sink.push(
                    &capture,
                    SandboxStream::Stderr,
                    format!("{error}\n").into_bytes(),
                );
                let _ = workload.cancel("workload failed");
                let _ = sandbox.close();
                return Err(error);
            }
        }
    }
    if stopped {
        let _ = workload.cancel("the command was cancelled");
    }
    let _ = workload.release();
    let _ = sandbox.close();
    Ok(OneShotOutput {
        stdout: sink.stdout,
        stderr: sink.stderr,
        combined: sink.combined,
        exit_code,
    })
}

struct SessionOutputChunk {
    stream: SandboxStream,
    bytes: Vec<u8>,
}

struct SessionState {
    chunks: VecDeque<SessionOutputChunk>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_truncated: usize,
    stderr_truncated: usize,
    status: ToolCommandSessionStatus,
    timed_out: bool,
    finished: bool,
    decoder: Utf8StreamDecoder,
}

impl SessionState {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: 0,
            stderr_truncated: 0,
            status: ToolCommandSessionStatus::Running,
            timed_out: false,
            finished: false,
            decoder: Utf8StreamDecoder::default(),
        }
    }

    fn has_output(&self) -> bool {
        !self.chunks.is_empty()
    }

    fn append(&mut self, stream: SandboxStream, bytes: Vec<u8>) {
        let (retained, truncated) = match stream {
            SandboxStream::Stdout => (&mut self.stdout_bytes, &mut self.stdout_truncated),
            SandboxStream::Stderr => (&mut self.stderr_bytes, &mut self.stderr_truncated),
        };
        let skipped = bytes.len().saturating_sub(MAX_SESSION_OUTPUT_BYTES);
        *truncated = truncated.saturating_add(skipped);
        let bytes = if skipped == 0 {
            bytes
        } else {
            bytes[skipped..].to_vec()
        };
        let overflow = retained
            .saturating_add(bytes.len())
            .saturating_sub(MAX_SESSION_OUTPUT_BYTES);
        if overflow > 0 {
            let mut remaining = overflow;
            let mut index = 0;
            while remaining > 0 && index < self.chunks.len() {
                if self.chunks[index].stream != stream {
                    index += 1;
                    continue;
                }
                let chunk_len = self.chunks[index].bytes.len();
                let removed = remaining.min(chunk_len);
                if removed == chunk_len {
                    self.chunks.remove(index);
                } else {
                    self.chunks[index].bytes.drain(..removed);
                    index += 1;
                }
                remaining -= removed;
            }
            *retained = retained.saturating_sub(overflow);
            *truncated = truncated.saturating_add(overflow);
        }
        *retained = retained.saturating_add(bytes.len());
        if let Some(last) = self.chunks.back_mut().filter(|last| last.stream == stream) {
            last.bytes.extend_from_slice(&bytes);
        } else {
            self.chunks.push_back(SessionOutputChunk { stream, bytes });
        }
    }

    fn finish(&mut self, exit_code: Option<i32>, timed_out: bool) {
        self.status = ToolCommandSessionStatus::Exited { exit_code };
        self.timed_out |= timed_out;
        self.finished = true;
    }

    fn snapshot(&mut self, id: &str) -> ToolCommandSessionSnapshot {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut combined = Vec::new();
        for chunk in self.chunks.drain(..) {
            combined.extend_from_slice(&chunk.bytes);
            match chunk.stream {
                SandboxStream::Stdout => stdout.extend_from_slice(&chunk.bytes),
                SandboxStream::Stderr => stderr.extend_from_slice(&chunk.bytes),
            }
        }
        self.stdout_bytes = 0;
        self.stderr_bytes = 0;
        let combined_output_text = self.decoder.push(&combined);
        ToolCommandSessionSnapshot {
            id: id.to_owned(),
            stdout,
            stderr,
            combined_output: Some(combined),
            combined_output_text: Some(combined_output_text),
            stdout_truncated_bytes: std::mem::take(&mut self.stdout_truncated),
            stderr_truncated_bytes: std::mem::take(&mut self.stderr_truncated),
            status: self.status,
            timed_out: self.timed_out,
        }
    }
}

struct SandboxSessionShared {
    state: StdMutex<SessionState>,
    notify: tokio::sync::Notify,
}

impl SandboxSessionShared {
    fn new() -> Self {
        Self {
            state: StdMutex::new(SessionState::new()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn push(&self, stream: SandboxStream, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.append(stream, bytes);
        }
        self.notify.notify_one();
    }

    fn mark_timed_out(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .timed_out = true;
        self.notify.notify_one();
    }

    fn finish(&self, exit_code: Option<i32>, timed_out: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.finish(exit_code, timed_out);
        drop(state);
        self.notify.notify_waiters();
    }

    fn fail(&self, message: &str, timed_out: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.append(
            SandboxStream::Stderr,
            format!("vanora-sandbox: {message}\n").into_bytes(),
        );
        state.finish(None, timed_out);
        drop(state);
        self.notify.notify_waiters();
    }

    fn is_finished(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished
    }

    fn snapshot(&self, id: &str) -> ToolCommandSessionSnapshot {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot(id)
    }

    async fn snapshot_after(&self, id: &str, wait: Duration) -> ToolCommandSessionSnapshot {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let changed = self.notify.notified();
            {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.has_output() || state.finished || wait.is_zero() {
                    drop(state);
                    return self.snapshot(id);
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return self.snapshot(id);
            }
            if tokio::time::timeout(remaining, changed).await.is_err() {
                return self.snapshot(id);
            }
        }
    }
}

enum SessionInput {
    Write {
        bytes: Vec<u8>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Cancel,
}

struct SandboxSession {
    /// Keeps the sandbox host (and therefore the engine and PTY master) alive
    /// for as long as the session table holds this session.
    _sandbox: Sandbox,
    shared: Arc<SandboxSessionShared>,
    input: mpsc::UnboundedSender<SessionInput>,
    worker: StdMutex<Option<JoinHandle<()>>>,
}

impl SandboxSession {
    fn is_finished(&self) -> bool {
        self.shared.is_finished()
    }

    fn cancel(&self) {
        if self.is_finished() {
            return;
        }
        let _ = self.input.send(SessionInput::Cancel);
    }

    async fn wait_for_worker(&self) {
        let worker = {
            let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
            worker.take()
        };
        let Some(worker) = worker else {
            return;
        };
        let deadline = tokio::time::Instant::now() + SESSION_TERMINATE_WAIT;
        while !worker.is_finished() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !worker.is_finished() {
            // The worker owns its handle and releases the workload when it
            // stops; do not block the caller on a stuck runner.
            return;
        }
        let _ = tokio::task::spawn_blocking(move || {
            let _ = worker.join();
        })
        .await;
    }
}

struct StartedSandboxSessionGuard {
    id: String,
    session: Arc<SandboxSession>,
    sessions: Arc<StdMutex<HashMap<String, Arc<SandboxSession>>>>,
    armed: bool,
}

impl Drop for StartedSandboxSessionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.session.cancel();
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if sessions
                .get(&self.id)
                .is_some_and(|session| Arc::ptr_eq(session, &self.session))
            {
                sessions.remove(&self.id);
            }
        }
    }
}

fn spawn_session_worker(
    mut handle: WorkloadHandle,
    shared: Arc<SandboxSessionShared>,
    mut input: mpsc::UnboundedReceiver<SessionInput>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("vanora-sandbox-session".to_owned())
        .spawn(move || {
            loop {
                while let Ok(request) = input.try_recv() {
                    match request {
                        SessionInput::Write { bytes, reply } => {
                            let result = handle
                                .write_stdin(&bytes)
                                .map_err(|error| error.to_string());
                            let _ = reply.send(result);
                        }
                        SessionInput::Cancel => {
                            let _ = handle.cancel("sandbox session cancelled");
                        }
                    }
                }
                match handle.next_event() {
                    Ok(SandboxEvent::Stdout { bytes, .. }) => {
                        shared.push(SandboxStream::Stdout, bytes);
                    }
                    Ok(SandboxEvent::Stderr { bytes, .. }) => {
                        shared.push(SandboxStream::Stderr, bytes);
                    }
                    Ok(SandboxEvent::Started { .. }) | Ok(SandboxEvent::NoEvent) => {}
                    Ok(SandboxEvent::Exited { code, .. }) => {
                        shared.finish(exit_code_from_u32(code), false);
                        break;
                    }
                    Ok(SandboxEvent::Failed { error, .. }) => {
                        let timed_out = error.message.contains("timed out");
                        shared.fail(&format!("{error}"), timed_out);
                        break;
                    }
                    Err(error) if error.stage == HostErrorStage::Timeout => {
                        shared.mark_timed_out();
                    }
                    Err(error) => {
                        shared.fail(&format!("{error}"), false);
                        break;
                    }
                }
            }
            while let Ok(request) = input.try_recv() {
                if let SessionInput::Write { reply, .. } = request {
                    let _ = reply.send(Err("command session ended".to_owned()));
                }
            }
            let _ = handle.release();
        })
        .context("spawn the sandbox session worker")
}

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

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn real_runner_path() -> Option<PathBuf> {
    let runner = find_test_runner();
    let Some(runner) = runner else {
        eprintln!(
            "skipping: linux-sandbox-runner not found; set VANORA_SANDBOX_RUNNER or build it"
        );
        return None;
    };
    let config =
        SandboxConfig::new(std::env::current_dir().expect("test workspace")).runner(&runner);
    match Sandbox::probe(&config) {
        Ok(_) => Some(runner),
        Err(error) if error.stage == HostErrorStage::BrokerUnavailable => {
            eprintln!("skipping: {error}");
            None
        }
        Err(error) => panic!("probe the test sandbox: {error}"),
    }
}

#[cfg(all(test, target_os = "linux"))]
fn find_test_runner() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VANORA_SANDBOX_RUNNER") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.parent()?;
    [
        workspace_root.join("crates/vanora-sandbox/target/debug/linux-sandbox-runner"),
        workspace_root.join("crates/vanora-sandbox/target/release/linux-sandbox-runner"),
        workspace_root.join("target/debug/linux-sandbox-runner"),
        workspace_root.join("target/release/linux-sandbox-runner"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::time::Instant;

    use super::*;

    fn paths_in(dir: &Path) -> SandboxPaths {
        SandboxPaths {
            config_file: dir.join(SETTINGS_FILE_NAME),
            legacy_config_file: dir.join("agent").join(SETTINGS_FILE_NAME),
            agent_dir: dir.join("agent"),
            home: dir.to_path_buf(),
        }
    }

    fn parse_settings(text: &str) -> SandboxSettings {
        serde_json::from_str(text).expect("settings parse")
    }

    #[test]
    fn settings_default_to_enabled_workspace_write_without_network() {
        let settings = parse_settings("{}");
        assert!(settings.enabled);
        assert_eq!(settings.mode, SandboxMode::WorkspaceWrite);
        assert!(!settings.network_access);
        assert_eq!(settings.runner_path, None);
        assert!(settings.tool_roots.is_empty());
    }

    #[test]
    fn settings_parse_read_only_mode_and_network_access() {
        let settings = parse_settings(r#"{"mode":"read-only","networkAccess":true}"#);
        assert_eq!(settings.mode, SandboxMode::ReadOnly);
        assert!(settings.network_access);
    }

    #[test]
    fn settings_parse_danger_full_access_mode() {
        let settings = parse_settings(r#"{"mode":"danger-full-access"}"#);
        assert_eq!(settings.mode, SandboxMode::DangerFullAccess);
    }

    #[test]
    fn settings_prefer_the_primary_file_and_fall_back_to_legacy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = paths_in(dir.path());
        std::fs::create_dir_all(paths.legacy_config_file.parent().expect("legacy parent"))?;
        std::fs::write(&paths.legacy_config_file, r#"{"enabled":false}"#)?;

        let (settings, path) = SandboxSettings::load_from_paths(&paths)?;
        assert!(!settings.enabled);
        assert_eq!(path, paths.legacy_config_file);

        std::fs::write(&paths.config_file, r#"{"enabled":true,"mode":"read-only"}"#)?;
        let (settings, path) = SandboxSettings::load_from_paths(&paths)?;
        assert!(settings.enabled);
        assert_eq!(settings.mode, SandboxMode::ReadOnly);
        assert_eq!(path, paths.config_file);
        Ok(())
    }

    #[test]
    fn settings_report_malformed_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        std::fs::write(&paths.config_file, "{not json").expect("write settings");
        let error = SandboxSettings::load_from_paths(&paths)
            .expect_err("malformed settings are rejected")
            .to_string();
        assert!(error.contains("invalid sandbox settings"), "{error}");
    }

    fn vars<'a>(set: &'a [(&'a str, &'a Path)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_os_str().to_owned())
        }
    }

    #[test]
    fn settings_are_found_under_user_profile_when_home_is_unset() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let paths = SandboxPaths::from_vars(vars(&[("USERPROFILE", profile.path())]))?;
        let vanora_dir = profile.path().join(".vanora");
        assert_eq!(paths.config_file, vanora_dir.join(SETTINGS_FILE_NAME));
        assert_eq!(
            paths.legacy_config_file,
            vanora_dir.join("agent").join(SETTINGS_FILE_NAME)
        );
        Ok(())
    }

    #[test]
    fn settings_prefer_home_over_user_profile() -> Result<()> {
        let home = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let paths = SandboxPaths::from_vars(vars(&[
            ("HOME", home.path()),
            ("USERPROFILE", profile.path()),
        ]))?;
        assert_eq!(
            paths.config_file,
            home.path().join(".vanora").join(SETTINGS_FILE_NAME)
        );
        Ok(())
    }

    #[test]
    fn settings_need_a_home_folder() {
        let error = SandboxPaths::from_vars(vars(&[]))
            .expect_err("no home folder is an error")
            .to_string();
        assert!(error.contains("USERPROFILE"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn sandbox_paths_drop_the_windows_verbatim_prefix() -> Result<()> {
        assert_eq!(
            sandbox_path(Path::new(r"\\?\C:\Repo\src")),
            Path::new(r"C:\Repo\src")
        );
        assert_eq!(git_safe_directory(Path::new(r"\\?\C:\Repo")), "C:/Repo");

        // The session's tool directory is canonicalized, which is where the
        // verbatim form comes from.
        let dir = tempfile::tempdir()?;
        let canonical = dir.path().canonicalize()?;
        assert!(
            canonical.to_string_lossy().starts_with(r"\\?\"),
            "{canonical:?}"
        );
        let plain = sandbox_path(&canonical);
        assert!(!plain.to_string_lossy().starts_with(r"\\"), "{plain:?}");
        assert!(plain.is_absolute());
        assert_eq!(plain.canonicalize()?, canonical);
        Ok(())
    }

    #[test]
    fn windows_exit_codes_read_as_the_process_reports_them() {
        assert_eq!(exit_code_from_u32(Some(3)), Some(3));
        // STATUS_ACCESS_VIOLATION, as `ExitStatus::code` reads it.
        assert_eq!(exit_code_from_u32(Some(0xC000_0005)), Some(-1_073_741_819));
        assert_eq!(exit_code_from_u32(None), None);
    }

    #[test]
    fn dropping_a_one_shot_command_asks_its_worker_to_stop() {
        let stop = StopOnDrop::new();
        let flag = stop.flag();
        assert!(!flag.load(Ordering::Relaxed));
        drop(stop);
        assert!(flag.load(Ordering::Relaxed));
    }

    /// The tool descriptions name the tool shell, so sandboxed commands run
    /// in it too. On Windows the sandbox's default shell is PowerShell, so a
    /// Git Bash session names bash.
    #[test]
    fn sandboxed_commands_run_in_the_described_shell() {
        use crate::tool_shell::{ToolShellKind, msys_argument, tool_shell};

        let script = r"printf '%s\n' 'a\\b'";
        let expected = if cfg!(windows) && tool_shell().kind() == ToolShellKind::WindowsBash {
            Command::shell_with(SANDBOX_BASH, msys_argument(script))
        } else {
            Command::shell(script)
        };
        assert_eq!(sandbox_shell_command(script), expected);
    }

    #[test]
    fn sandbox_paths_leave_plain_paths_unchanged() {
        let path = std::env::temp_dir().join("vanora-sandbox-plain");
        assert_eq!(sandbox_path(&path), path);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_runner_is_reported_by_the_constructor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = SandboxExecutorConfig {
            workspace_root: dir.path().to_path_buf(),
            settings: SandboxSettings::default(),
            runner: Some(dir.path().join("missing-linux-sandbox-runner")),
            git_safe_directories: Vec::new(),
        };
        let error = SandboxCommandExecutor::with_config(config)
            .expect_err("missing runner must fail")
            .to_string();
        assert!(error.contains("sandbox runner"), "{error}");
        assert!(error.contains("not usable"), "{error}");
    }

    #[test]
    fn disabled_sandbox_is_rejected_instead_of_running_unsandboxed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = dir.path().join("linux-sandbox-runner");
        std::fs::write(&runner, b"runner").expect("write runner");
        let config = SandboxExecutorConfig {
            workspace_root: dir.path().to_path_buf(),
            settings: SandboxSettings {
                enabled: false,
                ..SandboxSettings::default()
            },
            runner: Some(runner),
            git_safe_directories: Vec::new(),
        };
        let error = SandboxCommandExecutor::with_config(config)
            .expect_err("disabled sandbox must fail")
            .to_string();
        assert!(error.contains("disabled"), "{error}");
        assert!(error.contains("local command executor"), "{error}");
    }

    #[test]
    fn danger_full_access_is_rejected_instead_of_running_unsandboxed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = dir.path().join("linux-sandbox-runner");
        std::fs::write(&runner, b"runner").expect("write runner");
        let config = SandboxExecutorConfig {
            workspace_root: dir.path().to_path_buf(),
            settings: SandboxSettings {
                mode: SandboxMode::DangerFullAccess,
                ..SandboxSettings::default()
            },
            runner: Some(runner),
            git_safe_directories: Vec::new(),
        };
        let error = SandboxCommandExecutor::with_config(config)
            .expect_err("danger-full-access must fail")
            .to_string();
        assert!(error.contains("danger-full-access"), "{error}");
        assert!(error.contains("local command executor"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires unprivileged Linux namespaces and a built linux-sandbox-runner"]
    fn sandboxed_bash_is_authorized_without_an_approval() -> Result<()> {
        let Some(runner) = real_runner_path() else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;

        let executor = SandboxCommandExecutor::with_config(SandboxExecutorConfig {
            workspace_root: workspace.clone(),
            settings: SandboxSettings::default(),
            runner: Some(runner),
            git_safe_directories: Vec::new(),
        })?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut permissions = crate::permissions::SessionPermissions::new(
            crate::permissions::PermissionPreset::AskForApproval,
            crate::permissions::PermissionRules::empty(),
            true,
        );
        let call = crate::model::ToolCall {
            id: "call".to_owned(),
            name: "bash".to_owned(),
            input: serde_json::json!({"command": "printf sandboxed"}),
            arguments_error: None,
        };
        runtime.block_on(crate::tools::authorize(
            &call,
            &workspace,
            &mut permissions,
            None,
            &mut std::collections::HashSet::new(),
            &crate::CancellationToken::new(),
            None,
        ))?;
        let working_directory = runtime.block_on(executor.working_directory(&workspace))?;
        let output = runtime.block_on(executor.execute(ToolCommandRequest {
            command: "printf sandboxed".to_owned(),
            working_directory,
            timeout: Some(Duration::from_secs(10)),
            sandbox_permissions: SandboxPermissions::UseDefault,
        }))?;
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "sandboxed");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires unprivileged Linux namespaces and a built linux-sandbox-runner"]
    fn executes_a_command_in_a_real_linux_sandbox() -> Result<()> {
        let Some(runner) = real_runner_path() else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;
        std::fs::write(workspace.join("hello.txt"), "hello from sandbox")?;

        let executor = SandboxCommandExecutor::with_config(SandboxExecutorConfig {
            workspace_root: workspace.clone(),
            settings: SandboxSettings::default(),
            runner: Some(runner),
            git_safe_directories: Vec::new(),
        })?;
        let output = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(executor.execute(ToolCommandRequest {
                command: "pwd; cat hello.txt".to_owned(),
                working_directory: ToolPath::new(workspace.to_string_lossy().into_owned()),
                timeout: Some(Duration::from_secs(10)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            }))?;
        assert_eq!(output.exit_code, Some(0));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("hello from sandbox"), "{stdout}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires unprivileged Linux namespaces and a built linux-sandbox-runner"]
    fn runs_a_pty_session_in_a_real_linux_sandbox() -> Result<()> {
        let Some(runner) = real_runner_path() else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;
        let executor = SandboxCommandExecutor::with_config(SandboxExecutorConfig {
            workspace_root: workspace.clone(),
            settings: SandboxSettings::default(),
            runner: Some(runner),
            git_safe_directories: Vec::new(),
        })?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let working_directory = ToolPath::new(workspace.to_string_lossy().into_owned());
        let started = Instant::now();
        let mut snapshot = runtime.block_on(executor.start_session(ToolCommandSessionStart {
            command: "printf 'ready\\n'; read line; printf 'got:%s\\n' \"$line\"".to_owned(),
            working_directory,
            initial_wait: Duration::from_millis(200),
            timeout: Some(Duration::from_secs(10)),
            tty: true,
            sandbox_permissions: SandboxPermissions::UseDefault,
        }))?;
        let id = snapshot.id.clone();
        let mut output = snapshot.combined_output.take().unwrap_or_default();
        eprintln!(
            "initial sandbox session status={:?} output={:?} after {:?}",
            snapshot.status,
            String::from_utf8_lossy(&output),
            started.elapsed()
        );
        if matches!(snapshot.status, ToolCommandSessionStatus::Running) {
            let write = runtime.block_on(executor.write_session(&id, b"world\n".to_vec()));
            let mut snapshot = match write {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    eprintln!("sandbox session write failed: {error}");
                    let snapshot =
                        runtime.block_on(executor.read_session(&id, Duration::from_millis(100)))?;
                    eprintln!(
                        "after failed write status={:?} output={:?}",
                        snapshot.status,
                        String::from_utf8_lossy(&snapshot.combined_output.unwrap_or_default())
                    );
                    return Err(error);
                }
            };
            output.extend(snapshot.combined_output.take().unwrap_or_default());
            eprintln!("write returned after {:?}", started.elapsed());
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut snapshot =
                    runtime.block_on(executor.read_session(&id, Duration::from_millis(100)))?;
                output.extend(snapshot.combined_output.take().unwrap_or_default());
                if !matches!(snapshot.status, ToolCommandSessionStatus::Running) {
                    eprintln!(
                        "session ended after {:?} status={:?}",
                        started.elapsed(),
                        snapshot.status
                    );
                    break;
                }
                if Instant::now() >= deadline {
                    bail!("sandboxed session did not exit within 10 seconds");
                }
            }
        }
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("ready"), "{text}");
        assert!(text.contains("got:world"), "{text}");
        Ok(())
    }
}
