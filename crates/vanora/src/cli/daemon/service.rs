//! User-level OS service management for `vanora daemon`.
//!
//! All three platform backends (`systemd --user` on Linux, `launchd` LaunchAgents
//! on macOS, and `HKCU\...\Run` with a detached supervisor on Windows) compile on
//! every target so unit tests and Clippy check all of them uniformly.

use std::{
    env,
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const SYSTEMD_UNIT_NAME: &str = "vanora.service";
const SYSTEMD_DAEMON_FILE_PREFIX: &str = "# vanora-daemon-file: ";
const LAUNCHD_LABEL: &str = "com.vanora.daemon";
const LAUNCHD_DAEMON_FILE_PREFIX: &str = "<!-- vanora-daemon-file: ";
const LAUNCHD_DAEMON_FILE_SUFFIX: &str = " -->";
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const WINDOWS_STARTUP_APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const WINDOWS_RUN_VALUE: &str = "VanoraDaemon";
const SERVICE_STOP_TIMEOUT_SECS: u64 = 65;
const SERVICE_RESTART_DELAY_SECS: u64 = 2;

/// Maximum consecutive quick failures before the Windows supervisor stops
/// respawning a broken daemon configuration.
pub(super) const SUPERVISOR_MAX_RAPID_FAILURES: u32 = 5;
const SUPERVISOR_HEALTHY_RUN: Duration = Duration::from_secs(10);
const SUPERVISOR_RESTART_DELAY: Duration = Duration::from_secs(SERVICE_RESTART_DELAY_SECS);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ServicePlatform {
    Systemd,
    Launchd,
    WindowsRun,
    Unsupported,
}

impl ServicePlatform {
    pub(super) fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Systemd
        } else if cfg!(target_os = "macos") {
            Self::Launchd
        } else if cfg!(windows) {
            Self::WindowsRun
        } else {
            Self::Unsupported
        }
    }

    pub(super) fn manager_name(self) -> Option<&'static str> {
        match self {
            Self::Systemd => Some("systemd"),
            Self::Launchd => Some("launchd"),
            Self::WindowsRun => Some("windows-run"),
            Self::Unsupported => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ServiceStatus {
    pub(super) enabled: bool,
    pub(super) manager: Option<&'static str>,
    pub(super) config_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub(super) struct ServiceEnv {
    pub(super) platform: ServicePlatform,
    pub(super) executable: PathBuf,
    pub(super) daemon_file: PathBuf,
    pub(super) log_file: PathBuf,
    pub(super) explicit_agent_dir: Option<PathBuf>,
    pub(super) path_env: Option<String>,
    pub(super) home_dir: PathBuf,
    pub(super) xdg_config_home: Option<PathBuf>,
    pub(super) appdata_dir: Option<PathBuf>,
    pub(super) euid: u32,
}

impl ServiceEnv {
    pub(super) fn from_process(daemon_file: &Path, log_file: &Path) -> Result<Self> {
        let executable = env::current_exe().context("locate the vanora executable")?;
        let home_dir = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .context("could not determine the user home directory")?;
        let xdg_config_home = env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            // The XDG Base Directory Specification ignores relative paths.
            .filter(|path| path.is_absolute());
        let appdata_dir = env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let path_env = env::var("PATH").ok().filter(|value| !value.is_empty());
        Ok(Self {
            platform: ServicePlatform::current(),
            executable,
            daemon_file: daemon_file.to_path_buf(),
            log_file: log_file.to_path_buf(),
            explicit_agent_dir: crate::runtime::explicit_agent_dir(),
            path_env,
            home_dir,
            xdg_config_home,
            appdata_dir,
            euid: crate::runtime::daemon::current_effective_uid().unwrap_or(0),
        })
    }

    pub(super) fn config_path(&self) -> Option<PathBuf> {
        match self.platform {
            ServicePlatform::Systemd => {
                let config_home = self
                    .xdg_config_home
                    .clone()
                    .unwrap_or_else(|| self.home_dir.join(".config"));
                Some(
                    config_home
                        .join("systemd")
                        .join("user")
                        .join(SYSTEMD_UNIT_NAME),
                )
            }
            ServicePlatform::Launchd => Some(
                self.home_dir
                    .join("Library")
                    .join("LaunchAgents")
                    .join(format!("{LAUNCHD_LABEL}.plist")),
            ),
            ServicePlatform::WindowsRun => Some(match &self.appdata_dir {
                Some(dir) => dir.join("Vanora").join("daemon-service.json"),
                None => self.home_dir.join(".vanora").join("daemon-service.json"),
            }),
            ServicePlatform::Unsupported => None,
        }
    }

    fn launchd_domain(&self) -> String {
        format!("gui/{}", self.euid)
    }

    fn launchd_service_target(&self) -> String {
        format!("gui/{}/{LAUNCHD_LABEL}", self.euid)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct CommandOutput {
    pub(super) success: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl CommandOutput {
    fn diagnostic(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_owned();
        }
        let stdout = self.stdout.trim();
        if !stdout.is_empty() {
            return stdout.to_owned();
        }
        "command exited with a non-zero status".to_owned()
    }
}

pub(super) trait ServiceRunner {
    fn run(&self, program: &str, args: &[OsString]) -> Result<CommandOutput>;
    fn spawn_windows_supervisor(
        &self,
        executable: &Path,
        daemon_file: &Path,
        agent_dir: Option<&Path>,
    ) -> Result<()>;
}

pub(super) struct OsServiceRunner;

impl ServiceRunner for OsServiceRunner {
    fn run(&self, program: &str, args: &[OsString]) -> Result<CommandOutput> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("execute `{program}`"))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn spawn_windows_supervisor(
        &self,
        executable: &Path,
        daemon_file: &Path,
        agent_dir: Option<&Path>,
    ) -> Result<()> {
        let mut command = Command::new(executable);
        if let Some(dir) = agent_dir {
            command.env("VANORA_AGENT_DIR", dir);
        }
        // Keep the supervisor independent from any Git hook or terminal session
        // that happened to invoke `vanora daemon`.
        for name in crate::runtime::REDIRECTING_GIT_VARIABLES {
            command.env_remove(name);
        }
        command
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .env_remove("VANORA_RELAY_ACCESS_TOKEN")
            .args(["daemon", "supervise", "--daemon-file"])
            .arg(daemon_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::runtime::daemon::spawn_detached(&mut command)
            .context("start the Vanora daemon supervisor")?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SupervisorAction {
    StopClean,
    RestartAfter(Duration),
    GiveUp,
}

/// Crash-restart policy for the Windows detached supervisor, matching systemd's
/// `Restart=on-failure` and burst protection.
#[derive(Clone, Debug, Default)]
pub(super) struct SupervisorBackoff {
    rapid_failures: u32,
}

impl SupervisorBackoff {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn record_exit(&mut self, success: bool, runtime: Duration) -> SupervisorAction {
        if success {
            self.rapid_failures = 0;
            return SupervisorAction::StopClean;
        }
        if runtime >= SUPERVISOR_HEALTHY_RUN {
            self.rapid_failures = 1;
        } else {
            self.rapid_failures = self.rapid_failures.saturating_add(1);
        }
        if self.rapid_failures >= SUPERVISOR_MAX_RAPID_FAILURES {
            SupervisorAction::GiveUp
        } else {
            SupervisorAction::RestartAfter(SUPERVISOR_RESTART_DELAY)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowsServiceMetadata {
    daemon_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_dir: Option<PathBuf>,
    executable: PathBuf,
}

/// Normalizes a daemon discovery path even when the file itself does not yet
/// exist, resolving symlinks along its deepest existing ancestor.
pub(super) fn normalize_daemon_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = Some(path);
    while let Some(candidate) = cursor {
        if candidate.exists() {
            let base = dunce::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
            let mut result = base;
            for part in missing.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        if let Some(name) = candidate.file_name() {
            missing.push(name.to_os_string());
        } else {
            break;
        }
        cursor = candidate.parent();
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    clean
}

pub(super) fn same_daemon_file(platform: ServicePlatform, left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let left = normalize_daemon_path(left);
    let right = normalize_daemon_path(right);
    if platform == ServicePlatform::WindowsRun {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

pub(super) fn service_status_default(daemon_file: &Path, log_file: &Path) -> ServiceStatus {
    let platform = ServicePlatform::current();
    let Ok(env) = ServiceEnv::from_process(daemon_file, log_file) else {
        return ServiceStatus {
            enabled: false,
            manager: platform.manager_name(),
            config_path: None,
        };
    };
    status(&env, &OsServiceRunner)
}

pub(super) fn is_enabled_for_default(daemon_file: &Path, log_file: &Path) -> Result<bool> {
    if ServicePlatform::current() == ServicePlatform::Unsupported {
        return Ok(false);
    }
    let Ok(env) = ServiceEnv::from_process(daemon_file, log_file) else {
        return Ok(false);
    };
    Ok(status(&env, &OsServiceRunner).enabled)
}

pub(super) fn installed_daemon_file_default(
    daemon_file: &Path,
    log_file: &Path,
) -> Result<Option<PathBuf>> {
    if ServicePlatform::current() == ServicePlatform::Unsupported {
        return Ok(None);
    }
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    installed_daemon_file(&env)
}

pub(super) fn is_active_default(daemon_file: &Path, log_file: &Path) -> Result<bool> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    is_service_active(&env, &OsServiceRunner)
}

pub(super) fn requires_manual_stop_before_restart() -> bool {
    matches!(
        ServicePlatform::current(),
        ServicePlatform::Launchd | ServicePlatform::WindowsRun
    )
}

pub(super) fn config_matches_current_default(daemon_file: &Path, log_file: &Path) -> Result<bool> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    config_matches_current(&env)
}

pub(super) fn enable_managed(
    daemon_file: &Path,
    log_file: &Path,
    already_running: bool,
) -> Result<bool> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    install_and_start(&env, &OsServiceRunner, already_running)
}

pub(super) fn disable_managed(daemon_file: &Path, log_file: &Path) -> Result<bool> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    uninstall(&env, &OsServiceRunner)
}

pub(super) fn start_managed(daemon_file: &Path, log_file: &Path) -> Result<()> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    start(&env, &OsServiceRunner)
}

pub(super) fn stop_managed(daemon_file: &Path, log_file: &Path) -> Result<()> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    stop(&env, &OsServiceRunner)
}

pub(super) fn restart_managed(daemon_file: &Path, log_file: &Path) -> Result<()> {
    let env = ServiceEnv::from_process(daemon_file, log_file)?;
    restart(&env, &OsServiceRunner)
}

pub(super) fn spawn_windows_supervisor_default(
    daemon_file: &Path,
    agent_dir: Option<&Path>,
) -> Result<()> {
    let executable = env::current_exe().context("locate the vanora executable")?;
    OsServiceRunner.spawn_windows_supervisor(&executable, daemon_file, agent_dir)
}

pub(super) fn status(env: &ServiceEnv, runner: &dyn ServiceRunner) -> ServiceStatus {
    let manager = env.platform.manager_name();
    let config_path = env.config_path();
    let enabled = match env.platform {
        ServicePlatform::Systemd => systemd_is_enabled(env, runner),
        ServicePlatform::Launchd => launchd_is_enabled(env),
        ServicePlatform::WindowsRun => windows_is_enabled(env, runner),
        ServicePlatform::Unsupported => false,
    };
    ServiceStatus {
        enabled,
        manager,
        config_path,
    }
}

pub(super) fn installed_daemon_file(env: &ServiceEnv) -> Result<Option<PathBuf>> {
    let Some(path) = env.config_path() else {
        return Ok(None);
    };
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Vanora service configuration {}", path.display()));
        }
    };
    let parsed = match env.platform {
        ServicePlatform::Systemd => parse_systemd_daemon_file(&contents),
        ServicePlatform::Launchd => parse_launchd_daemon_file(&contents),
        ServicePlatform::WindowsRun => serde_json::from_str::<WindowsServiceMetadata>(&contents)
            .ok()
            .map(|meta| meta.daemon_file),
        ServicePlatform::Unsupported => None,
    };
    Ok(parsed)
}

pub(super) fn is_service_active(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    match env.platform {
        ServicePlatform::Systemd => {
            let args = os_args(["--user", "is-active", SYSTEMD_UNIT_NAME]);
            Ok(runner.run("systemctl", &args)?.success)
        }
        ServicePlatform::Launchd => {
            let target = env.launchd_service_target();
            let args = os_args(["print", target.as_str()]);
            Ok(runner.run("launchctl", &args)?.success)
        }
        ServicePlatform::WindowsRun | ServicePlatform::Unsupported => Ok(false),
    }
}

pub(super) fn config_matches_current(env: &ServiceEnv) -> Result<bool> {
    let Some(path) = env.config_path() else {
        return Ok(false);
    };
    let Ok(existing) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let rendered = match env.platform {
        ServicePlatform::Systemd => render_systemd_unit(env)?,
        ServicePlatform::Launchd => render_launchd_plist(env)?,
        ServicePlatform::WindowsRun => render_windows_metadata(env)?,
        ServicePlatform::Unsupported => return Ok(false),
    };
    Ok(existing == rendered)
}

/// Installs or updates the user service definition and ensures it is running.
/// Returns `true` when the running service was restarted or freshly started to
/// pick up a new configuration.
pub(super) fn install_and_start(
    env: &ServiceEnv,
    runner: &dyn ServiceRunner,
    already_running: bool,
) -> Result<bool> {
    match env.platform {
        ServicePlatform::Systemd => systemd_install_and_start(env, runner),
        ServicePlatform::Launchd => launchd_install_and_start(env, runner, already_running),
        ServicePlatform::WindowsRun => windows_install_and_start(env, runner, already_running),
        ServicePlatform::Unsupported => {
            bail!("`vanora daemon enable` is not supported on this operating system")
        }
    }
}

pub(super) fn uninstall(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    match env.platform {
        ServicePlatform::Systemd => systemd_uninstall(env, runner),
        ServicePlatform::Launchd => launchd_uninstall(env, runner),
        ServicePlatform::WindowsRun => windows_uninstall(env, runner),
        ServicePlatform::Unsupported => {
            bail!("`vanora daemon disable` is not supported on this operating system")
        }
    }
}

pub(super) fn start(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<()> {
    match env.platform {
        ServicePlatform::Systemd => {
            let output = runner.run(
                "systemctl",
                &os_args(["--user", "start", SYSTEMD_UNIT_NAME]),
            )?;
            ensure!(
                output.success,
                "failed to start {SYSTEMD_UNIT_NAME}: {}; run `vanora daemon enable` to refresh the service configuration",
                output.diagnostic()
            );
            Ok(())
        }
        ServicePlatform::Launchd => launchd_start(env, runner),
        ServicePlatform::WindowsRun => runner.spawn_windows_supervisor(
            &env.executable,
            &env.daemon_file,
            env.explicit_agent_dir.as_deref(),
        ),
        ServicePlatform::Unsupported => {
            bail!("user-level services are not supported on this operating system")
        }
    }
}

pub(super) fn stop(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<()> {
    match env.platform {
        ServicePlatform::Systemd => {
            let output =
                runner.run("systemctl", &os_args(["--user", "stop", SYSTEMD_UNIT_NAME]))?;
            ensure!(
                output.success,
                "failed to stop {SYSTEMD_UNIT_NAME}: {}",
                output.diagnostic()
            );
            Ok(())
        }
        // On macOS (`KeepAlive.SuccessfulExit = false`) and Windows (detached
        // supervisor), stopping the live daemon gracefully exits with code 0 so
        // the supervisor does not respawn it while login autostart stays enabled.
        ServicePlatform::Launchd | ServicePlatform::WindowsRun => Ok(()),
        ServicePlatform::Unsupported => Ok(()),
    }
}

pub(super) fn restart(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<()> {
    match env.platform {
        ServicePlatform::Systemd => {
            let output = runner.run(
                "systemctl",
                &os_args(["--user", "restart", SYSTEMD_UNIT_NAME]),
            )?;
            ensure!(
                output.success,
                "failed to restart {SYSTEMD_UNIT_NAME}: {}",
                output.diagnostic()
            );
            Ok(())
        }
        ServicePlatform::Launchd => launchd_start(env, runner),
        ServicePlatform::WindowsRun => runner.spawn_windows_supervisor(
            &env.executable,
            &env.daemon_file,
            env.explicit_agent_dir.as_deref(),
        ),
        ServicePlatform::Unsupported => {
            bail!("user-level services are not supported on this operating system")
        }
    }
}

fn systemd_is_enabled(env: &ServiceEnv, runner: &dyn ServiceRunner) -> bool {
    let Some(unit_path) = env.config_path() else {
        return false;
    };
    let Ok(contents) = fs::read_to_string(&unit_path) else {
        return false;
    };
    let Some(managed_file) = parse_systemd_daemon_file(&contents) else {
        return false;
    };
    if !same_daemon_file(env.platform, &managed_file, &env.daemon_file) {
        return false;
    }
    runner
        .run(
            "systemctl",
            &os_args(["--user", "is-enabled", SYSTEMD_UNIT_NAME]),
        )
        .is_ok_and(|output| output.success)
}

fn systemd_install_and_start(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    let unit_path = env
        .config_path()
        .context("could not resolve the systemd user unit path")?;
    let rendered = render_systemd_unit(env)?;
    let previous = fs::read_to_string(&unit_path).ok();
    let changed = previous.as_deref() != Some(rendered.as_str());
    write_atomic(&unit_path, rendered.as_bytes())?;

    let reload = runner.run("systemctl", &os_args(["--user", "daemon-reload"]))?;
    ensure!(
        reload.success,
        "failed to reload the systemd user manager (is `systemd --user` running?): {}",
        reload.diagnostic()
    );

    let enable = runner.run(
        "systemctl",
        &os_args(["--user", "enable", SYSTEMD_UNIT_NAME]),
    )?;
    ensure!(
        enable.success,
        "failed to enable {SYSTEMD_UNIT_NAME}: {}",
        enable.diagnostic()
    );

    let is_active = runner
        .run(
            "systemctl",
            &os_args(["--user", "is-active", SYSTEMD_UNIT_NAME]),
        )?
        .success;
    if is_active && changed {
        let restart = runner.run(
            "systemctl",
            &os_args(["--user", "restart", SYSTEMD_UNIT_NAME]),
        )?;
        ensure!(
            restart.success,
            "failed to restart {SYSTEMD_UNIT_NAME}: {}",
            restart.diagnostic()
        );
        Ok(true)
    } else {
        let start = runner.run(
            "systemctl",
            &os_args(["--user", "start", SYSTEMD_UNIT_NAME]),
        )?;
        ensure!(
            start.success,
            "failed to start {SYSTEMD_UNIT_NAME}: {}",
            start.diagnostic()
        );
        Ok(!is_active)
    }
}

fn systemd_uninstall(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    let unit_path = env
        .config_path()
        .context("could not resolve the systemd user unit path")?;
    let contents = match fs::read_to_string(&unit_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read systemd unit {}", unit_path.display()));
        }
    };
    if let Some(managed_file) = parse_systemd_daemon_file(&contents)
        && !same_daemon_file(env.platform, &managed_file, &env.daemon_file)
    {
        bail!(
            "Vanora daemon service is enabled for another discovery file ({}); unset VANORA_DAEMON_FILE or disable that instance first",
            managed_file.display()
        );
    }

    let _ = runner.run(
        "systemctl",
        &os_args(["--user", "disable", "--now", SYSTEMD_UNIT_NAME]),
    );
    remove_if_exists(&unit_path)?;
    let _ = runner.run("systemctl", &os_args(["--user", "daemon-reload"]));
    let _ = runner.run(
        "systemctl",
        &os_args(["--user", "reset-failed", SYSTEMD_UNIT_NAME]),
    );
    Ok(true)
}

fn launchd_is_enabled(env: &ServiceEnv) -> bool {
    let Some(plist_path) = env.config_path() else {
        return false;
    };
    let Ok(contents) = fs::read_to_string(&plist_path) else {
        return false;
    };
    let Some(managed_file) = parse_launchd_daemon_file(&contents) else {
        return false;
    };
    same_daemon_file(env.platform, &managed_file, &env.daemon_file)
}

fn launchd_install_and_start(
    env: &ServiceEnv,
    runner: &dyn ServiceRunner,
    already_running: bool,
) -> Result<bool> {
    let plist_path = env
        .config_path()
        .context("could not resolve the launchd LaunchAgent path")?;
    let rendered = render_launchd_plist(env)?;
    let previous = fs::read_to_string(&plist_path).ok();
    let changed = previous.as_deref() != Some(rendered.as_str());
    let target = env.launchd_service_target();
    let domain = env.launchd_domain();
    let loaded = runner
        .run("launchctl", &os_args(["print", target.as_str()]))
        .is_ok_and(|output| output.success);

    if already_running && !changed && loaded {
        let _ = runner.run("launchctl", &os_args(["enable", target.as_str()]));
        return Ok(false);
    }

    if loaded {
        let _ = runner.run("launchctl", &os_args(["bootout", target.as_str()]));
    }
    write_atomic(&plist_path, rendered.as_bytes())?;
    let _ = runner.run("launchctl", &os_args(["enable", target.as_str()]));

    let mut bootstrap_args = vec![OsString::from("bootstrap"), OsString::from(domain)];
    bootstrap_args.push(plist_path.as_os_str().to_os_string());
    let bootstrap = runner.run("launchctl", &bootstrap_args)?;
    ensure!(
        bootstrap.success,
        "failed to load launchd service {LAUNCHD_LABEL}: {}",
        bootstrap.diagnostic()
    );
    Ok(true)
}

fn launchd_start(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<()> {
    let plist_path = env
        .config_path()
        .context("could not resolve the launchd LaunchAgent path")?;
    let target = env.launchd_service_target();
    let loaded = runner
        .run("launchctl", &os_args(["print", target.as_str()]))
        .is_ok_and(|output| output.success);
    if loaded {
        let output = runner.run("launchctl", &os_args(["kickstart", target.as_str()]))?;
        ensure!(
            output.success,
            "failed to start launchd service {LAUNCHD_LABEL}: {}",
            output.diagnostic()
        );
        return Ok(());
    }
    let domain = env.launchd_domain();
    let mut bootstrap_args = vec![OsString::from("bootstrap"), OsString::from(domain)];
    bootstrap_args.push(plist_path.as_os_str().to_os_string());
    let output = runner.run("launchctl", &bootstrap_args)?;
    ensure!(
        output.success,
        "failed to load launchd service {LAUNCHD_LABEL}: {}; run `vanora daemon enable` to refresh the service configuration",
        output.diagnostic()
    );
    Ok(())
}

fn launchd_uninstall(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    let plist_path = env
        .config_path()
        .context("could not resolve the launchd LaunchAgent path")?;
    let contents = match fs::read_to_string(&plist_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read launchd plist {}", plist_path.display()));
        }
    };
    if let Some(managed_file) = parse_launchd_daemon_file(&contents)
        && !same_daemon_file(env.platform, &managed_file, &env.daemon_file)
    {
        bail!(
            "Vanora daemon service is enabled for another discovery file ({}); unset VANORA_DAEMON_FILE or disable that instance first",
            managed_file.display()
        );
    }
    let target = env.launchd_service_target();
    let _ = runner.run("launchctl", &os_args(["bootout", target.as_str()]));
    remove_if_exists(&plist_path)?;
    Ok(true)
}

fn windows_is_enabled(env: &ServiceEnv, runner: &dyn ServiceRunner) -> bool {
    let Some(metadata_path) = env.config_path() else {
        return false;
    };
    let Ok(contents) = fs::read_to_string(&metadata_path) else {
        return false;
    };
    let Ok(metadata) = serde_json::from_str::<WindowsServiceMetadata>(&contents) else {
        return false;
    };
    if !same_daemon_file(env.platform, &metadata.daemon_file, &env.daemon_file) {
        return false;
    }
    runner
        .run(
            "reg",
            &os_args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE]),
        )
        .is_ok_and(|output| output.success)
}

fn windows_install_and_start(
    env: &ServiceEnv,
    runner: &dyn ServiceRunner,
    already_running: bool,
) -> Result<bool> {
    let metadata_path = env
        .config_path()
        .context("could not resolve the Windows service metadata path")?;
    let rendered = render_windows_metadata(env)?;
    let previous = fs::read_to_string(&metadata_path).ok();
    let changed = previous.as_deref() != Some(rendered.as_str());
    let run_command = format_windows_run_command(env)?;

    write_atomic(&metadata_path, rendered.as_bytes())?;
    let add = runner.run(
        "reg",
        &os_args([
            "add",
            WINDOWS_RUN_KEY,
            "/v",
            WINDOWS_RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            run_command.as_str(),
            "/f",
        ]),
    )?;
    ensure!(
        add.success,
        "failed to register the Windows startup entry: {}",
        add.diagnostic()
    );
    // Clear any disabled override written by Windows Task Manager / Startup Apps.
    let _ = runner.run(
        "reg",
        &os_args([
            "delete",
            WINDOWS_STARTUP_APPROVED_KEY,
            "/v",
            WINDOWS_RUN_VALUE,
            "/f",
        ]),
    );

    if already_running && !changed {
        return Ok(false);
    }

    runner.spawn_windows_supervisor(
        &env.executable,
        &env.daemon_file,
        env.explicit_agent_dir.as_deref(),
    )?;
    Ok(true)
}

fn windows_uninstall(env: &ServiceEnv, runner: &dyn ServiceRunner) -> Result<bool> {
    let metadata_path = env
        .config_path()
        .context("could not resolve the Windows service metadata path")?;
    let had_metadata = match fs::read_to_string(&metadata_path) {
        Ok(contents) => {
            if let Ok(metadata) = serde_json::from_str::<WindowsServiceMetadata>(&contents)
                && !same_daemon_file(env.platform, &metadata.daemon_file, &env.daemon_file)
            {
                bail!(
                    "Vanora daemon service is enabled for another discovery file ({}); unset VANORA_DAEMON_FILE or disable that instance first",
                    metadata.daemon_file.display()
                );
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("read Windows service metadata {}", metadata_path.display())
            });
        }
    };

    let had_registry = runner
        .run(
            "reg",
            &os_args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE]),
        )
        .is_ok_and(|output| output.success);
    if !had_metadata && !had_registry {
        return Ok(false);
    }

    let _ = runner.run(
        "reg",
        &os_args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"]),
    );
    let _ = runner.run(
        "reg",
        &os_args([
            "delete",
            WINDOWS_STARTUP_APPROVED_KEY,
            "/v",
            WINDOWS_RUN_VALUE,
            "/f",
        ]),
    );
    remove_if_exists(&metadata_path)?;
    Ok(true)
}

pub(super) fn render_systemd_unit(env: &ServiceEnv) -> Result<String> {
    let executable = path_utf8(&env.executable, "vanora executable path")?;
    let daemon_file = path_utf8(&env.daemon_file, "daemon discovery path")?;
    let log_file = path_utf8(&env.log_file, "daemon log path")?;
    let daemon_file_json =
        serde_json::to_string(daemon_file).context("encode daemon discovery path")?;

    let mut lines = vec![
        "# Managed by `vanora daemon enable`.".to_owned(),
        format!("{SYSTEMD_DAEMON_FILE_PREFIX}{daemon_file_json}"),
        "[Unit]".to_owned(),
        "Description=Vanora Background Core Daemon".to_owned(),
        "After=network.target".to_owned(),
        String::new(),
        "[Service]".to_owned(),
        "Type=simple".to_owned(),
        format!(
            "ExecStart={} \"daemon\" \"run\" \"--log-file\" {}",
            systemd_quote_executable(executable)?,
            systemd_quote_arg(log_file)?,
        ),
        "Restart=on-failure".to_owned(),
        format!("RestartSec={SERVICE_RESTART_DELAY_SECS}"),
        format!("TimeoutStopSec={SERVICE_STOP_TIMEOUT_SECS}"),
        format!(
            "Environment={}",
            systemd_quote_env("VANORA_DAEMON_FILE", daemon_file)?
        ),
    ];
    if let Some(agent_dir) = &env.explicit_agent_dir {
        let agent_dir = path_utf8(agent_dir, "agent directory path")?;
        lines.push(format!(
            "Environment={}",
            systemd_quote_env("VANORA_AGENT_DIR", agent_dir)?
        ));
    }
    if let Some(path_env) = &env.path_env {
        lines.push(format!(
            "Environment={}",
            systemd_quote_env("PATH", path_env)?
        ));
    }
    lines.push(String::new());
    lines.push("[Install]".to_owned());
    lines.push("WantedBy=default.target".to_owned());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

pub(super) fn parse_systemd_daemon_file(contents: &str) -> Option<PathBuf> {
    contents.lines().find_map(|line| {
        let encoded = line.strip_prefix(SYSTEMD_DAEMON_FILE_PREFIX)?;
        serde_json::from_str::<String>(encoded.trim())
            .ok()
            .map(PathBuf::from)
    })
}

pub(super) fn render_launchd_plist(env: &ServiceEnv) -> Result<String> {
    let executable = path_utf8(&env.executable, "vanora executable path")?;
    let daemon_file = path_utf8(&env.daemon_file, "daemon discovery path")?;
    let log_file = path_utf8(&env.log_file, "daemon log path")?;
    // Escaping `--` keeps the embedded JSON valid while satisfying XML 1.0's
    // rule against `--` inside comments.
    let daemon_file_json = serde_json::to_string(daemon_file)
        .context("encode daemon discovery path")?
        .replace("--", "\\u002d\\u002d");

    let mut env_entries = vec![("VANORA_DAEMON_FILE".to_owned(), daemon_file.to_owned())];
    if let Some(agent_dir) = &env.explicit_agent_dir {
        env_entries.push((
            "VANORA_AGENT_DIR".to_owned(),
            path_utf8(agent_dir, "agent directory path")?.to_owned(),
        ));
    }
    if let Some(path_env) = &env.path_env {
        env_entries.push(("PATH".to_owned(), path_env.clone()));
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/Plist-1.0.dtd\">\n",
    );
    xml.push_str("<!-- Managed by `vanora daemon enable`. -->\n");
    xml.push_str(&format!(
        "{LAUNCHD_DAEMON_FILE_PREFIX}{daemon_file_json}{LAUNCHD_DAEMON_FILE_SUFFIX}\n"
    ));
    xml.push_str("<plist version=\"1.0\">\n<dict>\n");
    xml.push_str(&format!(
        "    <key>Label</key>\n    <string>{LAUNCHD_LABEL}</string>\n"
    ));
    xml.push_str("    <key>ProgramArguments</key>\n    <array>\n");
    for arg in [executable, "daemon", "run", "--log-file", log_file] {
        xml.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    xml.push_str("    </array>\n");
    xml.push_str("    <key>EnvironmentVariables</key>\n    <dict>\n");
    for (key, value) in env_entries {
        xml.push_str(&format!(
            "        <key>{}</key>\n        <string>{}</string>\n",
            xml_escape(&key),
            xml_escape(&value)
        ));
    }
    xml.push_str("    </dict>\n");
    xml.push_str("    <key>RunAtLoad</key>\n    <true/>\n");
    xml.push_str(
        "    <key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>\n",
    );
    xml.push_str(&format!(
        "    <key>ThrottleInterval</key>\n    <integer>{SERVICE_RESTART_DELAY_SECS}</integer>\n"
    ));
    xml.push_str(&format!(
        "    <key>ExitTimeOut</key>\n    <integer>{SERVICE_STOP_TIMEOUT_SECS}</integer>\n"
    ));
    xml.push_str("    <key>ProcessType</key>\n    <string>Background</string>\n");
    xml.push_str("</dict>\n</plist>\n");
    Ok(xml)
}

pub(super) fn parse_launchd_daemon_file(contents: &str) -> Option<PathBuf> {
    contents.lines().find_map(|line| {
        let encoded = line
            .strip_prefix(LAUNCHD_DAEMON_FILE_PREFIX)?
            .strip_suffix(LAUNCHD_DAEMON_FILE_SUFFIX)?;
        serde_json::from_str::<String>(encoded.trim())
            .ok()
            .map(PathBuf::from)
    })
}

fn render_windows_metadata(env: &ServiceEnv) -> Result<String> {
    let metadata = WindowsServiceMetadata {
        daemon_file: env.daemon_file.clone(),
        agent_dir: env.explicit_agent_dir.clone(),
        executable: env.executable.clone(),
    };
    let mut json =
        serde_json::to_string_pretty(&metadata).context("serialize Windows service metadata")?;
    json.push('\n');
    Ok(json)
}

pub(super) fn format_windows_run_command(env: &ServiceEnv) -> Result<String> {
    let executable = path_utf8(&env.executable, "vanora executable path")?;
    let daemon_file = path_utf8(&env.daemon_file, "daemon discovery path")?;
    validate_windows_command_arg(executable, "vanora executable path")?;
    validate_windows_command_arg(daemon_file, "daemon discovery path")?;
    let mut command =
        format!("\"{executable}\" daemon supervise --detach --daemon-file \"{daemon_file}\"");
    if let Some(agent_dir) = &env.explicit_agent_dir {
        let agent_dir = path_utf8(agent_dir, "agent directory path")?;
        validate_windows_command_arg(agent_dir, "agent directory path")?;
        command.push_str(&format!(" --agent-dir \"{agent_dir}\""));
    }
    Ok(command)
}

fn validate_windows_command_arg(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.contains(['"', '\r', '\n', '\0']),
        "{label} contains unsupported characters for Windows startup registration"
    );
    Ok(())
}

fn path_utf8<'a>(path: &'a Path, label: &str) -> Result<&'a str> {
    path.to_str()
        .with_context(|| format!("{label} must be valid UTF-8: {}", path.display()))
}

fn validate_no_control_breaks(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.contains(['\0', '\r', '\n']),
        "{label} must not contain NUL or newline characters"
    );
    Ok(())
}

fn systemd_quote_executable(value: &str) -> Result<String> {
    validate_no_control_breaks(value, "systemd ExecStart executable")?;
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

fn systemd_quote_arg(value: &str) -> Result<String> {
    validate_no_control_breaks(value, "systemd ExecStart argument")?;
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            // systemd expands `$VAR` in ExecStart arguments unless doubled.
            '$' => out.push_str("$$"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

fn systemd_quote_env(key: &str, value: &str) -> Result<String> {
    validate_no_control_breaks(key, "systemd environment variable name")?;
    validate_no_control_breaks(value, "systemd environment variable value")?;
    ensure!(
        !key.is_empty() && !key.contains('='),
        "invalid systemd environment variable name {key:?}"
    );
    let combined = format!("{key}={value}");
    let mut out = String::with_capacity(combined.len() + 2);
    out.push('"');
    for ch in combined.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("service configuration path has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create service directory {}", parent.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage service configuration in {}", parent.display()))?;
    temp.write_all(contents)
        .and_then(|()| temp.as_file().sync_all())
        .with_context(|| format!("write service configuration {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // NamedTempFile defaults to 0600; standard user units and LaunchAgents
        // are readable by the user's session manager (0644 contains no secrets).
        let _ = temp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o644));
    }
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("install service configuration {}", path.display()))?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("remove service configuration {}", path.display()))
        }
    }
}

fn os_args<const N: usize>(args: [&str; N]) -> [OsString; N] {
    args.map(OsString::from)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        spawns: Mutex<Vec<(PathBuf, PathBuf, Option<PathBuf>)>>,
        responses: Mutex<Vec<CommandOutput>>,
        systemd_enabled: Mutex<bool>,
        systemd_active: Mutex<bool>,
        launchd_loaded: Mutex<bool>,
        windows_reg_present: Mutex<bool>,
    }

    impl FakeRunner {
        fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }

        fn recorded_spawns(&self) -> Vec<(PathBuf, PathBuf, Option<PathBuf>)> {
            self.spawns.lock().unwrap().clone()
        }
    }

    impl ServiceRunner for FakeRunner {
        fn run(&self, program: &str, args: &[OsString]) -> Result<CommandOutput> {
            let text_args: Vec<String> = args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), text_args.clone()));

            let mut scripted = self.responses.lock().unwrap();
            if !scripted.is_empty() {
                return Ok(scripted.remove(0));
            }
            drop(scripted);

            let success = match (program, text_args.first().map(String::as_str)) {
                ("systemctl", Some("--user")) => match text_args.get(1).map(String::as_str) {
                    Some("is-enabled") => *self.systemd_enabled.lock().unwrap(),
                    Some("is-active") => *self.systemd_active.lock().unwrap(),
                    Some("enable") => {
                        *self.systemd_enabled.lock().unwrap() = true;
                        true
                    }
                    Some("start") | Some("restart") => {
                        *self.systemd_active.lock().unwrap() = true;
                        true
                    }
                    Some("stop") => {
                        *self.systemd_active.lock().unwrap() = false;
                        true
                    }
                    Some("disable") => {
                        *self.systemd_enabled.lock().unwrap() = false;
                        *self.systemd_active.lock().unwrap() = false;
                        true
                    }
                    _ => true,
                },
                ("launchctl", Some("print")) => *self.launchd_loaded.lock().unwrap(),
                ("launchctl", Some("bootstrap")) => {
                    *self.launchd_loaded.lock().unwrap() = true;
                    true
                }
                ("launchctl", Some("bootout")) => {
                    *self.launchd_loaded.lock().unwrap() = false;
                    true
                }
                ("reg", Some("query")) => *self.windows_reg_present.lock().unwrap(),
                ("reg", Some("add")) => {
                    *self.windows_reg_present.lock().unwrap() = true;
                    true
                }
                ("reg", Some("delete")) => {
                    if text_args.get(1).map(String::as_str) == Some(WINDOWS_RUN_KEY) {
                        *self.windows_reg_present.lock().unwrap() = false;
                    }
                    true
                }
                _ => true,
            };
            Ok(CommandOutput {
                success,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn spawn_windows_supervisor(
            &self,
            executable: &Path,
            daemon_file: &Path,
            agent_dir: Option<&Path>,
        ) -> Result<()> {
            self.spawns.lock().unwrap().push((
                executable.to_path_buf(),
                daemon_file.to_path_buf(),
                agent_dir.map(Path::to_path_buf),
            ));
            Ok(())
        }
    }

    fn test_env(root: &Path, platform: ServicePlatform) -> ServiceEnv {
        ServiceEnv {
            platform,
            executable: root.join("bin").join("vanora"),
            daemon_file: root
                .join("home")
                .join(".vanora")
                .join("run")
                .join("daemon.json"),
            log_file: root
                .join("home")
                .join(".vanora")
                .join("logs")
                .join("daemon.log"),
            explicit_agent_dir: None,
            path_env: Some("/usr/local/bin:/usr/bin".to_owned()),
            home_dir: root.join("home"),
            xdg_config_home: Some(root.join("xdg")),
            appdata_dir: Some(root.join("appdata")),
            euid: 1000,
        }
    }

    #[test]
    fn systemd_unit_escapes_specifiers_quotes_dollars_and_round_trips_daemon_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), ServicePlatform::Systemd);
        env.executable = PathBuf::from(r#"/opt/my "bin"/100%vanora\cli"#);
        env.log_file = PathBuf::from(r#"/var/tmp/$proj/100% "log"\daemon.log"#);
        env.daemon_file = PathBuf::from(r#"/home/user/my data/daemon.json"#);
        env.explicit_agent_dir = Some(PathBuf::from(r#"/home/user/100%dir"#));
        env.path_env = Some(r#"/usr/bin:/opt/$keep/100%:"quoted""#.to_owned());

        let unit = render_systemd_unit(&env).unwrap();
        assert_eq!(
            parse_systemd_daemon_file(&unit),
            Some(env.daemon_file.clone())
        );
        assert!(unit.contains(
            r#"ExecStart="/opt/my \"bin\"/100%%vanora\\cli" "daemon" "run" "--log-file" "/var/tmp/$$proj/100%% \"log\"\\daemon.log""#
        ));
        assert!(
            unit.contains(r#"Environment="VANORA_DAEMON_FILE=/home/user/my data/daemon.json""#)
        );
        assert!(unit.contains(r#"Environment="VANORA_AGENT_DIR=/home/user/100%%dir""#));
        assert!(unit.contains(r#"Environment="PATH=/usr/bin:/opt/$keep/100%%:\"quoted\"""#));
        assert!(unit.contains("Restart=on-failure\nRestartSec=2\nTimeoutStopSec=65\n"));

        // Control breaks are rejected rather than injecting unit directives.
        env.path_env = Some("/usr/bin\nExecStart=/evil".to_owned());
        assert!(render_systemd_unit(&env).is_err());
    }

    #[test]
    fn launchd_plist_escapes_xml_and_comment_double_hyphens() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), ServicePlatform::Launchd);
        env.executable = PathBuf::from("/Applications/Vanora & Friends/vanora");
        env.daemon_file = PathBuf::from("/Users/a--b/.vanora/run/daemon.json");
        env.log_file = PathBuf::from("/Users/a<b'c>\"/.vanora/logs/daemon.log");

        let plist = render_launchd_plist(&env).unwrap();
        assert_eq!(
            parse_launchd_daemon_file(&plist),
            Some(env.daemon_file.clone())
        );
        let comment_line = plist
            .lines()
            .find(|line| line.starts_with(LAUNCHD_DAEMON_FILE_PREFIX))
            .unwrap();
        let inner = comment_line
            .strip_prefix("<!--")
            .unwrap()
            .strip_suffix("-->")
            .unwrap();
        assert!(
            !inner.contains("--"),
            "XML comment must never contain literal `--`: {comment_line}"
        );
        assert!(plist.contains("<string>/Applications/Vanora &amp; Friends/vanora</string>"));
        assert!(
            plist.contains(
                "<string>/Users/a&lt;b&apos;c&gt;&quot;/.vanora/logs/daemon.log</string>"
            )
        );
        assert!(plist.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(plist.contains("<key>ExitTimeOut</key>\n    <integer>65</integer>"));
    }

    #[test]
    fn windows_run_command_formats_and_rejects_embedded_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), ServicePlatform::WindowsRun);
        env.executable = PathBuf::from(r"C:\Program Files\Vanora\vanora.exe");
        env.daemon_file = PathBuf::from(r"C:\Users\Alice\.vanora\run\daemon.json");
        env.explicit_agent_dir = Some(PathBuf::from(r"C:\Users\Alice\custom dir"));

        let command = format_windows_run_command(&env).unwrap();
        assert_eq!(
            command,
            r#""C:\Program Files\Vanora\vanora.exe" daemon supervise --detach --daemon-file "C:\Users\Alice\.vanora\run\daemon.json" --agent-dir "C:\Users\Alice\custom dir""#
        );

        env.daemon_file = PathBuf::from(r#"C:\Users\Alice\"bad"\daemon.json"#);
        assert!(format_windows_run_command(&env).is_err());
    }

    #[test]
    fn systemd_lifecycle_enables_restarts_on_change_isolates_other_paths_and_disables() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), ServicePlatform::Systemd);
        let runner = FakeRunner::default();

        assert!(!status(&env, &runner).enabled);
        assert!(
            runner.recorded_calls().is_empty(),
            "missing unit skips systemctl"
        );

        let started = install_and_start(&env, &runner, false).unwrap();
        assert!(started);
        assert!(status(&env, &runner).enabled);
        assert!(env.config_path().unwrap().is_file());

        // Re-running enable with identical config keeps the active service running without restart.
        runner.calls.lock().unwrap().clear();
        let restarted = install_and_start(&env, &runner, true).unwrap();
        assert!(!restarted);
        let calls = runner.recorded_calls();
        assert!(
            calls
                .iter()
                .any(|(_, args)| args == &["--user", "start", SYSTEMD_UNIT_NAME])
        );
        assert!(
            !calls
                .iter()
                .any(|(_, args)| args == &["--user", "restart", SYSTEMD_UNIT_NAME])
        );

        // Changing the binary path triggers a systemd restart when active.
        runner.calls.lock().unwrap().clear();
        env.executable = dir.path().join("bin").join("vanora-v2");
        let restarted = install_and_start(&env, &runner, true).unwrap();
        assert!(restarted);
        assert!(
            runner
                .recorded_calls()
                .iter()
                .any(|(_, args)| args == &["--user", "restart", SYSTEMD_UNIT_NAME])
        );

        // An isolated VANORA_DAEMON_FILE sees service disabled and cannot uninstall this unit.
        let mut other = env.clone();
        other.daemon_file = dir.path().join("other").join("daemon.json");
        assert!(!status(&other, &runner).enabled);
        assert!(uninstall(&other, &runner).is_err());
        assert!(env.config_path().unwrap().is_file());

        // Stop and start delegate to systemctl.
        stop(&env, &runner).unwrap();
        assert!(!is_service_active(&env, &runner).unwrap());
        start(&env, &runner).unwrap();
        assert!(is_service_active(&env, &runner).unwrap());

        // Disable removes the unit cleanly and is idempotent.
        assert!(uninstall(&env, &runner).unwrap());
        assert!(!env.config_path().unwrap().exists());
        assert!(!status(&env, &runner).enabled);
        assert!(!uninstall(&env, &runner).unwrap());
    }

    #[test]
    fn launchd_lifecycle_bootstraps_kickstarts_and_boots_out() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), ServicePlatform::Launchd);
        let runner = FakeRunner::default();

        assert!(!status(&env, &runner).enabled);
        assert!(install_and_start(&env, &runner, false).unwrap());
        assert!(status(&env, &runner).enabled);
        assert!(env.config_path().unwrap().is_file());

        // Idempotent enable while already running and unchanged does not bootout.
        runner.calls.lock().unwrap().clear();
        assert!(!install_and_start(&env, &runner, true).unwrap());
        assert!(
            !runner
                .recorded_calls()
                .iter()
                .any(|(_, args)| args.first().map(String::as_str) == Some("bootout"))
        );

        // Start/restart kickstarts the already-loaded service.
        runner.calls.lock().unwrap().clear();
        restart(&env, &runner).unwrap();
        assert!(
            runner
                .recorded_calls()
                .iter()
                .any(|(_, args)| args == &["kickstart", "gui/1000/com.vanora.daemon"])
        );

        // Different discovery file cannot uninstall this LaunchAgent.
        let mut other = env.clone();
        other.daemon_file = dir.path().join("other").join("daemon.json");
        assert!(!status(&other, &runner).enabled);
        assert!(uninstall(&other, &runner).is_err());

        // Disable boots out and removes the plist.
        assert!(uninstall(&env, &runner).unwrap());
        assert!(!env.config_path().unwrap().exists());
        assert!(!status(&env, &runner).enabled);
    }

    #[test]
    fn windows_run_lifecycle_writes_registry_spawns_supervisor_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), ServicePlatform::WindowsRun);
        let runner = FakeRunner::default();

        assert!(!status(&env, &runner).enabled);
        assert!(install_and_start(&env, &runner, false).unwrap());
        assert!(status(&env, &runner).enabled);
        assert_eq!(runner.recorded_spawns().len(), 1);
        assert!(
            runner.recorded_calls().iter().any(
                |(prog, args)| prog == "reg" && args.first().map(String::as_str) == Some("add")
            )
        );

        // Idempotent enable while already running avoids respawning the supervisor.
        assert!(!install_and_start(&env, &runner, true).unwrap());
        assert_eq!(runner.recorded_spawns().len(), 1);

        // Restart spawns the supervisor again.
        restart(&env, &runner).unwrap();
        assert_eq!(runner.recorded_spawns().len(), 2);

        // Different discovery file sees disabled and cannot delete the active registration.
        let mut other = env.clone();
        other.daemon_file = dir.path().join("other").join("daemon.json");
        assert!(!status(&other, &runner).enabled);
        assert!(uninstall(&other, &runner).is_err());

        // Disable removes registry entries and metadata.
        assert!(uninstall(&env, &runner).unwrap());
        assert!(!env.config_path().unwrap().exists());
        assert!(!status(&env, &runner).enabled);
    }

    #[test]
    fn supervisor_backoff_stops_on_clean_exit_and_caps_rapid_crash_loops() {
        let mut backoff = SupervisorBackoff::new();
        assert_eq!(
            backoff.record_exit(true, Duration::from_secs(1)),
            SupervisorAction::StopClean
        );

        for _ in 0..(SUPERVISOR_MAX_RAPID_FAILURES - 1) {
            assert_eq!(
                backoff.record_exit(false, Duration::from_millis(200)),
                SupervisorAction::RestartAfter(SUPERVISOR_RESTART_DELAY)
            );
        }
        // A healthy run resets the rapid failure streak.
        assert_eq!(
            backoff.record_exit(false, SUPERVISOR_HEALTHY_RUN),
            SupervisorAction::RestartAfter(SUPERVISOR_RESTART_DELAY)
        );
        for _ in 1..(SUPERVISOR_MAX_RAPID_FAILURES - 1) {
            assert_eq!(
                backoff.record_exit(false, Duration::from_secs(1)),
                SupervisorAction::RestartAfter(SUPERVISOR_RESTART_DELAY)
            );
        }
        assert_eq!(
            backoff.record_exit(false, Duration::from_secs(1)),
            SupervisorAction::GiveUp
        );
    }
}
