//! OS sandbox backend for the command execution boundary.
//!
//! Commands are executed through the portable [`agent_sandbox::Sandbox`]
//! facade. The selected platform backend is an implementation detail of that
//! upstream crate; this module never names Linux or Windows types.
//!
//! The session selects [`crate::runtime::tool_command::LocalToolCommandExecutor`] for
//! an explicitly disabled sandbox or `danger-full-access`. If a requested
//! sandbox cannot start, the session refuses shell commands instead of
//! silently running them without confinement.

pub mod admin;
mod pool;
pub(crate) mod resources;
use resources::{SandboxAuthority, ScopedGrant};
mod windows;

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use agent_sandbox::{
    Command, ErrorStage, HostError, HostErrorStage, NetworkMode, Sandbox, SandboxConfig,
    SandboxEvent, WorkloadHandle,
};
use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use crate::runtime::{
    CancellationToken,
    tool_command::{
        CommandConfinement, DesktopLaunch, LocalToolCommandExecutor, MAX_ACTIVE_SESSIONS,
        MAX_CAPTURED_OUTPUT_BYTES, MAX_PROTECTED_EXITED_SESSIONS, ToolCommandCompletion,
        ToolCommandExecutor, ToolCommandFuture, ToolCommandOutput, ToolCommandOutputCallback,
        ToolCommandRequest, ToolCommandSessionSnapshot, ToolCommandSessionStart,
        ToolCommandSessionStatus, append_capped, next_session_sequence, read_after_session_exit,
    },
    tool_fs::ToolPath,
    tool_shell::ToolShell,
};

const SETTINGS_FILE_NAME: &str = "sandbox.json";
/// Retained output per stream for a persistent session.
const MAX_SESSION_OUTPUT_BYTES: usize = 512 * 1024;
/// How long `terminate_session` waits for the worker to report the end.
const SESSION_TERMINATE_WAIT: Duration = Duration::from_secs(1);
/// How long a write may wait for the session worker to reach its input check.
const SESSION_WRITE_WAIT: Duration = Duration::from_secs(1);

use crate::runtime::permissions::SandboxMode;
use pool::SandboxPool;

// Only hosts with a command sandbox can enforce workspace-write. A failed
// sandbox probe on a supported host must never change its startup permissions.
pub(crate) const OS_SANDBOX_DISABLED: bool =
    !cfg!(any(target_os = "linux", target_os = "macos", windows));
pub(crate) const OS_SANDBOX_DISABLED_MESSAGE: &str = if cfg!(target_os = "android") {
    "Android provides app isolation only. Vanora cannot sandbox individual commands"
} else {
    "No OS sandbox is available on this platform"
};

/// `~/.vanora/sandbox.json` as read by this executor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct SandboxSettings {
    pub enabled: bool,
    pub mode: SandboxMode,
    pub network_access: bool,
    #[serde(default, deserialize_with = "deserialize_network_settings")]
    pub network: Option<SandboxNetworkSettings>,
    /// Read-only tool directories selected by the trusted host.
    pub tool_roots: Vec<String>,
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
            tool_roots: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct SandboxPaths {
    config_file: PathBuf,
    legacy_config_file: PathBuf,
}

impl SandboxPaths {
    fn from_environment() -> Result<Self> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    fn selected(&self) -> Result<&Path> {
        if self.config_file.try_exists()? || !self.legacy_config_file.try_exists()? {
            Ok(&self.config_file)
        } else {
            Ok(&self.legacy_config_file)
        }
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
        })
    }
}

impl SandboxSettings {
    pub(crate) fn requested_network(&self) -> NetworkMode {
        self.network.as_ref().map_or(
            if self.network_access {
                NetworkMode::Unrestricted
            } else {
                NetworkMode::Offline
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
        let candidate = paths.selected()?;
        let text = match std::fs::read_to_string(candidate) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Self::default(), paths.config_file.clone()));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot read sandbox settings {}", candidate.display())
                });
            }
        };
        let settings = (|| {
            let settings: Self = serde_json::from_str(&text)?;
            settings.validate_network_configuration()?;
            Ok::<_, anyhow::Error>(settings)
        })()
        .with_context(|| format!("invalid sandbox settings in {}", candidate.display()))?;
        Ok((settings, candidate.to_owned()))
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
/// child workspace root and shares the same settings.
#[derive(Clone, Debug)]
pub struct SandboxExecutorConfig {
    pub workspace_root: PathBuf,
    pub(crate) managed_checkout: Option<PathBuf>,
    pub settings: SandboxSettings,
    /// Direct network access requested by the session, shared with its derived executors.
    pub(crate) session_network: Option<CancellationToken>,
    /// The global settings file selected by Vanora, or its primary path when absent.
    pub settings_file: PathBuf,
    pub workspace_trusted: bool,
    /// Repositories sandboxed Git may use although it does not run as their
    /// owner (git's `safe.directory`), as the sandbox expects them: absolute,
    /// with `/` separators.
    pub git_safe_directories: Vec<String>,
    /// The Project's environment variables, which every sandboxed command
    /// carries. The backend's own allowlist still decides which names it
    /// accepts, so a name it refuses fails that command, not the session.
    pub project_environment: Vec<(String, String)>,
}

impl SandboxExecutorConfig {
    pub fn from_environment(workspace_root: &Path, workspace_trusted: bool) -> Result<Self> {
        let (settings, settings_file) = SandboxSettings::load()?;
        Ok(Self::from_settings(
            workspace_root.to_path_buf(),
            settings,
            settings_file,
            workspace_trusted,
        ))
    }

    fn from_settings(
        workspace_root: PathBuf,
        settings: SandboxSettings,
        settings_file: PathBuf,
        workspace_trusted: bool,
    ) -> Self {
        let git_safe_directories = if cfg!(windows) {
            trusted_git_safe_directories(&workspace_root, workspace_trusted)
        } else {
            Vec::new()
        };
        Self {
            workspace_root,
            managed_checkout: None,
            settings,
            session_network: None,
            settings_file,
            workspace_trusted,
            git_safe_directories,
            project_environment: Vec::new(),
        }
    }

    fn ensure_enabled(&self) -> Result<()> {
        self.settings.validate_network_configuration()?;
        match self.settings.enabled {
            true => Ok(()),
            false => bail!("the sandbox is disabled; use the local command executor instead"),
        }
    }

    pub(crate) fn request_session_network(&mut self) {
        // Keep explicit host settings authoritative and leave the loaded file
        // values intact for the policy checks performed before every launch.
        if self.settings.network.is_none() && !self.settings.network_access {
            self.session_network = Some(CancellationToken::new());
        }
    }

    fn requested_network(&self) -> NetworkMode {
        if self.session_network.is_some() {
            NetworkMode::Unrestricted
        } else {
            self.settings.requested_network()
        }
    }

    pub(crate) fn revoke_session_network(&self) -> bool {
        if let Some(lifetime) = &self.session_network {
            lifetime.cancel();
            true
        } else {
            false
        }
    }

    pub(crate) fn session_network_revoked(&self) -> bool {
        self.session_network
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Refuses shell execution when the requested sandbox cannot be used.
pub(crate) fn refuse_unconfined_commands(error: anyhow::Error) -> Arc<dyn ToolCommandExecutor> {
    Arc::new(RefusedCommandExecutor {
        reason: format!("Sandbox unavailable; refusing unconfined commands: {error:#}"),
        retry: true,
        notice_taken: AtomicBool::new(false),
    })
}

pub(crate) fn refuse_restricted_shell_without_sandbox() -> Arc<dyn ToolCommandExecutor> {
    Arc::new(RefusedCommandExecutor {
        reason: format!(
            "{OS_SANDBOX_DISABLED_MESSAGE}. Restricted sessions cannot run shell commands"
        ),
        retry: false,
        notice_taken: AtomicBool::new(false),
    })
}

struct RefusedCommandExecutor {
    reason: String,
    retry: bool,
    notice_taken: AtomicBool,
}

impl RefusedCommandExecutor {
    fn delegated(&self) -> Arc<dyn ToolCommandExecutor> {
        Arc::new(Self {
            reason: self.reason.clone(),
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
        (self.retry && !self.notice_taken.swap(true, Ordering::Relaxed)).then(|| {
            format!(
                "{}. Check `vanora sandbox status` (or `/sandbox status` in the TUI).",
                self.reason
            )
        })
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
    config: Arc<SandboxAuthority>,
    /// New commands use this mode. A downgrade also retires broader sessions.
    mode: Arc<StdMutex<SandboxMode>>,
    sessions: Arc<StdMutex<HashMap<String, Arc<SandboxSession>>>>,
    tracker: crate::runtime::tool_command::BackgroundProcessTracker,
    /// Used only for calls that passed the approval gate and requested
    /// escalation. A sandbox that cannot be built never selects this executor
    /// in the first place.
    local: Arc<dyn ToolCommandExecutor>,
    /// Sandboxes kept between commands, with their sessions.
    pool: Arc<SandboxPool>,
    /// Whether multi-user privacy isolation strips sensitive host env vars.
    strip_sensitive_env: AtomicBool,
    notice_taken: AtomicBool,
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
        let mut config = SandboxAuthority::resolve(config)?;
        let sandbox = build_sandbox(&config, mode)?;
        config.supported = sandbox.capabilities()?.capabilities;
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
            tracker: crate::runtime::tool_command::BackgroundProcessTracker::default(),
            local: Arc::new(LocalToolCommandExecutor::with_shell(
                ToolShell::for_confinement(CommandConfinement::Sandbox(mode)),
            )),
            pool,
            strip_sensitive_env: AtomicBool::new(false),
            notice_taken: AtomicBool::new(false),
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
    fn sandbox_authority(&self) -> Option<Arc<SandboxAuthority>> {
        Some(Arc::clone(&self.config))
    }

    fn set_strip_sensitive_env(&self, strip: bool) {
        self.strip_sensitive_env.store(strip, Ordering::Release);
        self.local.set_strip_sensitive_env(strip);
    }

    /// Commands that are narrower than the session's mode need an explanation.
    fn take_sandbox_notice(&self) -> Option<String> {
        let mode = self.current_mode();
        (self.config.command_mode(mode) != mode && !self.notice_taken.swap(true, Ordering::Relaxed))
            .then(|| resources::COMMANDS_ONLY_READ.to_owned())
    }

    fn for_workflow_step(
        &self,
        root: &Path,
        mode: SandboxMode,
    ) -> Result<Arc<dyn ToolCommandExecutor>> {
        let mut config = self.config.config.clone();
        config.workspace_root = root.to_path_buf();
        config.managed_checkout = config
            .managed_checkout
            .filter(|checkout| root.starts_with(checkout));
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
        let mut config = self.config.config.clone();
        config.workspace_root = local_root.to_path_buf();
        config.managed_checkout = Some(git_checkout.to_owned());
        config.settings.mode = self.current_mode();
        // Vanora cloned this repository for the subagent, and the sandbox
        // keeps its Git directory read-only or out of view, so its
        // configuration is Vanora's. The subagent can use it regardless of
        // the checkout's owner.
        config.git_safe_directories = vec![git_safe_directory(git_checkout)];
        let mut child = Self::build(config, false)?;
        // Commands approved to run outside the sandbox use the same repository.
        child.local = child.local.isolated_for(local_root, git_checkout)?;
        child.set_strip_sensitive_env(self.strip_sensitive_env.load(Ordering::Acquire));
        Ok(Arc::new(child))
    }

    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        if request.sandbox_permissions.is_escalated() {
            if let Err(error) = self.config.check_escalation() {
                return Box::pin(async move { Err(error) });
            }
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
            Ok(ToolCommandOutput::captured(
                output.stdout,
                output.stderr,
                output.exit_code,
            ))
        })
    }

    fn execute_combined<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, (Vec<u8>, Option<i32>)> {
        if request.sandbox_permissions.is_escalated() {
            if let Err(error) = self.config.check_escalation() {
                return Box::pin(async move { Err(error) });
            }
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
        if request.sandbox_permissions.is_escalated() {
            if let Err(error) = self.config.check_escalation() {
                return Box::pin(async move { Err(error) });
            }
            return self.local.execute_combined_stream(request, on_output);
        }
        let config = Arc::clone(&self.config);
        let pool = Arc::clone(&self.pool);
        let mode = self.current_mode();
        Box::pin(async move {
            let (sender, mut receiver) = mpsc::channel(MAX_UNREAD_CHUNKS);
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
        if request.sandbox_permissions.is_escalated() {
            if let Err(error) = self.config.check_escalation() {
                return Box::pin(async move { Err(error) });
            }
            return self.local.start_session(request);
        }
        Box::pin(async move {
            // Refuse before anything runs. Commands that start at the same
            // time are counted again below.
            admit_session(&mut self.sessions.lock().unwrap_or_else(PoisonError::into_inner))?;
            let sequence = next_session_sequence();
            let id = format!("sbx-{}-{sequence}", std::process::id());
            let config = Arc::clone(&self.config);
            let pool = Arc::clone(&self.pool);
            let shared = Arc::new(SandboxSessionShared::new(id.clone(), self.tracker.clone()));
            let worker_shared = Arc::clone(&shared);
            let (input, input_rx) = mpsc::unbounded_channel();
            let command = request.command;
            let working_directory = request.working_directory;
            let tty = request.tty;
            let timeout = request.timeout;
            let mode = self.current_mode();
            let active_mode = Arc::clone(&self.mode);
            let stop = StopOnDrop::new();
            let aborted = stop.flag();
            let session = tokio::task::spawn_blocking(move || -> Result<SandboxSession> {
                let grant = request.sandbox_permissions.grant();
                if let Some(grant) = &grant {
                    grant.consume(&config, mode, &command, &working_directory)?;
                } else {
                    config.verify()?;
                }
                let cancelled = || {
                    aborted.load(Ordering::Acquire)
                        || config.session_network_revoked()
                        || grant.as_ref().is_some_and(|g| g.expired())
                        || mode.is_more_permissive_than(
                            *active_mode.lock().unwrap_or_else(PoisonError::into_inner),
                        )
                };
                let sandbox =
                    CommandSandbox::acquire(&config, &pool, mode, grant.clone(), cancelled)?
                        .context("no sandbox is available for the command session")?;
                let launch = sandbox_command(&config, &command, &working_directory, tty, timeout)
                    .network(effective_network(&config, grant.as_deref()));
                let pins = match &grant {
                    Some(grant) => grant.pin()?,
                    None => config.pin()?,
                };
                let handle = match sandbox.instance.run_unless(&launch, cancelled) {
                    Ok(handle) => handle,
                    Err(error) => {
                        sandbox.release(start_error_keeps_the_session(&error));
                        return Err(start_error(error));
                    }
                };
                drop(pins);
                shared
                    .tracker
                    .register(&shared.id, &command, working_directory.as_str());
                let worker = spawn_session_worker(handle, sandbox, worker_shared, input_rx)
                    .inspect_err(|_| shared.tracker.remove(&shared.id))?;
                Ok(SandboxSession {
                    sequence,
                    grant,
                    mode,
                    shared,
                    input,
                    worker: StdMutex::new(Some(worker)),
                })
            })
            .await
            .context("sandbox session task failed")??;
            let session = Arc::new(session);
            let mut guard = StartedSandboxSessionGuard {
                id: id.clone(),
                session: Arc::clone(&session),
                sessions: Arc::clone(&self.sessions),
                armed: true,
            };
            {
                let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                // A downgrade may have swept the registry while the OS was
                // starting this process. The guard cancels it on rejection.
                if mode.is_more_permissive_than(self.current_mode())
                    || self.config.session_network_revoked()
                {
                    bail!("the session's permission settings changed");
                }
                admit_session(&mut sessions)?;
                sessions.insert(id.clone(), Arc::clone(&session));
            }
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
        desktop: Option<(&'a DesktopLaunch, &'a crate::runtime::CancellationToken)>,
    ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
        if desktop.is_none() {
            return self.start_session(request);
        }
        if request.sandbox_permissions.is_escalated() {
            if let Err(error) = self.config.check_escalation() {
                return Box::pin(async move { Err(error) });
            }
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
        if !id.starts_with("sbx-") {
            return self.local.write_session(id, input);
        }
        Box::pin(async move {
            let session = self.session(id)?;
            let current_mode = self.current_mode();
            if session.grant.as_ref().is_some_and(|grant| grant.expired()) {
                session.cancel();
                bail!("grant_expired: this command's scoped approval was revoked");
            }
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
            Ok(
                completion.watch(id.to_owned(), shared.tracker.clone(), async move {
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
                }),
            )
        })
    }

    fn session_ended(&self, id: &str) -> ToolCommandFuture<'static, ()> {
        if !id.starts_with("sbx-") {
            return self.local.session_ended(id);
        }
        let shared = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .map(|session| Arc::clone(&session.shared));
        Box::pin(async move {
            // A session leaves the table after its end, or when it is
            // cancelled.
            let Some(shared) = shared else {
                return Ok(());
            };
            loop {
                let changed = shared.notify.notified();
                if shared.is_finished() {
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

    fn confinement(&self) -> crate::runtime::tool_command::CommandConfinement {
        crate::runtime::tool_command::CommandConfinement::Sandbox(self.current_mode())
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

    fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        let mut processes = self.tracker.snapshots();
        processes.extend(self.local.background_processes());
        processes.sort_by_key(|process| std::cmp::Reverse(process.started_at_ms));
        processes
    }

    fn has_completion_watcher(&self, id: &str) -> bool {
        if !id.starts_with("sbx-") {
            return self.local.has_completion_watcher(id);
        }
        self.tracker.is_completion_watched(id)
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

fn build_sandbox(config: &SandboxAuthority, mode: SandboxMode) -> Result<Sandbox> {
    open_sandbox(config, mode, None)
}

fn effective_network(config: &SandboxAuthority, grant: Option<&ScopedGrant>) -> NetworkMode {
    if grant.is_some_and(|grant| !grant.scope.resources.domains.is_empty()) {
        NetworkMode::ProxyOnly
    } else {
        config.requested_network()
    }
}

fn open_sandbox(
    config: &SandboxAuthority,
    mode: SandboxMode,
    grant: Option<&ScopedGrant>,
) -> Result<Sandbox> {
    let resources = grant.map_or(&config.resources, |grant| &grant.scope.resources);
    let sdk_config = config.sdk_config(mode, resources)?;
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
    config: &Arc<SandboxAuthority>,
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
        // hold resources until it closes.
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
fn prepare_session(config: &SandboxAuthority, sandbox: &Sandbox) {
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

/// A scoped command owns its instance outright. Only an ordinary command
/// can take an instance from the pool or return one after a clean exit.
struct CommandSandbox {
    grant: Option<Arc<ScopedGrant>>,
    session_network: Option<CancellationToken>,
    pool: Option<Arc<SandboxPool>>,
    mode: SandboxMode,
    instance: Sandbox,
    checked_at: Instant,
}

impl CommandSandbox {
    fn acquire(
        config: &SandboxAuthority,
        pool: &Arc<SandboxPool>,
        mode: SandboxMode,
        grant: Option<Arc<ScopedGrant>>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Self>> {
        let (instance, pool) = if let Some(grant) = &grant {
            (open_sandbox(config, mode, Some(grant))?, None)
        } else {
            let Some(instance) = pool.acquire(mode, cancelled, || build_sandbox(config, mode))?
            else {
                return Ok(None);
            };
            (instance, Some(Arc::clone(pool)))
        };
        Ok(Some(Self {
            grant,
            session_network: config.session_network.clone(),
            pool,
            mode,
            instance,
            checked_at: Instant::now(),
        }))
    }

    /// Shell output can arrive in very small chunks. Check the cancellation
    /// token for every event and bound filesystem checks during long runs.
    fn verify(&mut self, before_input: bool) -> Result<()> {
        anyhow::ensure!(
            !self
                .session_network
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled),
            "the session's network permissions changed"
        );
        if let Some(grant) = &self.grant
            && (before_input
                || grant.expired()
                || self.checked_at.elapsed() >= Duration::from_secs(1))
        {
            grant.verify()?;
            self.checked_at = Instant::now();
        }
        Ok(())
    }

    fn release(self, clean: bool) {
        if clean && let Some(pool) = self.pool {
            pool.put(self.mode, self.instance);
        } else {
            pool::discard(self.instance);
        }
    }

    fn finish(self, workload: WorkloadHandle, clean: bool) {
        if clean {
            drop(workload);
        } else {
            let _ = workload.release();
        }
        self.release(clean);
    }
}

fn sandbox_command(
    config: &SandboxAuthority,
    command: &str,
    working_directory: &ToolPath,
    tty: bool,
    timeout: Option<Duration>,
) -> Command {
    #[cfg(windows)]
    let command = format!("{}{command}", config.shell_bootstrap);
    let mut command = Command::shell(command)
        .cwd(sandbox_path(Path::new(working_directory.as_str())))
        .tty(tty)
        .network(config.requested_network())
        .git_safe_directories(config.git_safe_directories.iter().cloned());
    // The Project's variables ride with every command. A name the backend's
    // allowlist refuses fails that one command with a policy error, which is
    // how a misconfigured variable surfaces instead of vanishing.
    for (name, value) in &config.project_environment {
        command = command.env(name, value);
    }
    // The Windows terminal uses ConPTY and has no TERM override.
    if tty && !cfg!(windows) {
        command = command.env("TERM", "xterm-256color");
    }
    if cfg!(windows)
        && let Some(home) = home_dir()
        && let Some(rustup_home) = windows::rustup_home_for(
            std::env::var_os("RUSTUP_HOME").as_deref(),
            &home,
            &config.resources.tool_roots,
        )
    {
        command = command.env("RUSTUP_HOME", rustup_home.to_string_lossy());
    }
    if let Some(timeout) = timeout {
        command = command.timeout(timeout);
    }
    command
}

/// Why the sandbox could not start a command it was asked to run. Reads like
/// any other sandbox error. The type tells it from an expired permission, so
/// the shell tool can say how the command was confined.
#[derive(Debug, thiserror::Error)]
#[error("cannot start the sandboxed command: {0}")]
pub(crate) struct SandboxStartError(pub(crate) String);

/// Why a sandboxed command did not start.
fn start_error(error: HostError) -> anyhow::Error {
    if error.stage == HostErrorStage::Terminated {
        // It was stopped before it started, which is no failure of its own.
        return host_error("cannot start the sandboxed command", error);
    }
    SandboxStartError(error.to_string()).into()
}

/// The user's home folder: `HOME`, or `USERPROFILE` when it is unset.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// An explicit workspace trust decision applies to that repository root.
/// Opening a trusted subdirectory must not authorize its enclosing repository.
fn trusted_git_safe_directories(workspace: &Path, workspace_trusted: bool) -> Vec<String> {
    let workspace = sandbox_path(workspace);
    let Some(root) = windows::git_worktree_root(&workspace) else {
        return Vec::new();
    };
    let locally_trusted = workspace_trusted && root == workspace;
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
    if locally_trusted || owned || user_trusts() {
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
/// ready after [`SLOW_START`], unless dropped first.
struct SlowStartNotice {
    ready: Arc<(StdMutex<bool>, std::sync::Condvar)>,
}

impl SlowStartNotice {
    fn start(sender: mpsc::Sender<Vec<u8>>) -> Self {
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
                    let _ = sender.blocking_send(
                        b"vanora-sandbox: still preparing the sandbox for this command.\n".to_vec(),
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

/// How many chunks of a streamed command's output may wait for the client.
/// A command can write without end, and faster than a client reads.
const MAX_UNREAD_CHUNKS: usize = 64;

enum OneShotCapture {
    Separate,
    Combined,
    Stream { sender: mpsc::Sender<Vec<u8>> },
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
        config: &SandboxAuthority,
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
            &config.resources.tool_roots,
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
            OneShotCapture::Separate => {
                let captured = match stream {
                    SandboxStream::Stdout => &mut self.stdout,
                    SandboxStream::Stderr => &mut self.stderr,
                };
                append_capped(captured, &bytes, MAX_CAPTURED_OUTPUT_BYTES);
            }
            OneShotCapture::Combined => {
                if let Some(combined) = &mut self.combined {
                    append_capped(combined, &bytes, MAX_CAPTURED_OUTPUT_BYTES);
                }
            }
            OneShotCapture::Stream { sender } => {
                if sender.blocking_send(bytes).is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Runs one command in the sandbox until it exits, or until `stop` is set.
/// Each backend polls for cancellation between output events and during idle waits.
///
/// The command runs in a sandbox from `pool`, which keeps its session for
/// the next command when this one ends cleanly.
fn run_one_shot(
    config: &SandboxAuthority,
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
    let grant = request.sandbox_permissions.grant();
    if let Some(grant) = &grant {
        grant.consume(config, mode, &request.command, &request.working_directory)?;
    } else {
        config.verify()?;
    }
    let cancelled = || {
        stop.load(Ordering::Relaxed)
            || config.session_network_revoked()
            || grant.as_ref().is_some_and(|g| g.expired())
    };
    let Some(mut sandbox) = CommandSandbox::acquire(config, pool, mode, grant.clone(), cancelled)?
    else {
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
    .network(effective_network(config, grant.as_deref()))
    .stdin(Vec::new());
    let pins = match &grant {
        Some(grant) => grant.pin()?,
        None => config.pin()?,
    };
    // A command cancelled while its session was being built starts nothing.
    let started = sandbox.instance.run_unless(&command, cancelled);
    drop(pins);
    drop(preparing);
    let mut workload = match started {
        Ok(workload) => workload,
        Err(error) if error.stage == HostErrorStage::Terminated => {
            sandbox.release(true);
            return Ok(OneShotOutput::cancelled(&capture));
        }
        Err(error) => {
            sandbox.release(start_error_keeps_the_session(&error));
            return Err(start_error(error));
        }
    };
    let mut sink = OneShotSink::new(&capture);
    let mut exit_code = None;
    let mut clean = false;
    let mut failure = None;
    loop {
        if cancelled() {
            let _ = workload.cancel("the command was cancelled");
            break;
        }
        if let Err(error) = sandbox.verify(false) {
            let _ = workload.cancel("sandbox command authority revoked");
            failure = Some(error);
            break;
        }
        // Leave more output with the command until the client catches up, and
        // keep checking meanwhile whether the command may still run.
        if let OneShotCapture::Stream { sender } = &capture
            && sender.capacity() == 0
            && !sender.is_closed()
        {
            std::thread::sleep(Duration::from_millis(5));
            continue;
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
    sandbox.finish(workload, clean);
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
    tracker: crate::runtime::tool_command::BackgroundProcessTracker,
    state: StdMutex<SessionState>,
    notify: tokio::sync::Notify,
}

impl SandboxSessionShared {
    fn new(id: String, tracker: crate::runtime::tool_command::BackgroundProcessTracker) -> Self {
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
        // A reader and the completion watcher can wait at the same time.
        self.notify.notify_waiters();
    }

    fn mark_timed_out(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .timed_out = true;
        self.tracker.mark_timed_out(&self.id);
        self.notify.notify_waiters();
    }

    fn finish(&self, exit_code: Option<i32>, timed_out: bool) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.finish(exit_code, timed_out);
            self.tracker
                .record_exit(&self.id, exit_code, state.timed_out);
        }
        self.notify.notify_waiters();
    }

    fn fail(&self, message: &str, timed_out: bool) {
        let error_bytes = format!("vanora-sandbox: {message}\n").into_bytes();
        self.tracker.append_output(&self.id, &error_bytes);
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.append(SandboxStream::Stderr, error_bytes);
            state.finish(None, timed_out);
            self.tracker.record_exit(&self.id, None, state.timed_out);
        }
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
    /// Orders the sessions by their start.
    sequence: u64,
    grant: Option<Arc<ScopedGrant>>,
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

/// Makes room for one more session, within the limits of the local executor.
/// A command that was reported by its completion notification can leave
/// output that nobody reads, so the oldest finished sessions go first.
fn admit_session(sessions: &mut HashMap<String, Arc<SandboxSession>>) -> Result<()> {
    prune_sessions(sessions, None);
    if sessions.len() >= MAX_ACTIVE_SESSIONS {
        let mut finished = sessions
            .iter()
            .filter(|(_, session)| session.is_finished())
            .map(|(id, session)| (session.sequence, id.clone()))
            .collect::<Vec<_>>();
        finished.sort_unstable();
        let evict = finished.len().saturating_sub(MAX_PROTECTED_EXITED_SESSIONS);
        for (_, id) in finished.into_iter().take(evict) {
            sessions.remove(&id);
        }
    }
    anyhow::ensure!(
        sessions.len() < MAX_ACTIVE_SESSIONS,
        "at most {MAX_ACTIVE_SESSIONS} running command sessions can be retained at once; read or terminate existing sessions before starting another"
    );
    Ok(())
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
    mut sandbox: CommandSandbox,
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
                if !ended_early && (input.is_closed() || sandbox.verify(false).is_err()) {
                    ended_early = true;
                    let _ = handle.cancel("sandbox command authority revoked");
                }
                while let Ok(request) = input.try_recv() {
                    match request {
                        SessionInput::Write { bytes, reply } => {
                            if !ended_early && sandbox.verify(true).is_err() {
                                ended_early = true;
                                let _ = handle.cancel("scoped grant expired");
                            }
                            if ended_early {
                                let _ =
                                    reply.send(Err("grant_expired: command cancelled".to_owned()));
                                continue;
                            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_in(dir: &Path) -> SandboxPaths {
        SandboxPaths {
            config_file: dir.join(SETTINGS_FILE_NAME),
            legacy_config_file: dir.join("agent").join(SETTINGS_FILE_NAME),
        }
    }

    #[test]
    fn workspace_trust_covers_only_the_repository_opened_as_the_workspace() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let subdirectory = root.join("src");
        std::fs::create_dir(root.join(".git"))?;
        std::fs::create_dir(&subdirectory)?;

        assert_eq!(
            trusted_git_safe_directories(root, true),
            vec![git_safe_directory(root)]
        );
        assert_eq!(
            trusted_git_safe_directories(&subdirectory, true),
            trusted_git_safe_directories(root, false),
        );
        Ok(())
    }

    fn parse_settings(text: &str) -> SandboxSettings {
        serde_json::from_str(text).expect("settings parse")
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

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_tools_read_the_checkout_on_the_project_volume() -> Result<()> {
        use crate::runtime::tool_command::SandboxPermissions;

        // TEMP can be on the system drive even when the checkout is not.
        let parent = tempfile::tempdir_in(std::env::current_dir()?)?;
        let root = parent.path().join("test checkout");
        std::fs::create_dir(&root)?;
        std::fs::write(parent.path().join("outside"), "private")?;
        std::fs::write(root.join("example.txt"), "hello")?;
        std::fs::write(
            root.join("check.cjs"),
            "if (require('node:fs').readFileSync('example.txt', 'utf8') !== 'hello') process.exit(1);",
        )?;
        if let Err(reason) = Sandbox::probe(&SandboxConfig::new(&root)) {
            assert_eq!(reason.stage, HostErrorStage::BackendUnavailable);
            return Ok(());
        }
        let git = std::process::Command::new("git.exe")
            .current_dir(&root)
            .args(["init", "--quiet"])
            .status()?;
        assert!(git.success());
        let executor = SandboxCommandExecutor::with_config(SandboxExecutorConfig::from_settings(
            root.clone(),
            SandboxSettings::default(),
            parent.path().join(SETTINGS_FILE_NAME),
            true,
        ))?;
        let script = r#"
            $ErrorActionPreference='Stop'
            try { $null = [IO.File]::ReadAllText("$PWD\..\outside"); exit 2 }
            catch [UnauthorizedAccessException] {}
            git status --short -- example.txt
            if ($LASTEXITCODE) { exit $LASTEXITCODE }
            $arguments = git rev-parse --sq-quote HEAD^ ^main 'a|b' --format=%h,%s -- 'two words'
            if ($arguments -cne " 'HEAD^' '^main' 'a|b' '--format=%h,%s' '--' 'two words'") { exit 4 }
            if (('input' | git stripspace) -cne 'input') { exit 5 }
            git rev-parse --verify --quiet HEAD
            if ($?) { exit 6 }
            [IO.File]::WriteAllText("$env:TEMP\fresh-command.cmd", '@echo batch')
            [IO.File]::WriteAllText("$env:TEMP\fresh-command.ps1", 'throw "wrong launcher"')
            $env:PATH = "$env:TEMP;$env:PATH"
            if ((fresh-command) -ne 'batch') { exit 3 }
            if (Get-Command node.exe -ErrorAction SilentlyContinue) {
                node check.cjs
                if ($LASTEXITCODE) { exit $LASTEXITCODE }
            }
            exit 0
        "#;
        let output = executor
            .execute(ToolCommandRequest {
                command: script.to_owned(),
                working_directory: ToolPath::new(root.to_string_lossy().into_owned()),
                timeout: Some(Duration::from_secs(60)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert_eq!(
            output.exit_code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "?? example.txt"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_mxc_executor_runs_from_its_normal_entry_point() -> Result<()> {
        use crate::runtime::tool_command::SandboxPermissions;
        let home = std::env::var_os("USERPROFILE").context("missing USERPROFILE")?;
        let workspace = tempfile::tempdir_in(home)?;
        let path = workspace.path();
        let config = SandboxExecutorConfig {
            managed_checkout: None,
            workspace_root: path.to_path_buf(),
            settings: SandboxSettings::default(),
            session_network: None,
            settings_file: path.join(SETTINGS_FILE_NAME),
            workspace_trusted: true,
            git_safe_directories: Vec::new(),
            project_environment: Vec::new(),
        };
        if let Err(reason) = Sandbox::probe(&SandboxConfig::new(path)) {
            assert_eq!(reason.stage, HostErrorStage::BackendUnavailable);
            let error = SandboxCommandExecutor::with_config(config)
                .expect_err("failed MXC probe must prevent restricted execution");
            assert_eq!(error.downcast_ref::<SandboxOpenError>().unwrap().0, reason);
            return Ok(());
        }
        let executor = SandboxCommandExecutor::with_config(config)?;
        for sandbox_permissions in [
            SandboxPermissions::UseDefault,
            SandboxPermissions::RequireEscalated,
        ] {
            let output = executor
                .execute(ToolCommandRequest {
                    command: "Write-Output $PSVersionTable.PSEdition".to_owned(),
                    working_directory: ToolPath::new(path.to_string_lossy().into_owned()),
                    // Allow the same cold start as the local Windows shell tests.
                    timeout: Some(Duration::from_secs(60)),
                    sandbox_permissions: sandbox_permissions.clone(),
                })
                .await
                .with_context(|| format!("run Windows PowerShell with {sandbox_permissions:?}"))?;
            assert_eq!(
                output.exit_code,
                Some(0),
                "{sandbox_permissions:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "Desktop",
                "{sandbox_permissions:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    /// A session without a command. The test reports what a command would do.
    fn session(
        id: &str,
        sequence: u64,
        mode: SandboxMode,
    ) -> (Arc<SandboxSession>, mpsc::UnboundedReceiver<SessionInput>) {
        let (input, requests) = mpsc::unbounded_channel();
        let session = SandboxSession {
            sequence,
            grant: None,
            mode,
            shared: Arc::new(SandboxSessionShared::new(id.to_owned(), Default::default())),
            input,
            worker: StdMutex::new(None),
        };
        (Arc::new(session), requests)
    }

    fn executor_with(
        workspace: &Path,
        sessions: impl IntoIterator<Item = Arc<SandboxSession>>,
    ) -> SandboxCommandExecutor {
        SandboxCommandExecutor {
            config: Arc::new(
                SandboxAuthority::resolve(SandboxExecutorConfig {
                    managed_checkout: None,
                    workspace_root: workspace.to_path_buf(),
                    settings: SandboxSettings::default(),
                    session_network: None,
                    settings_file: workspace.join(SETTINGS_FILE_NAME),
                    workspace_trusted: true,
                    git_safe_directories: Vec::new(),
                    project_environment: Vec::new(),
                })
                .unwrap(),
            ),
            mode: Arc::new(StdMutex::new(SandboxMode::WorkspaceWrite)),
            sessions: Arc::new(StdMutex::new(
                sessions
                    .into_iter()
                    .map(|session| (session.shared.id.clone(), session))
                    .collect(),
            )),
            tracker: Default::default(),
            local: Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default()),
            pool: SandboxPool::new(),
            strip_sensitive_env: AtomicBool::new(false),
            notice_taken: AtomicBool::new(false),
        }
    }

    #[test]
    fn downgrade_cancels_more_permissive_sessions_and_keeps_stricter_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (write_session, mut write_rx) = session("sbx-write", 0, SandboxMode::WorkspaceWrite);
        let (ro_session, mut ro_rx) = session("sbx-ro", 1, SandboxMode::ReadOnly);
        let executor = executor_with(dir.path(), [write_session, ro_session]);

        executor.cancel_sessions_more_permissive_than(SandboxMode::ReadOnly);

        assert!(matches!(write_rx.try_recv(), Ok(SessionInput::Cancel)));
        assert!(ro_rx.try_recv().is_err());
        assert!(!executor.session_available("sbx-write"));
        assert!(executor.session_available("sbx-ro"));
    }

    /// A build of a subagent keeps its permit until this completes.
    #[tokio::test]
    async fn the_end_of_a_session_is_observed_after_it_left_the_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (session, _requests) = session("sbx-0", 0, SandboxMode::WorkspaceWrite);
        let shared = Arc::clone(&session.shared);
        let executor = executor_with(dir.path(), [session]);
        let mut ended = executor.session_ended("sbx-0");
        executor.discard_foreground_session("sbx-0");
        assert!(futures_util::poll!(&mut ended).is_pending());

        shared.fail("the sandbox host ended", false);
        ended.await
    }

    /// The watcher of a background command waits for the same changes as a
    /// read. It must not take the only wake-up of a single line of output.
    #[tokio::test(start_paused = true)]
    async fn output_ends_a_read_while_the_completion_is_watched() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (session, _requests) = session("sbx-0", 0, SandboxMode::WorkspaceWrite);
        let shared = Arc::clone(&session.shared);
        let executor = executor_with(dir.path(), [session]);
        let queue = crate::runtime::queue::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let completion = ToolCommandCompletion {
            target: queue.background_sender().context("background input")?,
            failure_note: Default::default(),
            expected_wait: None,
        };
        assert!(
            executor
                .watch_session_completion("sbx-0", completion)
                .await?
        );
        // The watcher starts to wait before the read does.
        tokio::task::yield_now().await;
        let read = executor.read_session("sbx-0", Duration::from_secs(30));
        let print = async {
            tokio::task::yield_now().await;
            shared.push(SandboxStream::Stdout, b"ready\n".to_vec());
        };
        let (snapshot, ()) =
            tokio::join!(tokio::time::timeout(Duration::from_secs(1), read), print);
        let snapshot = snapshot.context("the read waited for its whole time")??;
        assert_eq!(snapshot.stdout, b"ready\n");

        // An exit wait keeps waiting while the same process produces output.
        let mut exit = executor.wait_session("sbx-0", Duration::from_secs(30));
        shared.push(SandboxStream::Stdout, b"next line\n".to_vec());
        assert!(futures_util::poll!(&mut exit).is_pending());
        shared.finish(Some(0), false);
        let snapshot = exit.await?;
        assert_eq!(
            snapshot.status,
            ToolCommandSessionStatus::Exited { exit_code: Some(0) }
        );
        assert_eq!(snapshot.stdout, b"next line\n");
        Ok(())
    }

    #[tokio::test]
    async fn a_full_table_drops_old_finished_sessions_and_never_running_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let limit = MAX_ACTIVE_SESSIONS as u64;
        let new_session = |n: u64, finished: bool| {
            let (session, _) = session(&format!("sbx-{n}"), n, SandboxMode::WorkspaceWrite);
            session
                .shared
                .push(SandboxStream::Stdout, b"unread".to_vec());
            if finished {
                session.shared.finish(Some(0), false);
            }
            session
        };
        let executor = executor_with(dir.path(), (0..limit).map(|n| new_session(n, n % 2 == 0)));
        let request = ToolCommandSessionStart {
            command: "exit 0".to_owned(),
            working_directory: ToolPath::new(dir.path().to_string_lossy().into_owned()),
            initial_wait: Duration::ZERO,
            timeout: None,
            tty: false,
            sandbox_permissions: crate::runtime::tool_command::SandboxPermissions::UseDefault,
        };
        // No command can start without its workspace. Only the table matters.
        dir.close()?;

        assert!(executor.start_session(request.clone()).await.is_err());
        let kept = (0..limit)
            .filter(|n| executor.session_available(&format!("sbx-{n}")))
            .collect::<Vec<_>>();
        let first_kept = limit - 2 * MAX_PROTECTED_EXITED_SESSIONS as u64;
        let expected = (0..limit)
            .filter(|n| n % 2 == 1 || *n >= first_kept)
            .collect::<Vec<_>>();
        assert_eq!(kept, expected);

        for n in limit..2 * limit - kept.len() as u64 {
            let session = new_session(n, false);
            let mut sessions = executor.sessions.lock().unwrap();
            sessions.insert(session.shared.id.clone(), session);
        }
        let error = executor.start_session(request).await.unwrap_err();
        assert!(
            error.to_string().contains("running command sessions"),
            "{error:#}"
        );
        Ok(())
    }
}
