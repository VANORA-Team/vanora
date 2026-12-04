//! OS sandbox backend for the command execution boundary.
//!
//! Commands are executed through the portable [`agent_sandbox::Sandbox`]
//! facade. The selected platform backend is an implementation detail of that
//! upstream crate; this module never names Linux or Windows types.
//!
//! The session selects [`crate::tool_command::LocalToolCommandExecutor`] for
//! an explicitly disabled sandbox or `danger-full-access`. If a requested
//! sandbox cannot start, the session refuses shell commands instead of
//! silently running them without confinement.

pub mod admin;
mod linux_runtime;
mod pool;
mod runtime;
mod windows;

#[cfg(target_os = "linux")]
pub use linux_runtime::{is_linux_sandbox_runner_invocation, register_builtin_linux_runner};
pub use windows::{WindowsSandboxRole, windows_sandbox_role_invocation};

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
    Command, ErrorStage, HostError, HostErrorStage, NetworkMode, Sandbox, SandboxConfig,
    SandboxEvent, WorkloadHandle,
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
use pool::SandboxPool;
use runtime::Overrides;

pub(crate) const MACOS_SANDBOX_DISABLED: bool = cfg!(target_os = "macos");
pub(crate) const MACOS_SANDBOX_DISABLED_MESSAGE: &str =
    "OS sandbox is temporarily disabled on macOS";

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
    #[serde(default, deserialize_with = "deserialize_network_settings")]
    pub network: Option<SandboxNetworkSettings>,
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

/// The command's request, not the host's network policy. Linux keeps the
/// proxy destination rules in its separately protected host policy file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SandboxNetworkSettings {
    pub mode: NetworkMode,
}

fn deserialize_network_settings<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<SandboxNetworkSettings>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    SandboxNetworkSettings::deserialize(deserializer).map(Some)
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: SandboxMode::WorkspaceWrite,
            network_access: false,
            network: None,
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
    /// Vanora's agent folder, which holds settings and tool-root records.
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
    pub(crate) fn requested_network(&self) -> NetworkMode {
        self.network.as_ref().map_or_else(
            || {
                if self.network_access {
                    NetworkMode::Unrestricted
                } else {
                    NetworkMode::Offline
                }
            },
            |network| network.mode,
        )
    }

    pub(crate) fn requires_network_confinement(&self) -> bool {
        self.network.is_some() && self.requested_network() != NetworkMode::Unrestricted
    }

    pub(crate) fn validate_network_configuration(&self) -> Result<()> {
        if !self.enabled && self.requires_network_confinement() {
            bail!(
                "`enabled: false` conflicts with a restricted `network.mode`; enable the sandbox or change the network request"
            );
        }
        Ok(())
    }

    /// On Linux, only a trusted global settings file can opt out of confinement.
    /// An enabled sandbox checks the authority file against its bind policy.
    pub(crate) fn validate_settings_location(
        &self,
        settings_file: &Path,
        workspace: &Path,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if !self.enabled {
            validate_linux_opt_out(settings_file, workspace).with_context(|| {
                format!(
                    "cannot trust the sandbox opt-out in {}",
                    settings_file.display()
                )
            })?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (settings_file, workspace);
        Ok(())
    }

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
                    let settings = (|| {
                        let settings: Self = serde_json::from_str(&text)?;
                        settings.validate_network_configuration()?;
                        Ok::<_, anyhow::Error>(settings)
                    })()
                    .with_context(|| {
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

#[cfg(target_os = "linux")]
fn validate_linux_opt_out(settings_file: &Path, workspace: &Path) -> Result<()> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::fs::File;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    anyhow::ensure!(
        settings_file.is_absolute()
            && settings_file.ends_with(SETTINGS_FILE_NAME)
            && !settings_file
                .components()
                .any(|part| part == Component::ParentDir),
        "settings must have an absolute {SETTINGS_FILE_NAME} path without `..`"
    );
    let workspace = std::path::absolute(workspace).context("resolve sandbox workspace path")?;
    let resolved_workspace = workspace
        .canonicalize()
        .context("resolve sandbox workspace")?;
    anyhow::ensure!(
        !settings_file.starts_with(&workspace) && !settings_file.starts_with(&resolved_workspace),
        "settings must be outside the workspace"
    );

    let uid = rustix::process::geteuid().as_raw();
    let trusted_owner = |metadata: &std::fs::Metadata| metadata.uid() == 0 || metadata.uid() == uid;
    let check_dir = |dir: &File, path: &Path| -> Result<()> {
        let metadata = dir.metadata()?;
        // In a trusted sticky directory (e.g. /tmp), untrusted users cannot
        // replace the next component once its ownership has been checked.
        anyhow::ensure!(
            trusted_owner(&metadata)
                && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0),
            "settings directory {} is not trusted",
            path.display()
        );
        Ok(())
    };
    // Refuse links at every component, including aliases whose final target
    // is outside the workspace but which travel through a workspace entry.
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut path = PathBuf::from("/");
    let mut dir = File::from(open(&path, flags, Mode::empty())?);
    check_dir(&dir, &path)?;
    for name in settings_file
        .parent()
        .expect("absolute settings path has a parent")
        .iter()
        .skip(1)
    {
        path.push(name);
        dir = File::from(openat(&dir, name, flags, Mode::empty()).with_context(|| {
            format!(
                "cannot open settings directory {} without following links",
                path.display()
            )
        })?);
        check_dir(&dir, &path)?;
    }
    let file = File::from(
        openat(
            &dir,
            SETTINGS_FILE_NAME,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("cannot open settings file without following links")?,
    );
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && trusted_owner(&metadata)
            && metadata.mode() & 0o022 == 0,
        "settings must be a trusted regular file without other hard links or group/other write access"
    );
    // Confirm the opt-out using the checked inode, not bytes read before the
    // path was verified. It may have been replaced in the meantime.
    let settings: SandboxSettings =
        serde_json::from_reader(file).context("invalid sandbox settings")?;
    anyhow::ensure!(
        !settings.enabled,
        "verified settings do not disable the sandbox"
    );
    settings.validate_network_configuration()
}

/// Everything the executor needs to build a sandbox host for one workspace.
///
/// The executor keeps this value immutable; `isolated_for` clones it with a
/// child workspace root and shares the same settings and runner.
#[derive(Clone, Debug)]
pub struct SandboxExecutorConfig {
    pub workspace_root: PathBuf,
    pub settings: SandboxSettings,
    /// The global settings file selected by Vanora, or its primary path when absent.
    pub settings_file: PathBuf,
    pub runner: Option<PathBuf>,
    /// Repositories sandboxed Git may use although it does not run as their
    /// owner (git's `safe.directory`), as the sandbox expects them: absolute,
    /// with `/` separators.
    pub git_safe_directories: Vec<String>,
}

impl SandboxExecutorConfig {
    pub fn from_environment(workspace_root: impl Into<PathBuf>) -> Result<Self> {
        let (settings, settings_file) = SandboxSettings::load()?;
        Ok(Self::from_settings(
            workspace_root.into(),
            settings,
            settings_file,
            &Overrides::from_environment(),
        ))
    }

    fn from_settings(
        workspace_root: PathBuf,
        mut settings: SandboxSettings,
        settings_file: PathBuf,
        overrides: &Overrides,
    ) -> Self {
        // On Linux, the `vanora` executable dispatches the sandbox runner
        // directly from `main()`. Test binaries that do not register the
        // built-in runner may select an explicit runner override.
        let runner = if linux_runtime::has_builtin_linux_runner() {
            None
        } else {
            overrides.runner_override(&settings)
        };
        settings.pipe_name = overrides.pipe_override(&settings);
        let git_safe_directories = if cfg!(windows) {
            trusted_git_safe_directories(&workspace_root, &settings.git_trusted_folders)
        } else {
            Vec::new()
        };
        Self {
            workspace_root,
            settings,
            settings_file,
            runner,
            git_safe_directories,
        }
    }

    fn sdk_config(&self, mode: SandboxMode) -> Result<SandboxConfig> {
        self.sdk_config_with_runner(mode, self.runner.as_deref())
    }

    fn sdk_config_with_runner(
        &self,
        mode: SandboxMode,
        runner: Option<&Path>,
    ) -> Result<SandboxConfig> {
        if !self.workspace_root.is_absolute() {
            bail!(
                "sandbox workspace must be an absolute path: {}",
                self.workspace_root.display()
            );
        }
        self.ensure_enabled()?;
        if self.settings.requested_network() == NetworkMode::ProxyOnly && !cfg!(target_os = "linux")
        {
            bail!("proxy-only sandbox networking is supported only on Linux");
        }
        if mode == SandboxMode::DangerFullAccess {
            bail!(
                "sandbox mode `danger-full-access` does not isolate commands; use the local command executor instead"
            );
        }
        let mut config = SandboxConfig::new(sandbox_path(&self.workspace_root))
            .read_only(mode == SandboxMode::ReadOnly);
        if let Some(runner) = runner {
            config = config.runner(runner);
        }
        if let Some(pipe) = &self.settings.pipe_name {
            config = config.broker_pipe(pipe);
        }
        Ok(config)
    }

    fn probe_sandbox(&self, mode: SandboxMode) -> Result<bool> {
        let config = self.sdk_config(mode)?;
        #[cfg(target_os = "linux")]
        if self.runner.is_none() && linux_runtime::has_builtin_linux_runner() {
            linux_runtime::probe_builtin(&self.workspace_root, mode == SandboxMode::ReadOnly)
                .map_err(anyhow::Error::new)?;
            return Ok(true);
        }
        let probe = Sandbox::probe(&config).map_err(anyhow::Error::new)?;
        Ok(probe.supports_read_only())
    }

    fn ensure_enabled(&self) -> Result<()> {
        self.settings.validate_network_configuration()?;
        match self.settings.enabled {
            true => Ok(()),
            false => bail!("the sandbox is disabled; use the local command executor instead"),
        }
    }
}

/// Refuses shell execution when the requested sandbox cannot be used.
pub(crate) fn refuse_unconfined_commands(error: anyhow::Error) -> Arc<dyn ToolCommandExecutor> {
    Arc::new(RefusedCommandExecutor {
        reason: format!("Sandbox unavailable; refusing unconfined commands: {error:#}"),
        open_error_stage: error
            .downcast_ref::<SandboxOpenError>()
            .map(|error| error.0.stage),
        retry: true,
        notice_taken: AtomicBool::new(false),
    })
}

pub(crate) fn refuse_read_only_shell_on_macos() -> Arc<dyn ToolCommandExecutor> {
    Arc::new(RefusedCommandExecutor {
        reason: format!(
            "{MACOS_SANDBOX_DISABLED_MESSAGE}. Read-only sessions cannot run shell commands"
        ),
        open_error_stage: None,
        retry: false,
        notice_taken: AtomicBool::new(false),
    })
}

struct RefusedCommandExecutor {
    reason: String,
    open_error_stage: Option<HostErrorStage>,
    retry: bool,
    notice_taken: AtomicBool,
}

impl RefusedCommandExecutor {
    fn delegated(&self) -> Arc<dyn ToolCommandExecutor> {
        Arc::new(Self {
            reason: self.reason.clone(),
            open_error_stage: self.open_error_stage,
            retry: self.retry,
            notice_taken: AtomicBool::new(false),
        })
    }
}

impl ToolCommandExecutor for RefusedCommandExecutor {
    fn isolated_for(&self, _: &Path, _: &Path) -> Result<Arc<dyn ToolCommandExecutor>> {
        Ok(self.delegated())
    }

    fn for_workflow_step(&self, _: &Path, _: SandboxMode) -> Result<Arc<dyn ToolCommandExecutor>> {
        Ok(self.delegated())
    }

    fn sandbox_refusal(&self) -> Option<&str> {
        Some(&self.reason)
    }

    fn awaits_sandbox(&self) -> bool {
        self.retry
    }

    fn take_sandbox_notice(&self) -> Option<String> {
        (self.retry && !self.notice_taken.swap(true, Ordering::Relaxed))
            .then(|| sandbox_refusal_notice(&self.reason, self.open_error_stage))
    }

    fn execute(&self, _request: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
        Box::pin(async { bail!("{}", self.reason) })
    }

    fn start_session(
        &self,
        _request: ToolCommandSessionStart,
    ) -> ToolCommandFuture<'_, ToolCommandSessionSnapshot> {
        Box::pin(async { bail!("{}", self.reason) })
    }
}

/// Command executor backed by the OS sandbox.
pub struct SandboxCommandExecutor {
    config: Arc<SandboxExecutorConfig>,
    /// The mode new commands run under. Switching it leaves running sessions alone: a
    /// process that already started keeps the confinement it was given.
    mode: Arc<StdMutex<SandboxMode>>,
    sessions: Arc<StdMutex<HashMap<String, Arc<SandboxSession>>>>,
    tracker: crate::tool_command::BackgroundProcessTracker,
    next_session_id: AtomicU64,
    /// Used only for calls that passed the approval gate and requested
    /// escalation. A sandbox that cannot be built never selects this executor
    /// in the first place.
    local: Arc<dyn ToolCommandExecutor>,
    /// Sandboxes kept between commands, with their sessions.
    pool: Arc<SandboxPool>,
    /// Whether multi-user privacy isolation strips sensitive host env vars.
    strip_sensitive_env: AtomicBool,
}

impl SandboxCommandExecutor {
    pub fn with_config(config: SandboxExecutorConfig) -> Result<Self> {
        Self::build(config, true)
    }

    /// Opens the sandbox so startup failures surface before the executor is
    /// used. With `prepare`, the opened sandbox's session is built in the
    /// background so the first command finds it ready; otherwise, the sandbox
    /// waits in the pool and the first command builds the session.
    fn build(config: SandboxExecutorConfig, prepare: bool) -> Result<Self> {
        let mode = config.settings.mode;
        let sandbox = build_sandbox(&config, mode)?;
        let config = Arc::new(config);
        let pool = SandboxPool::new();
        if prepare {
            prepare_pool(&pool, &config, mode, Some(sandbox));
        } else {
            pool.put(mode, sandbox);
        }
        Ok(Self {
            mode: Arc::new(StdMutex::new(mode)),
            config,
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            tracker: crate::tool_command::BackgroundProcessTracker::default(),
            next_session_id: AtomicU64::new(0),
            local: Arc::new(crate::tool_command::LocalToolCommandExecutor::default()),
            pool,
            strip_sensitive_env: AtomicBool::new(false),
        })
    }

    fn current_mode(&self) -> SandboxMode {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session(&self, id: &str) -> Result<Arc<SandboxSession>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        prune_sessions(&mut sessions, Some(id));
        sessions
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

    fn cancel_sessions_more_permissive_than(&self, mode: SandboxMode) {
        let downgraded = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let ids = sessions
                .iter()
                .filter(|(_, session)| session.mode.is_more_permissive_than(mode))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        for session in downgraded {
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
        self.pool.close();
    }
}

impl ToolCommandExecutor for SandboxCommandExecutor {
    fn set_strip_sensitive_env(&self, strip: bool) {
        self.strip_sensitive_env.store(strip, Ordering::Release);
        self.local.set_strip_sensitive_env(strip);
    }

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
        // Keep the repositories that contain the step's folder. A value
        // ending in `/*` names those below a trusted folder; compared as a
        // path it would never match, so it is compared by that folder.
        config.git_safe_directories.retain(|directory| {
            let folder = directory.strip_suffix("/*").unwrap_or(directory);
            windows::path_is_within(root, Path::new(folder))
        });
        let child = Self::build(config, false)?;
        child.set_strip_sensitive_env(self.strip_sensitive_env.load(Ordering::Acquire));
        Ok(Arc::new(child))
    }

    fn isolated_for(
        &self,
        local_root: &Path,
        git_checkout: &Path,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        let mut config = (*self.config).clone();
        config.workspace_root = local_root.to_path_buf();
        config.settings.mode = self.current_mode();
        // Vanora cloned this repository for the subagent, and the sandbox
        // keeps its Git directory read-only or out of view, so its
        // configuration is Vanora's. On Windows sandboxed commands run as
        // another account, and Git refuses a repository that account does
        // not own unless it is a safe directory.
        config.git_safe_directories = vec![git_safe_directory(git_checkout)];
        let child = Self::build(config, false)?;
        child.set_strip_sensitive_env(self.strip_sensitive_env.load(Ordering::Acquire));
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
        let pool = Arc::clone(&self.pool);
        let mode = self.current_mode();
        Box::pin(async move {
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let output = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    &pool,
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
        let pool = Arc::clone(&self.pool);
        let mode = self.current_mode();
        Box::pin(async move {
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let output = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    &pool,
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
        let pool = Arc::clone(&self.pool);
        let mode = self.current_mode();
        Box::pin(async move {
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let stop = StopOnDrop::new();
            let worker_stop = stop.flag();
            let worker = tokio::task::spawn_blocking(move || {
                run_one_shot(
                    &config,
                    &pool,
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
            let pool = Arc::clone(&self.pool);
            self.tracker
                .register(&id, &request.command, request.working_directory.as_str());
            let shared = Arc::new(SandboxSessionShared::new(id.clone(), self.tracker.clone()));
            let worker_shared = Arc::clone(&shared);
            let (input, input_rx) = mpsc::unbounded_channel();
            let command = request.command.clone();
            let working_directory = request.working_directory.clone();
            let tty = request.tty;
            let timeout = request.timeout;
            let mode = self.current_mode();
            let session = tokio::task::spawn_blocking(move || -> Result<SandboxSession> {
                let sandbox = pool
                    .acquire(mode, || false, || build_sandbox(&config, mode))?
                    .context("no sandbox is available for the command session")?;
                let command = sandbox_command(&config, &command, &working_directory, tty, timeout);
                let handle = match sandbox.run(&command) {
                    Ok(handle) => handle,
                    Err(error) => {
                        return_after_start_error(&pool, mode, sandbox, &error);
                        return Err(start_error(error));
                    }
                };
                let worker = spawn_session_worker(
                    handle,
                    PooledSandbox {
                        pool,
                        mode,
                        sandbox,
                    },
                    worker_shared,
                    input_rx,
                )?;
                Ok(SandboxSession {
                    mode,
                    shared,
                    input,
                    worker: StdMutex::new(Some(worker)),
                })
            })
            .await
            .context("sandbox session task failed")??;
            let session = Arc::new(session);
            {
                let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                prune_sessions(&mut sessions, None);
                sessions.insert(id.clone(), Arc::clone(&session));
            }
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
            let current_mode = self.current_mode();
            if session.mode.is_more_permissive_than(current_mode) {
                bail!(
                    "command session {id:?} was started under a more permissive sandbox mode ({}) than the current mode ({current_mode})",
                    session.mode
                );
            }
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
        let previous = std::mem::replace(
            &mut *self.mode.lock().unwrap_or_else(PoisonError::into_inner),
            mode,
        );
        if previous != mode {
            // Downgrading confinement terminates any running writable sandbox
            // sessions and escalated local sessions so later `write_stdin`
            // calls cannot keep mutating through an older permission level.
            if previous.is_more_permissive_than(mode) {
                self.cancel_sessions_more_permissive_than(mode);
                self.local.reset_sessions();
            }
            // Sessions are built for one mode, so the kept ones of the old
            // mode serve no further command; prepare one for the new mode.
            self.pool.retain_mode(mode);
            prepare_pool(&self.pool, &self.config, mode, None);
        }
        true
    }

    fn mark_session_backgrounded(&self, id: &str) {
        if id.starts_with("sbx-") {
            self.tracker.mark_backgrounded(id);
        } else {
            self.local.mark_session_backgrounded(id);
        }
    }

    fn discard_foreground_session(&self, id: &str) {
        if id.starts_with("sbx-") {
            self.tracker.remove(id);
            let session = self
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id);
            if let Some(session) = session {
                session.cancel();
            }
        } else {
            self.local.discard_foreground_session(id);
        }
    }

    fn background_processes(&self) -> Vec<vanora_protocol::BackgroundProcessSnapshot> {
        let mut processes = self.tracker.snapshots();
        processes.extend(self.local.background_processes());
        processes.sort_by_key(|process| std::cmp::Reverse(process.started_at_ms));
        processes
    }

    fn stop_background_session(&self, id: &str) -> Result<bool> {
        if !id.starts_with("sbx-") {
            return self.local.stop_background_session(id);
        }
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
            session.cancel();
        }
        Ok(true)
    }

    fn reset_sessions(&self) {
        self.cancel_all_sessions();
        self.tracker.clear();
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
    let sdk_config = {
        #[cfg(target_os = "linux")]
        if config.runner.is_none() && linux_runtime::has_builtin_linux_runner() {
            // Validate executor settings before preparing any runner state.
            let _ = config.sdk_config(mode)?;
            let runner = linux_runtime::prepare_builtin(
                &config.workspace_root,
                mode == SandboxMode::ReadOnly,
            )
            .map_err(|error| anyhow::Error::new(SandboxOpenError(error)))?;
            config.sdk_config_with_runner(mode, Some(&runner))?
        } else {
            config.sdk_config(mode)?
        }
        #[cfg(not(target_os = "linux"))]
        {
            config.sdk_config(mode)?
        }
    };
    anyhow::ensure!(!MACOS_SANDBOX_DISABLED, "{MACOS_SANDBOX_DISABLED_MESSAGE}");
    Sandbox::open(sdk_config).map_err(|error| anyhow::Error::new(SandboxOpenError(error)))
}

/// Why the sandbox did not open. Reads like any other sandbox error, and
/// keeps the stage so the startup notice can suggest the appropriate fix.
#[derive(Debug)]
struct SandboxOpenError(HostError);

impl std::fmt::Display for SandboxOpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "cannot open the OS sandbox: {}", self.0)
    }
}

impl std::error::Error for SandboxOpenError {}

/// Opens a sandbox for `mode`, unless `opened` is one, and builds its
/// session on a background thread, so the next command finds it ready.
fn prepare_pool(
    pool: &Arc<SandboxPool>,
    config: &Arc<SandboxExecutorConfig>,
    mode: SandboxMode,
    opened: Option<Sandbox>,
) {
    let config = Arc::clone(config);
    let watched = Arc::clone(pool);
    pool.prepare(mode, move || {
        let sandbox = match opened {
            Some(sandbox) => sandbox,
            None => build_sandbox(&config, mode).ok()?,
        };
        // The executor may be gone by now; a session for nobody would only
        // hold a logon and a runner until it closes.
        if watched.is_closed() {
            return None;
        }
        prepare_session(&config, &sandbox);
        // Kept even when preparing failed: the connection is sound, and the
        // first command builds the session again and reports why it fails.
        Some(sandbox)
    });
}

/// Builds the session the executor's commands run in without running
/// anything: the sandbox is asked to start a command and told, at the last
/// moment before it would start, that it was cancelled. The session stays,
/// idle, for the first real command. Its key is the policy and the network
/// mode, so the command carries the executor's network setting.
fn prepare_session(config: &SandboxExecutorConfig, sandbox: &Sandbox) {
    let workspace = ToolPath::new(config.workspace_root.to_string_lossy().into_owned());
    let command = sandbox_command(config, "exit 0", &workspace, false, None);
    if let Ok(workload) = sandbox.run_unless(&command, || true) {
        // Not expected: the start was refused. Nothing may run on its own.
        let _ = workload.release();
    }
}

/// Whether a sandbox whose command failed to start may run the next one: the
/// failure happened before anything ran, and left its session as it was.
fn start_error_keeps_the_session(error: &HostError) -> bool {
    matches!(
        error.stage,
        HostErrorStage::Configuration
            | HostErrorStage::Authorization
            | HostErrorStage::PolicyDenied
            | HostErrorStage::ToolNotFound
            | HostErrorStage::DependencyUnreadable
            | HostErrorStage::Terminated
    )
}

/// Returns `sandbox` to the pool after its command failed to start with
/// `error`, or closes it when its session may be in an unknown state.
fn return_after_start_error(
    pool: &SandboxPool,
    mode: SandboxMode,
    sandbox: Sandbox,
    error: &HostError,
) {
    if start_error_keeps_the_session(error) {
        pool.put(mode, sandbox);
    } else {
        pool::discard(sandbox);
    }
}

/// A sandbox taken from the pool, with what it takes to return it.
struct PooledSandbox {
    pool: Arc<SandboxPool>,
    mode: SandboxMode,
    sandbox: Sandbox,
}

impl PooledSandbox {
    /// Ends `workload`'s use of the sandbox: a command that ended cleanly
    /// leaves its session idle for the next command; any other is released
    /// with its session.
    fn finish(self, workload: WorkloadHandle, clean: bool) {
        if clean {
            drop(workload);
            self.pool.put(self.mode, self.sandbox);
        } else {
            let _ = workload.release();
            pool::discard(self.sandbox);
        }
    }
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
        .network(config.settings.requested_network())
        .git_safe_directories(config.git_safe_directories.iter().cloned());
    // The Windows policy does not let callers set `TERM`, so asking for it
    // refused every terminal command; Git Bash sets the same value itself.
    if tty && !cfg!(windows) {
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

/// Adds a repair hint to the startup refusal. A Windows broker connection
/// failure can mean the service has not been installed.
fn sandbox_refusal_notice(reason: &str, open_error_stage: Option<HostErrorStage>) -> String {
    let status = "Check `vanora sandbox status` (or `/sandbox`).";
    if cfg!(windows)
        && matches!(
            open_error_stage,
            Some(HostErrorStage::Transport | HostErrorStage::BrokerUnavailable)
        )
    {
        format!(
            "{reason}. {status} If the sandbox service is missing, run `vanora sandbox install` (or `/sandbox install`)."
        )
    } else {
        format!("{reason}. {status}")
    }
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

/// The `safe.directory` values for the repository that contains `workspace`:
/// the repository and those below it when it lies in one of `trusted`
/// folders; the repository alone when the user's own Git would use it; and
/// none otherwise.
///
/// On Windows sandboxed commands run as another account, and Git refuses a
/// repository that account does not own unless it is a safe directory.
/// Sandboxed Git runs for the user, so it trusts what the user's Git trusts:
/// a repository the user owns, or one the user's global `safe.directory`
/// names. The sandbox cannot write `.git`, so the configuration and hooks it
/// honors are the user's own, and they run inside the sandbox. Repositories
/// below it, such as submodules another account cloned, are not included.
fn trusted_git_safe_directories(workspace: &Path, trusted: &[PathBuf]) -> Vec<String> {
    let workspace = sandbox_path(workspace);
    let Some(root) = windows::git_worktree_root(&workspace) else {
        return Vec::new();
    };
    if trusted
        .iter()
        .any(|folder| windows::path_is_within(&root, folder))
    {
        return windows::git_safe_directories(&root);
    }
    let owned =
        windows::owned_by_current_user(&root) && windows::owned_by_current_user(&root.join(".git"));
    let user_trusts = || {
        home_dir().is_some_and(|home| {
            let values = windows::user_git_safe_directories(
                &home,
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            );
            windows::git_safe_directory_trusts(&values, &root)
        })
    };
    if owned || user_trusts() {
        vec![git_safe_directory(&root)]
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

/// A command that ran past its timeout, in the words the local executor
/// uses, so the model reads the same message whether or not the command was
/// sandboxed.
fn timeout_error(timeout: Option<Duration>) -> anyhow::Error {
    match timeout {
        Some(timeout) => anyhow!(
            "shell command exceeded the {} second timeout",
            timeout.as_secs_f64()
        ),
        None => anyhow!("shell command exceeded the sandbox's time limit"),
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

/// How long a streamed command waits for its sandbox before its output says
/// why it has not started.
const SLOW_START: Duration = Duration::from_secs(5);

/// Writes one line to a streamed command's output when its sandbox is not
/// ready after [`SLOW_START`], unless dropped first. The first command in a
/// folder new to the Windows sandbox waits while the broker grants the
/// sandbox access to every file below it, which takes minutes in a large
/// tree; without a word, that looks like a hung command.
struct SlowStartNotice {
    ready: Arc<(StdMutex<bool>, std::sync::Condvar)>,
}

impl SlowStartNotice {
    fn start(sender: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        let ready = Arc::new((StdMutex::new(false), std::sync::Condvar::new()));
        let waiting = Arc::clone(&ready);
        let _ = std::thread::Builder::new()
            .name("vanora-sandbox-slow-start".to_owned())
            .spawn(move || {
                let (lock, changed) = &*waiting;
                let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let (guard, _) = changed
                    .wait_timeout_while(guard, SLOW_START, |ready| !*ready)
                    .unwrap_or_else(PoisonError::into_inner);
                if !*guard {
                    let _ = sender.send(
                        b"vanora-sandbox: the sandbox is still preparing this folder. The first command in a folder new to the sandbox waits while it is granted access to every file there, which can take minutes in a large one; later commands start at once.\n"
                            .to_vec(),
                    );
                }
            });
        Self { ready }
    }
}

impl Drop for SlowStartNotice {
    fn drop(&mut self) {
        let (lock, changed) = &*self.ready;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        changed.notify_all();
    }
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

impl OneShotOutput {
    /// A command cancelled before it started: no output and no exit code.
    fn cancelled(capture: &OneShotCapture) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            combined: matches!(capture, OneShotCapture::Combined).then(Vec::new),
            exit_code: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SandboxStream {
    Stdout,
    Stderr,
}

/// How much of a command's last output is kept to explain a tool the
/// sandbox could not find.
const OUTPUT_TAIL_BYTES: usize = 4096;

struct OneShotSink {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    combined: Option<Vec<u8>>,
    /// The end of the output in both streams, whatever the capture.
    tail: VecDeque<u8>,
}

impl OneShotSink {
    fn new(capture: &OneShotCapture) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            combined: matches!(capture, OneShotCapture::Combined).then(Vec::new),
            tail: VecDeque::new(),
        }
    }

    /// A note for a command that failed because the shell could not find a
    /// program that the user's own `PATH` has, in a folder sandboxed
    /// commands cannot read. Windows only: there the sandbox runs as another
    /// account, which cannot read tools installed under the user's profile.
    fn missing_tool_hint(
        &self,
        config: &SandboxExecutorConfig,
        exit_code: Option<i32>,
    ) -> Option<String> {
        if !cfg!(windows) || exit_code.is_none_or(|code| code == 0) {
            return None;
        }
        let output = self.tail.iter().copied().collect::<Vec<_>>();
        let home = home_dir()?;
        windows::missing_tool_hint(
            &String::from_utf8_lossy(&output),
            std::env::var_os("PATH").as_deref(),
            &home,
            &config.settings.tool_roots,
        )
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
        let keep = &bytes[bytes.len().saturating_sub(OUTPUT_TAIL_BYTES)..];
        self.tail.extend(keep);
        let excess = self.tail.len().saturating_sub(OUTPUT_TAIL_BYTES);
        self.tail.drain(..excess);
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
///
/// The command runs in a sandbox from `pool`, which keeps its session for
/// the next command when this one ends cleanly.
fn run_one_shot(
    config: &SandboxExecutorConfig,
    pool: &Arc<SandboxPool>,
    mode: SandboxMode,
    request: &ToolCommandRequest,
    capture: OneShotCapture,
    stop: &AtomicBool,
) -> Result<OneShotOutput> {
    let preparing = match &capture {
        OneShotCapture::Stream { sender } => Some(SlowStartNotice::start(sender.clone())),
        _ => None,
    };
    let cancelled = || stop.load(Ordering::Relaxed);
    let Some(sandbox) = pool.acquire(mode, cancelled, || build_sandbox(config, mode))? else {
        return Ok(OneShotOutput::cancelled(&capture));
    };
    // Empty input, closed at once, as the local executor's null stdin: a
    // program that reads its input, or that takes the NUL device for a
    // console and waits for a key as MSVC's `link.exe` does, sees its end
    // instead of waiting on an open pipe until the command times out.
    let command = sandbox_command(
        config,
        &request.command,
        &request.working_directory,
        false,
        request.timeout,
    )
    .stdin(Vec::new());
    // A command cancelled while its session was being built starts nothing.
    let started = sandbox.run_unless(&command, cancelled);
    drop(preparing);
    let mut workload = match started {
        Ok(workload) => workload,
        Err(error) if error.stage == HostErrorStage::Terminated => {
            pool.put(mode, sandbox);
            return Ok(OneShotOutput::cancelled(&capture));
        }
        Err(error) => {
            return_after_start_error(pool, mode, sandbox, &error);
            return Err(start_error(error));
        }
    };
    let pooled = PooledSandbox {
        pool: Arc::clone(pool),
        mode,
        sandbox,
    };
    let mut sink = OneShotSink::new(&capture);
    let mut exit_code = None;
    let mut clean = false;
    let mut failure = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = workload.cancel("the command was cancelled");
            break;
        }
        match workload.next_event() {
            Ok(SandboxEvent::Stdout { bytes, .. }) => {
                if !sink.push(&capture, SandboxStream::Stdout, bytes)? {
                    let _ = workload.cancel("the command was cancelled");
                    break;
                }
            }
            Ok(SandboxEvent::Stderr { bytes, .. }) => {
                if !sink.push(&capture, SandboxStream::Stderr, bytes)? {
                    let _ = workload.cancel("the command was cancelled");
                    break;
                }
            }
            Ok(SandboxEvent::Started { .. }) | Ok(SandboxEvent::NoEvent) => {}
            Ok(SandboxEvent::Exited { code, .. }) => {
                exit_code = exit_code_from_u32(code);
                clean = true;
                break;
            }
            Ok(SandboxEvent::Failed { error, .. }) if error.stage == ErrorStage::Timeout => {
                failure = Some(timeout_error(request.timeout));
                break;
            }
            Ok(SandboxEvent::Failed { error, .. }) => {
                let message = format!("{error}");
                let _ = sink.push(
                    &capture,
                    SandboxStream::Stderr,
                    format!("vanora-sandbox: {message}\n").into_bytes(),
                );
                failure = Some(anyhow!("sandboxed command failed: {message}"));
                break;
            }
            Err(error) if error.stage == HostErrorStage::Timeout => {
                failure = Some(timeout_error(request.timeout));
                break;
            }
            Err(error) => {
                let error = host_error("sandboxed command failed", error);
                let _ = sink.push(
                    &capture,
                    SandboxStream::Stderr,
                    format!("{error}\n").into_bytes(),
                );
                failure = Some(error);
                break;
            }
        }
    }
    pooled.finish(workload, clean);
    if let Some(error) = failure {
        return Err(error);
    }
    if clean && let Some(hint) = sink.missing_tool_hint(config, exit_code) {
        let _ = sink.push(
            &capture,
            SandboxStream::Stderr,
            format!("{hint}\n").into_bytes(),
        );
    }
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
    id: String,
    tracker: crate::tool_command::BackgroundProcessTracker,
    state: StdMutex<SessionState>,
    notify: tokio::sync::Notify,
}

impl SandboxSessionShared {
    fn new(id: String, tracker: crate::tool_command::BackgroundProcessTracker) -> Self {
        Self {
            id,
            tracker,
            state: StdMutex::new(SessionState::new()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn push(&self, stream: SandboxStream, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.tracker.append_output(&self.id, &bytes);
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
        self.tracker.mark_timed_out(&self.id);
        self.notify.notify_one();
    }

    fn finish(&self, exit_code: Option<i32>, timed_out: bool) {
        let timed_out = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.finish(exit_code, timed_out);
            state.timed_out
        };
        self.tracker.record_exit(&self.id, exit_code, timed_out);
        self.notify.notify_waiters();
    }

    fn fail(&self, message: &str, timed_out: bool) {
        let error_bytes = format!("vanora-sandbox: {message}\n").into_bytes();
        self.tracker.append_output(&self.id, &error_bytes);
        let timed_out = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.append(SandboxStream::Stderr, error_bytes);
            state.finish(None, timed_out);
            state.timed_out
        };
        self.tracker.record_exit(&self.id, None, timed_out);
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

/// A persistent command. Its worker thread owns the sandbox and the
/// workload handle, which keep the sandbox host (and with it the engine and
/// the PTY master) alive until the command ends.
struct SandboxSession {
    mode: SandboxMode,
    shared: Arc<SandboxSessionShared>,
    input: mpsc::UnboundedSender<SessionInput>,
    worker: StdMutex<Option<JoinHandle<()>>>,
}

impl SandboxSession {
    fn is_finished(&self) -> bool {
        self.shared.is_finished()
    }

    /// Whether the session still runs or has output nobody read.
    fn is_live(&self) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        !state.finished || state.has_output()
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

/// Drops sessions that ended and whose output was all read: nothing more
/// can come of them, and kept they would pile up for the executor's life.
/// `keep` is the session a caller is about to read, so one whose last output
/// was just drained still reports its end once, as the local executor's do.
fn prune_sessions(sessions: &mut HashMap<String, Arc<SandboxSession>>, keep: Option<&str>) {
    sessions.retain(|id, session| keep == Some(id.as_str()) || session.is_live());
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
            self.session.shared.tracker.remove(&self.id);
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
    sandbox: PooledSandbox,
    shared: Arc<SandboxSessionShared>,
    mut input: mpsc::UnboundedReceiver<SessionInput>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("vanora-sandbox-session".to_owned())
        .spawn(move || {
            let mut clean = false;
            // A command that was cancelled or timed out releases its session,
            // as a one-shot command does, although its end arrives as an exit.
            let mut ended_early = false;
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
                            ended_early = true;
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
                        clean = !ended_early;
                        break;
                    }
                    Ok(SandboxEvent::Failed { error, .. }) => {
                        shared.fail(&format!("{error}"), error.stage == ErrorStage::Timeout);
                        break;
                    }
                    Err(error) if error.stage == HostErrorStage::Timeout => {
                        ended_early = true;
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
            sandbox.finish(handle, clean);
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
    fn explicit_network_mode_overrides_legacy_access() {
        assert_eq!(
            parse_settings("{}").requested_network(),
            NetworkMode::Offline
        );
        assert_eq!(
            parse_settings(r#"{"networkAccess":true}"#).requested_network(),
            NetworkMode::Unrestricted
        );
        let settings = parse_settings(r#"{"networkAccess":true,"network":{"mode":"proxy-only"}}"#);
        assert_eq!(settings.requested_network(), NetworkMode::ProxyOnly);
        assert!(settings.requires_network_confinement());
        let offline = parse_settings(r#"{"networkAccess":true,"network":{"mode":"offline"}}"#);
        assert_eq!(offline.requested_network(), NetworkMode::Offline);
        assert!(offline.requires_network_confinement());
    }

    #[test]
    fn invalid_network_policy_is_not_accepted_as_a_request() {
        for config in [
            r#"{"network":{"mode":"prox-only"}}"#,
            r#"{"network":{}}"#,
            r#"{"networkAccess":true,"network":null}"#,
            r#"{"network":{"mode":null}}"#,
            r#"{"network":{"mode":"proxy-only","domains":{}}}"#,
        ] {
            assert!(serde_json::from_str::<SandboxSettings>(config).is_err());
        }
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
    fn invalid_primary_settings_do_not_fall_back_to_legacy_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = paths_in(dir.path());
        std::fs::create_dir_all(paths.legacy_config_file.parent().expect("legacy parent"))?;
        std::fs::write(&paths.legacy_config_file, r#"{"enabled":false}"#)?;
        for (contents, reason) in [
            (r#"{"network":null}"#, "invalid type"),
            (
                r#"{"enabled":false,"network":{"mode":"offline"}}"#,
                "conflicts with a restricted `network.mode`",
            ),
        ] {
            std::fs::write(&paths.config_file, contents)?;
            let error = SandboxSettings::load_from_paths(&paths).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("invalid sandbox settings"), "{error}");
            assert!(error.contains(reason), "{error}");
        }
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
    fn sandbox_refusal_reports_the_reason_and_repair_hint_once() {
        for (stage, detail, broker_unreachable) in [
            (
                HostErrorStage::Transport,
                "cannot connect to the broker",
                true,
            ),
            (HostErrorStage::BrokerUnavailable, "no broker", true),
            (
                HostErrorStage::Authorization,
                "it is a whole user profile",
                false,
            ),
        ] {
            let error = anyhow::Error::new(SandboxOpenError(HostError::new(stage, detail)));
            let executor = refuse_unconfined_commands(error);
            let refusal = executor.sandbox_refusal().expect("blocked executor");
            assert!(
                refusal.contains("refusing unconfined commands"),
                "{refusal}"
            );
            assert!(refusal.contains("cannot open the OS sandbox"), "{refusal}");
            assert!(refusal.contains(detail), "{refusal}");

            let notice = executor.take_sandbox_notice().expect("startup diagnostic");
            assert!(notice.starts_with(refusal), "{notice}");
            assert!(notice.contains("vanora sandbox status"), "{notice}");
            assert_eq!(
                notice.contains("vanora sandbox install"),
                cfg!(windows) && broker_unreachable,
                "{notice}"
            );
            assert!(executor.take_sandbox_notice().is_none());
            assert_eq!(executor.sandbox_refusal(), Some(refusal));
        }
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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

    /// Against the installed broker service, in a folder it can open (not
    /// under the temp folder, which is in the profile's `AppData`):
    /// `VANORA_SANDBOX_TEST_DIR`, or the crate's `target` folder.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs the installed Windows broker service"]
    fn pooled_sessions_run_one_shot_and_terminal_commands_in_the_windows_sandbox() -> Result<()> {
        let base = std::env::var_os("VANORA_SANDBOX_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
        let workspace = base.join(format!("sandbox-pool-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&workspace)?;
        let (settings, settings_file) = SandboxSettings::load()?;
        let config = SandboxExecutorConfig::from_settings(
            workspace.clone(),
            SandboxSettings {
                mode: SandboxMode::WorkspaceWrite,
                ..settings
            },
            settings_file,
            &Overrides::from_environment(),
        );
        let executor = SandboxCommandExecutor::with_config(config)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let working_directory = ToolPath::new(workspace.to_string_lossy().into_owned());
        let request = |command: &str| ToolCommandRequest {
            command: command.to_owned(),
            working_directory: working_directory.clone(),
            timeout: Some(Duration::from_secs(30)),
            sandbox_permissions: SandboxPermissions::UseDefault,
        };
        // Consecutive commands, and a program that reads its input, which
        // must see its end rather than wait.
        for _ in 0..3 {
            let output = runtime.block_on(executor.execute(request("echo pooled; cat")))?;
            assert_eq!(output.exit_code, Some(0));
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "pooled");
        }
        // A terminal command that waits for a line, then a one-shot command
        // beside it in another sandbox of the pool.
        let started = runtime.block_on(executor.start_session(ToolCommandSessionStart {
            command: "printf 'ready\\n'; read line; printf 'got:%s\\n' \"$line\"".to_owned(),
            working_directory: working_directory.clone(),
            initial_wait: Duration::from_secs(5),
            timeout: Some(Duration::from_secs(30)),
            tty: true,
            sandbox_permissions: SandboxPermissions::UseDefault,
        }))?;
        let id = started.id.clone();
        let mut text =
            String::from_utf8_lossy(&started.combined_output.unwrap_or_default()).into_owned();
        let beside = runtime.block_on(executor.execute(request("echo beside")))?;
        assert_eq!(String::from_utf8_lossy(&beside.stdout).trim(), "beside");
        // A write's snapshot drains the output that came before it.
        let written = runtime.block_on(executor.write_session(&id, b"world\r".to_vec()))?;
        text.push_str(&String::from_utf8_lossy(
            &written.combined_output.unwrap_or_default(),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot =
                runtime.block_on(executor.read_session(&id, Duration::from_millis(200)))?;
            text.push_str(&String::from_utf8_lossy(
                &snapshot.combined_output.unwrap_or_default(),
            ));
            if !matches!(snapshot.status, ToolCommandSessionStatus::Running) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the terminal command did not end: {text:?}"
            );
        }
        assert!(text.contains("ready"), "{text:?}");
        assert!(text.contains("got:world"), "{text:?}");
        // The terminal command's sandbox went back to the pool and runs the
        // next command.
        let after = runtime.block_on(executor.execute(request("echo after")))?;
        assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), "after");
        drop(executor);
        let _ = std::fs::remove_dir_all(&workspace);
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
            settings_file: dir.path().join(SETTINGS_FILE_NAME),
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

    #[test]
    fn downgrade_cancels_more_permissive_sessions_and_keeps_stricter_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (write_tx, mut write_rx) = mpsc::unbounded_channel();
        let (ro_tx, mut ro_rx) = mpsc::unbounded_channel();
        let tracker = crate::tool_command::BackgroundProcessTracker::default();
        let write_session = Arc::new(SandboxSession {
            mode: SandboxMode::WorkspaceWrite,
            shared: Arc::new(SandboxSessionShared::new(
                "sbx-write".to_owned(),
                tracker.clone(),
            )),
            input: write_tx,
            worker: StdMutex::new(None),
        });
        let ro_session = Arc::new(SandboxSession {
            mode: SandboxMode::ReadOnly,
            shared: Arc::new(SandboxSessionShared::new(
                "sbx-ro".to_owned(),
                tracker.clone(),
            )),
            input: ro_tx,
            worker: StdMutex::new(None),
        });
        let executor = SandboxCommandExecutor {
            config: Arc::new(SandboxExecutorConfig {
                workspace_root: dir.path().to_path_buf(),
                settings: SandboxSettings::default(),
                settings_file: dir.path().join(SETTINGS_FILE_NAME),
                runner: None,
                git_safe_directories: Vec::new(),
            }),
            mode: Arc::new(StdMutex::new(SandboxMode::WorkspaceWrite)),
            sessions: Arc::new(StdMutex::new(HashMap::from([
                ("sbx-write".to_owned(), write_session),
                ("sbx-ro".to_owned(), ro_session),
            ]))),
            tracker,
            next_session_id: AtomicU64::new(0),
            local: Arc::new(crate::tool_command::LocalToolCommandExecutor::default()),
            pool: SandboxPool::new(),
            strip_sensitive_env: AtomicBool::new(false),
        };

        executor.cancel_sessions_more_permissive_than(SandboxMode::ReadOnly);

        assert!(matches!(write_rx.try_recv(), Ok(SessionInput::Cancel)));
        assert!(ro_rx.try_recv().is_err());
        assert!(!executor.session_available("sbx-write"));
        assert!(executor.session_available("sbx-ro"));
    }
}
