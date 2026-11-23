//! Windows specifics of the sandbox: the broker service, the elevated
//! provisioner and tool-root grants.
//!
//! On Windows, sandboxed commands run as a separate, locked-down local
//! account, and a broker service owns its logons, file permissions, firewall
//! filters, desktops and Job objects. Vanora is the service's client: it
//! talks to it in-process through the sandbox library, to run commands and
//! to ask what it supports ([`probe_service`]). What needs another identity
//! runs in a program of its own:
//!
//! - `sandbox-provisioner.exe`, shipped next to `vanora.exe`, installs,
//!   upgrades and removes the account and the service. It runs elevated,
//!   through one UAC prompt. It also grants the sandbox account read/execute
//!   on `toolRoots` and suggests them; those run as the user, because the
//!   user owns those folders.
//! - `sc.exe query` says whether the service runs.
//!
//! The argument builders and output parsers below are kept free of process
//! calls so they are tested on every platform.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use serde::Deserialize;

pub(crate) const DEFAULT_SERVICE_NAME: &str = "WindowsAgentSandboxBroker";
pub(crate) const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\agent-sandbox-control";
pub(crate) const DEFAULT_INSTALL_ROOT: &str = r"C:\ProgramData\Vanora\Sandbox";

/// `sc.exe query` exits with this code for a service that does not exist.
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
/// Nothing started the service since boot, as with installs from before
/// automatic start.
const ERROR_SERVICE_NEVER_STARTED: u64 = 1077;

const SERVICE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// The first grant on a large tree propagates to every file below it.
const TOOL_ROOT_SYNC_TIMEOUT: Duration = Duration::from_secs(600);
const TOOL_ROOT_SUGGEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the service may take to reach `Running` after provisioning.
const SERVICE_START_WAIT_SECONDS: u32 = 30;

/// `name` in the Windows system folder. Vanora runs these by full path, so a
/// program of the same name earlier on `PATH` is never run elevated or asked
/// about the service in their place.
pub(crate) fn system32_tool(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(name)
}

fn powershell_program() -> PathBuf {
    system32_tool(r"WindowsPowerShell\v1.0\powershell.exe")
}

/// What `sc.exe query` says about the broker service.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceState {
    Running,
    NotInstalled,
    /// Installed but unable to run commands, with the reason and its fix.
    Unavailable(String),
    /// `sc.exe` itself failed.
    Unknown(String),
}

/// Why the service described by `sc.exe query` output cannot run commands,
/// or `None` when it runs.
///
/// The broker stops itself with a nonzero Win32 exit code when startup or a
/// health check fails, and writes the cause to `service-state.json`, which
/// only administrators can read.
pub(crate) fn service_unavailable_reason(
    service: &str,
    install_root: &Path,
    output: &str,
) -> Option<String> {
    let state = regex::Regex::new(
        r"\b\d+\s+(STOPPED|START_PENDING|STOP_PENDING|RUNNING|CONTINUE_PENDING|PAUSE_PENDING|PAUSED)\b",
    )
    .expect("valid service state pattern")
    .captures(output)
    .and_then(|captures| captures.get(1))
    .map(|state| state.as_str().to_owned());
    match state.as_deref() {
        Some("RUNNING") => return None,
        Some("STOPPED") => {}
        Some(other) => {
            return Some(format!(
                "sandbox service {service} is {}",
                other.to_ascii_lowercase()
            ));
        }
        None => return Some(format!("sandbox service {service} is in an unknown state")),
    }
    let start = format!("start it from an elevated prompt with: sc.exe start {service}");
    let exit_code = regex::Regex::new(r"WIN32_EXIT_CODE\s*:\s*(\d+)")
        .expect("valid exit code pattern")
        .captures(output)
        .and_then(|captures| captures.get(1))
        .and_then(|code| code.as_str().parse::<u64>().ok())
        .unwrap_or(0);
    Some(match exit_code {
        0 => format!("sandbox service {service} is stopped; {start}"),
        ERROR_SERVICE_NEVER_STARTED => format!(
            "sandbox service {service} has not been started since Windows started; {start}, and run `vanora sandbox upgrade` once so it starts at boot"
        ),
        code => format!(
            "sandbox service {service} stopped after an error (Windows error {code}); an administrator can read the cause in {}, then {start}",
            install_root
                .join("state")
                .join("service-state.json")
                .display()
        ),
    })
}

/// Asks `sc.exe` about `service`.
pub(crate) async fn query_service(service: &str, install_root: &Path) -> ServiceState {
    let output = tokio::time::timeout(
        SERVICE_QUERY_TIMEOUT,
        tokio::process::Command::new(system32_tool("sc.exe"))
            .args(["query", service])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return ServiceState::Unknown(format!("cannot run sc.exe: {error}")),
        Err(_) => return ServiceState::Unknown("sc.exe query timed out".to_owned()),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    match output.status.code() {
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => ServiceState::NotInstalled,
        Some(0) => match service_unavailable_reason(service, install_root, &stdout) {
            None => ServiceState::Running,
            Some(reason) => ServiceState::Unavailable(reason),
        },
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            };
            ServiceState::Unknown(format!(
                "could not query sandbox service {service}: {detail}"
            ))
        }
    }
}

/// What the broker service answers on its control pipe.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowsProbe {
    /// False when the service could not be reached on the pipe or refused
    /// this caller.
    pub ok: bool,
    /// Why not, when `ok` is false.
    pub reason: Option<String>,
    /// The optional features the service and this build's client both
    /// support, such as `read-only`.
    pub features: Vec<String>,
}

impl WindowsProbe {
    fn failed(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
            features: Vec::new(),
        }
    }
}

/// The features of `broker` that this client implements too. A request
/// field works only when both sides know it.
pub(crate) fn usable_features(broker: &[String], client: &[&str]) -> Vec<String> {
    client
        .iter()
        .filter(|feature| broker.iter().any(|listed| listed == *feature))
        .map(|feature| (*feature).to_owned())
        .collect()
}

/// Asks the broker on `pipe` which features it supports: the hello every
/// control connection starts with, made in this process through the
/// sandbox library. It creates no session.
pub(crate) async fn probe_service(pipe: &str) -> WindowsProbe {
    let pipe = pipe.to_owned();
    let answer = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::task::spawn_blocking(move || connect_control(&pipe)),
    )
    .await;
    match answer {
        Ok(Ok(probe)) => probe,
        Ok(Err(error)) => WindowsProbe::failed(format!("the probe task failed: {error}")),
        Err(_) => WindowsProbe::failed(format!(
            "the service did not answer within {} seconds",
            PROBE_TIMEOUT.as_secs()
        )),
    }
}

#[cfg(windows)]
fn connect_control(pipe: &str) -> WindowsProbe {
    use agent_sandbox::platform::{
        WindowsControlPipeTransport, WindowsControlTransport, control::CONTROL_FEATURES,
    };
    match WindowsControlPipeTransport::connect(pipe) {
        Ok(transport) => WindowsProbe {
            ok: true,
            reason: None,
            features: usable_features(transport.features(), CONTROL_FEATURES),
        },
        // The service is stopped or not installed, or refuses this caller.
        Err(error) => WindowsProbe::failed(error.to_string()),
    }
}

#[cfg(not(windows))]
fn connect_control(_pipe: &str) -> WindowsProbe {
    WindowsProbe::failed("the broker service exists only on Windows")
}

/// Why the installed sandbox cannot run a read-only session, or `None` when
/// it can. A mode the sandbox cannot enforce counts as no sandbox, never as a
/// weaker one.
pub(crate) fn read_only_problem(features: &[String]) -> Option<&'static str> {
    (!features.iter().any(|feature| feature == "read-only")).then_some(
        "the installed sandbox does not support read-only mode; run `vanora sandbox upgrade`",
    )
}

/// What installing does to an existing installation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProvisionOperation {
    /// Provision the account, policy and service.
    Install,
    /// Rebuild the provisioning from scratch.
    Reinstall,
    /// Replace the managed binaries and runner hash, keeping the account,
    /// DPAPI, policy, capability and recovery state.
    Upgrade,
}

/// The paths an install hands to the provisioner.
#[derive(Clone, Debug)]
pub(crate) struct ProvisionPaths<'a> {
    pub broker: &'a Path,
    pub runner: &'a Path,
    pub install_root: &'a Path,
    pub workspace: &'a Path,
    pub pipe: &'a str,
    pub service: &'a str,
}

fn path_arg(path: &Path) -> String {
    dunce::simplified(path).to_string_lossy().into_owned()
}

/// The provisioner's arguments for `operation`.
pub(crate) fn provision_args(
    operation: ProvisionOperation,
    paths: &ProvisionPaths<'_>,
) -> Vec<String> {
    let mut args = Vec::new();
    if operation == ProvisionOperation::Upgrade {
        args.push("--upgrade".to_owned());
    }
    args.extend([
        "--install-root".to_owned(),
        path_arg(paths.install_root),
        "--broker".to_owned(),
        path_arg(paths.broker),
        "--runner".to_owned(),
        path_arg(paths.runner),
    ]);
    if operation != ProvisionOperation::Upgrade {
        args.extend([
            "--workspace".to_owned(),
            path_arg(paths.workspace),
            "--pipe".to_owned(),
            paths.pipe.to_owned(),
        ]);
    }
    args.extend(["--service-name".to_owned(), paths.service.to_owned()]);
    if operation == ProvisionOperation::Reinstall {
        args.push("--reinstall".to_owned());
    }
    args
}

/// The provisioner's arguments to remove the service and the account. The
/// tool-root grants recorded in `record` are revoked before the account is
/// deleted.
pub(crate) fn uninstall_args(install_root: &Path, service: &str, record: &Path) -> Vec<String> {
    vec![
        "--uninstall".to_owned(),
        "--install-root".to_owned(),
        path_arg(install_root),
        "--service-name".to_owned(),
        service.to_owned(),
        "--tool-roots-record".to_owned(),
        path_arg(record),
    ]
}

/// The provisioner's arguments to grant `roots` and revoke the roots of
/// `record` that are no longer listed.
pub(crate) fn sync_tool_roots_args(record: &Path, roots: &[PathBuf]) -> Vec<String> {
    let mut args = vec![
        "--sync-tool-roots".to_owned(),
        "--tool-roots-record".to_owned(),
        path_arg(record),
    ];
    for root in roots {
        args.push("--tool-root".to_owned());
        args.push(path_arg(root));
    }
    args
}

pub(crate) fn suggest_tool_roots_args(record: &Path) -> Vec<String> {
    vec![
        "--suggest-tool-roots".to_owned(),
        "--tool-roots-record".to_owned(),
        path_arg(record),
    ]
}

/// What a tool-root sync changed.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ToolRootSync {
    #[serde(default)]
    pub granted: Vec<String>,
    #[serde(default)]
    pub revoked: Vec<String>,
}

/// A `PATH` folder under the user profile that sandboxed commands cannot
/// reach until it is a tool root.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ToolRootSuggestion {
    pub root: String,
    pub reason: String,
}

/// Parses the JSON a provisioner subcommand prints, preferring its last line
/// so a line of progress before it does not break the answer.
fn parse_json_output<T: serde::de::DeserializeOwned>(stdout: &str, what: &str) -> Result<T> {
    let trimmed = stdout.trim();
    if let Some(last) = trimmed.lines().last()
        && let Ok(value) = serde_json::from_str(last)
    {
        return Ok(value);
    }
    serde_json::from_str(trimmed)
        .with_context(|| format!("the sandbox provisioner printed an unreadable {what}: {trimmed}"))
}

pub(crate) fn parse_tool_root_sync(stdout: &str) -> Result<ToolRootSync> {
    parse_json_output(stdout, "tool-root sync result")
}

pub(crate) fn parse_tool_root_suggestions(stdout: &str) -> Result<Vec<ToolRootSuggestion>> {
    #[derive(Deserialize)]
    struct Suggestions {
        #[serde(default)]
        suggestions: Vec<ToolRootSuggestion>,
    }
    parse_json_output::<Suggestions>(stdout, "tool-root suggestion list")
        .map(|value| value.suggestions)
}

/// Runs the provisioner as the user (no UAC) and returns its standard output.
async fn run_provisioner(provisioner: &Path, args: &[String], timeout: Duration) -> Result<String> {
    let mut command = tokio::process::Command::new(provisioner);
    command.args(args);
    hide_window(&mut command);
    let output = tokio::time::timeout(
        timeout,
        command.stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .with_context(|| {
        format!(
            "{} did not finish within {} seconds",
            provisioner.display(),
            timeout.as_secs()
        )
    })?
    .with_context(|| format!("cannot run {}", provisioner.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("{detail}");
    }
    Ok(stdout)
}

/// Grants the sandbox account read/execute on `roots` and revokes the roots
/// removed since the last sync. The user owns these folders, so no UAC
/// prompt is needed; roots that already hold their grant are skipped.
pub(crate) async fn sync_tool_roots(
    provisioner: &Path,
    record: &Path,
    roots: &[PathBuf],
) -> Result<ToolRootSync> {
    let stdout = run_provisioner(
        provisioner,
        &sync_tool_roots_args(record, roots),
        TOOL_ROOT_SYNC_TIMEOUT,
    )
    .await
    .context("sandbox tool-root sync failed")?;
    parse_tool_root_sync(&stdout)
}

/// The provisioner's tool-root suggestions from the user's `PATH`.
pub(crate) async fn suggest_tool_roots(
    provisioner: &Path,
    record: &Path,
) -> Result<Vec<ToolRootSuggestion>> {
    let stdout = run_provisioner(
        provisioner,
        &suggest_tool_roots_args(record),
        TOOL_ROOT_SUGGEST_TIMEOUT,
    )
    .await
    .context("sandbox tool-root suggestion failed")?;
    parse_tool_root_suggestions(&stdout)
}

/// `value` as a single-quoted PowerShell string.
pub(crate) fn quote_powershell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `script` as `-EncodedCommand` takes it: UTF-16LE in base64. Encoding
/// sidesteps the quoting rules of the command line between the processes.
pub(crate) fn encode_powershell(script: &str) -> String {
    let bytes = script
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The PowerShell lines that start `service` and wait until it runs.
pub(crate) fn start_service_script(service: &str) -> Vec<String> {
    let name = quote_powershell(service);
    vec![
        format!("$service=Get-Service -Name {name} -ErrorAction Stop"),
        format!("if($service.Status -ne 'Running'){{Start-Service -Name {name}}}"),
        format!("$deadline=(Get-Date).AddSeconds({SERVICE_START_WAIT_SECONDS})"),
        format!(
            "do{{$service=Get-Service -Name {name};if($service.Status -eq 'Running'){{exit 0}};Start-Sleep -Milliseconds 250}}while((Get-Date)-lt $deadline)"
        ),
        "throw \"Sandbox service did not reach Running: $($service.Status)\"".to_owned(),
    ]
}

/// The script that runs the provisioner elevated, then `follow_up` as the
/// user.
///
/// `Start-Process -Verb RunAs` cannot redirect output, and the elevated
/// console closes when it exits, so the provisioner's error would be lost.
/// The elevated PowerShell writes the output to `log` instead.
pub(crate) fn elevated_provisioner_script(
    powershell: &Path,
    provisioner: &Path,
    args: &[String],
    log: &Path,
    follow_up: &[String],
) -> String {
    let elevated = [
        "$ProgressPreference='SilentlyContinue'".to_owned(),
        format!(
            "$provisionerArgs=@({})",
            args.iter()
                .map(|value| quote_powershell(value))
                .collect::<Vec<_>>()
                .join(",")
        ),
        format!(
            "& {} @provisionerArgs 2>&1 | ForEach-Object {{ \"$_\" }} | Set-Content -LiteralPath {} -Encoding UTF8",
            quote_powershell(&path_arg(provisioner)),
            quote_powershell(&path_arg(log))
        ),
        "exit $LASTEXITCODE".to_owned(),
    ]
    .join(";");
    let elevated_args = [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(encode_powershell(&elevated)))
    .map(|value| quote_powershell(&value))
    .collect::<Vec<_>>()
    .join(",");
    let mut lines = vec![
        format!(
            "$child=Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath {} -ArgumentList @({elevated_args})",
            quote_powershell(&path_arg(powershell))
        ),
        "if($child.ExitCode -ne 0){exit $child.ExitCode}".to_owned(),
    ];
    lines.extend(follow_up.iter().cloned());
    script_reporting_errors_as_text(&lines)
}

/// `lines` as one script that stops at the first error and writes only its
/// message to standard error, in UTF-8, with exit code 1.
///
/// PowerShell started with `-EncodedCommand` and redirected output writes an
/// error that ends the script as CLIXML (`#< CLIXML <Objs ...>`), so a
/// declined UAC prompt reached the user as XML. The script runs on a console
/// of its own ([`hide_window`]), so switching that console to UTF-8 keeps a
/// localized message readable and changes no one else's console.
pub(crate) fn script_reporting_errors_as_text(lines: &[String]) -> String {
    format!(
        "$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';try{{[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)}}catch{{}};try{{{}}}catch{{[Console]::Error.WriteLine($_.Exception.Message);exit 1}}",
        lines.join(";")
    )
}

/// The outcome of an elevated provisioner run.
#[derive(Debug)]
pub(crate) struct ElevatedOutcome {
    pub code: Option<i32>,
    /// The provisioner's output, or PowerShell's error (for example a
    /// declined UAC prompt).
    pub detail: String,
}

/// Runs the provisioner elevated through one UAC prompt, then `follow_up`
/// as the user.
pub(crate) async fn run_elevated_provisioner(
    provisioner: &Path,
    args: &[String],
    follow_up: &[String],
) -> Result<ElevatedOutcome> {
    let log = std::env::temp_dir().join(format!(
        "vanora-sandbox-provisioner-{}.log",
        uuid::Uuid::new_v4()
    ));
    let powershell = powershell_program();
    let script = elevated_provisioner_script(&powershell, provisioner, args, &log, follow_up);
    let mut command = tokio::process::Command::new(&powershell);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(encode_powershell(&script));
    if let Some(directory) = provisioner.parent() {
        command.current_dir(directory);
    }
    hide_window(&mut command);
    let output = command
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("cannot run {}", powershell.display()));
    let logged = std::fs::read_to_string(&log)
        .map(|text| text.trim_start_matches('\u{feff}').trim().to_owned())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    let output = output?;
    let detail = if !logged.is_empty() {
        logged
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        } else {
            stderr.trim().to_owned()
        }
    };
    Ok(ElevatedOutcome {
        code: output.status.code(),
        detail,
    })
}

#[cfg(windows)]
fn hide_window(command: &mut tokio::process::Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut tokio::process::Command) {}

/// `path` for prefix comparisons: simplified, and on Windows lower case with
/// `\` separators and no trailing separator.
fn comparable(path: &Path) -> String {
    let path = dunce::simplified(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    } else {
        path.trim_end_matches('/').to_owned()
    }
}

/// Whether `path` is `root` or lies below it.
pub(crate) fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = comparable(path);
    let root = comparable(root);
    let separator = if cfg!(windows) { '\\' } else { '/' };
    path == root || path.starts_with(&format!("{root}{separator}"))
}

/// `root` with a leading `~` expanded to `home`.
pub(crate) fn expand_home(root: &str, home: &Path) -> PathBuf {
    if root == "~" {
        return home.to_path_buf();
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = root.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    PathBuf::from(root)
}

/// The `RUSTUP_HOME` sandboxed commands get, if any.
///
/// rustup proxies such as `~\.cargo\bin\cargo.exe` find toolchains through
/// `RUSTUP_HOME`, which the sandbox otherwise points at an empty workspace
/// folder. The sandbox account can read the host's rustup home only when it
/// was granted as a tool root, so it is passed on only then.
pub(crate) fn rustup_home_for(
    rustup_home: Option<&OsStr>,
    home: &Path,
    tool_roots: &[String],
) -> Option<PathBuf> {
    let rustup_home = rustup_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    tool_roots
        .iter()
        .any(|root| path_is_within(&rustup_home, &expand_home(root, home)))
        .then_some(rustup_home)
}

/// The Git worktree that contains `directory`: the nearest folder with a
/// `.git` entry.
pub(crate) fn git_worktree_root(directory: &Path) -> Option<PathBuf> {
    directory
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The `safe.directory` values for a trusted worktree root: the root and the
/// repositories below it, spelled with `/` as Git compares them.
pub(crate) fn git_safe_directories(root: &Path) -> Vec<String> {
    let path = dunce::simplified(root).to_string_lossy().replace('\\', "/");
    let base = path.trim_end_matches('/').to_owned();
    vec![path, format!("{base}/*")]
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: &str = "SERVICE_NAME: WindowsAgentSandboxBroker\r\n        TYPE               : 10  WIN32_OWN_PROCESS\r\n        STATE              : 4  RUNNING\r\n        WIN32_EXIT_CODE    : 0  (0x0)\r\n";

    fn stopped(code: u64) -> String {
        format!(
            "SERVICE_NAME: WindowsAgentSandboxBroker\r\n        STATE              : 1  STOPPED\r\n        WIN32_EXIT_CODE    : {code}  (0x0)\r\n"
        )
    }

    #[test]
    fn a_running_service_has_no_problem() {
        assert_eq!(
            service_unavailable_reason("Svc", Path::new(r"C:\Install"), RUNNING),
            None
        );
    }

    #[test]
    fn a_stopped_service_says_how_to_start_it() {
        let root = Path::new(r"C:\Install");
        let plain = service_unavailable_reason("Svc", root, &stopped(0)).unwrap();
        assert!(plain.contains("is stopped"), "{plain}");
        assert!(plain.contains("sc.exe start Svc"), "{plain}");

        let never = service_unavailable_reason("Svc", root, &stopped(1077)).unwrap();
        assert!(never.contains("has not been started"), "{never}");
        assert!(never.contains("upgrade"), "{never}");

        let failed = service_unavailable_reason("Svc", root, &stopped(5)).unwrap();
        assert!(failed.contains("Windows error 5"), "{failed}");
        assert!(failed.contains("service-state.json"), "{failed}");
    }

    #[test]
    fn a_pending_or_unreadable_state_is_reported() {
        let pending = "        STATE              : 2  START_PENDING\r\n";
        assert_eq!(
            service_unavailable_reason("Svc", Path::new("C:"), pending).as_deref(),
            Some("sandbox service Svc is start_pending")
        );
        assert_eq!(
            service_unavailable_reason("Svc", Path::new("C:"), "garbage").as_deref(),
            Some("sandbox service Svc is in an unknown state")
        );
    }

    #[test]
    fn only_features_both_sides_know_are_usable() {
        let broker = ["read-only".to_owned(), "future-thing".to_owned()];
        assert_eq!(usable_features(&broker, &["read-only"]), ["read-only"]);
        assert!(usable_features(&[], &["read-only"]).is_empty());
        assert!(usable_features(&broker, &[]).is_empty());
    }

    #[test]
    fn read_only_needs_the_feature() {
        assert!(read_only_problem(&[]).is_some());
        assert_eq!(read_only_problem(&["read-only".to_owned()]), None);
    }

    fn paths<'a>(workspace: &'a Path) -> ProvisionPaths<'a> {
        ProvisionPaths {
            broker: Path::new(r"C:\rt\sandbox-broker.exe"),
            runner: Path::new(r"C:\rt\sandbox-runner.exe"),
            install_root: Path::new(r"C:\ProgramData\Vanora\Sandbox"),
            workspace,
            pipe: DEFAULT_PIPE_NAME,
            service: DEFAULT_SERVICE_NAME,
        }
    }

    #[test]
    fn install_and_reinstall_provision_the_workspace_and_pipe() {
        let workspace = Path::new(r"C:\work");
        let install = provision_args(ProvisionOperation::Install, &paths(workspace));
        assert_eq!(
            install,
            [
                "--install-root",
                r"C:\ProgramData\Vanora\Sandbox",
                "--broker",
                r"C:\rt\sandbox-broker.exe",
                "--runner",
                r"C:\rt\sandbox-runner.exe",
                "--workspace",
                r"C:\work",
                "--pipe",
                DEFAULT_PIPE_NAME,
                "--service-name",
                DEFAULT_SERVICE_NAME,
            ]
        );
        let reinstall = provision_args(ProvisionOperation::Reinstall, &paths(workspace));
        assert_eq!(reinstall.last().map(String::as_str), Some("--reinstall"));
        assert_eq!(reinstall.len(), install.len() + 1);
    }

    #[test]
    fn upgrade_keeps_the_provisioned_workspace() {
        let args = provision_args(ProvisionOperation::Upgrade, &paths(Path::new(r"C:\work")));
        assert_eq!(args.first().map(String::as_str), Some("--upgrade"));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--workspace" || arg == "--pipe")
        );
        assert!(args.iter().any(|arg| arg == "--service-name"));
    }

    #[test]
    fn tool_root_commands_carry_the_record_and_each_root() {
        let record = Path::new(r"C:\agent\sandbox-tool-roots.json");
        assert_eq!(
            sync_tool_roots_args(
                record,
                &[
                    PathBuf::from(r"C:\Users\me\.cargo\bin"),
                    PathBuf::from(r"C:\Users\me\scoop\shims")
                ]
            ),
            [
                "--sync-tool-roots",
                "--tool-roots-record",
                r"C:\agent\sandbox-tool-roots.json",
                "--tool-root",
                r"C:\Users\me\.cargo\bin",
                "--tool-root",
                r"C:\Users\me\scoop\shims",
            ]
        );
        assert_eq!(
            suggest_tool_roots_args(record),
            [
                "--suggest-tool-roots",
                "--tool-roots-record",
                r"C:\agent\sandbox-tool-roots.json",
            ]
        );
        let uninstall = uninstall_args(Path::new(r"C:\Install"), "Svc", record);
        assert_eq!(uninstall.first().map(String::as_str), Some("--uninstall"));
        assert!(
            uninstall
                .windows(2)
                .any(|pair| pair == ["--tool-roots-record", r"C:\agent\sandbox-tool-roots.json"])
        );
    }

    #[test]
    fn provisioner_json_is_read_from_its_last_line() -> Result<()> {
        assert_eq!(
            parse_tool_root_sync("granting\n{\"granted\":[\"a\"],\"revoked\":[]}")?,
            ToolRootSync {
                granted: vec!["a".to_owned()],
                revoked: Vec::new(),
            }
        );
        assert_eq!(
            parse_tool_root_suggestions(
                "{\"suggestions\":[{\"root\":\"C:\\\\Users\\\\me\\\\.cargo\\\\bin\",\"reason\":\"cargo on PATH\"}]}"
            )?,
            vec![ToolRootSuggestion {
                root: r"C:\Users\me\.cargo\bin".to_owned(),
                reason: "cargo on PATH".to_owned(),
            }]
        );
        assert!(parse_tool_root_sync("not json").is_err());
        Ok(())
    }

    #[test]
    fn powershell_values_are_quoted_and_scripts_encoded_as_utf16() {
        assert_eq!(quote_powershell("it's"), "'it''s'");
        // "A" in UTF-16LE is 41 00.
        assert_eq!(encode_powershell("A"), "QQA=");
    }

    #[test]
    fn the_elevated_script_logs_the_provisioner_and_runs_the_follow_up_unelevated() {
        let script = elevated_provisioner_script(
            Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            Path::new(r"C:\rt\sandbox-provisioner.exe"),
            &["--install-root".to_owned(), r"C:\it's".to_owned()],
            Path::new(r"C:\Temp\log.txt"),
            &start_service_script("Svc"),
        );
        assert!(
            script.starts_with("$ErrorActionPreference='Stop'"),
            "{script}"
        );
        assert!(
            script.contains("Start-Process -Verb RunAs -Wait -PassThru"),
            "{script}"
        );
        assert!(
            script
                .contains(r"-FilePath 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe'"),
            "{script}"
        );
        // The follow-up runs after the elevated child, in the outer script.
        let start = script.find("Start-Process").unwrap();
        let follow_up = script.find("Get-Service -Name 'Svc'").unwrap();
        assert!(follow_up > start, "{script}");
        // The provisioner and its arguments are inside the encoded part.
        assert!(!script.contains("sandbox-provisioner.exe"), "{script}");
    }

    #[test]
    fn rustup_home_is_passed_only_when_a_tool_root_covers_it() {
        let home = if cfg!(windows) {
            PathBuf::from(r"C:\Users\me")
        } else {
            PathBuf::from("/home/me")
        };
        assert_eq!(rustup_home_for(None, &home, &[]), None);
        assert_eq!(
            rustup_home_for(None, &home, &["~/.rustup".to_owned()]),
            Some(home.join(".rustup"))
        );
        let explicit = home.join("toolchains");
        assert_eq!(
            rustup_home_for(
                Some(explicit.as_os_str()),
                &home,
                &[home.to_string_lossy().into_owned()]
            ),
            Some(explicit.clone())
        );
        assert_eq!(
            rustup_home_for(
                Some(explicit.as_os_str()),
                &home,
                &[home.join(".cargo").to_string_lossy().into_owned()]
            ),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_tool_root_matching_ignores_case_and_separators() {
        assert!(path_is_within(
            Path::new(r"C:\Users\Me\.RUSTUP"),
            Path::new("c:/users/me/")
        ));
        assert!(!path_is_within(
            Path::new(r"C:\Users\Meadow"),
            Path::new(r"C:\Users\Me")
        ));
    }

    #[test]
    fn git_safe_directories_cover_the_root_and_nested_repositories() {
        assert_eq!(
            git_safe_directories(Path::new(r"C:\work\repo")),
            if cfg!(windows) {
                vec!["C:/work/repo".to_owned(), "C:/work/repo/*".to_owned()]
            } else {
                vec![r"C:/work/repo".to_owned(), r"C:/work/repo/*".to_owned()]
            }
        );
    }

    /// An encoded script's error reaches standard error as its message, not
    /// as CLIXML, and stays readable when it is not ASCII.
    #[cfg(windows)]
    #[tokio::test]
    async fn script_errors_reach_standard_error_as_text() {
        let script =
            script_reporting_errors_as_text(&["throw 'install declined 已取消'".to_owned()]);
        let mut command = tokio::process::Command::new(powershell_program());
        command
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(encode_powershell(&script))
            .stdin(Stdio::null());
        hide_window(&mut command);
        let output = command.output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "install declined 已取消"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn sc_exe_reports_a_running_service_and_a_missing_one() {
        // Windows Management Instrumentation runs on every Windows machine.
        assert_eq!(
            query_service("Winmgmt", Path::new(DEFAULT_INSTALL_ROOT)).await,
            ServiceState::Running
        );
        assert_eq!(
            query_service(
                "VanoraSandboxServiceThatDoesNotExist",
                Path::new(DEFAULT_INSTALL_ROOT)
            )
            .await,
            ServiceState::NotInstalled
        );
    }

    /// A batch file that stands in for a runtime executable: it records its
    /// arguments and prints `output`.
    #[cfg(windows)]
    fn fake_executable(dir: &Path, name: &str, output: &str) -> (PathBuf, PathBuf) {
        let script = dir.join(format!("{name}.cmd"));
        let arguments = dir.join(format!("{name}-arguments.txt"));
        std::fs::write(
            &script,
            format!(
                "@echo off\r\necho %* > \"{}\"\r\necho {output}\r\n",
                arguments.display()
            ),
        )
        .unwrap();
        (script, arguments)
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn tool_roots_are_synced_and_suggested_through_the_provisioner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (provisioner, arguments) = fake_executable(
            dir.path(),
            "provisioner",
            r#"{"granted":["C:\\tools"],"revoked":[]}"#,
        );
        let record = dir.path().join("record.json");
        let sync = sync_tool_roots(&provisioner, &record, &[PathBuf::from(r"C:\tools")]).await?;
        assert_eq!(sync.granted, [r"C:\tools"]);
        let passed = std::fs::read_to_string(&arguments)?;
        assert!(passed.contains("--sync-tool-roots"), "{passed}");
        assert!(passed.contains(r"--tool-root C:\tools"), "{passed}");

        let (provisioner, _) = fake_executable(
            dir.path(),
            "suggester",
            r#"{"suggestions":[{"root":"C:\\Users\\me\\.cargo\\bin","reason":"cargo.exe"}]}"#,
        );
        let suggestions = suggest_tool_roots(&provisioner, &record).await?;
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].reason, "cargo.exe");
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_provisioner_failure_is_reported_with_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("failing.cmd");
        std::fs::write(
            &script,
            "@echo off\r\necho tool root refused 1>&2\r\nexit /b 3\r\n",
        )
        .unwrap();
        let error = sync_tool_roots(&script, &dir.path().join("record.json"), &[])
            .await
            .expect_err("a failing provisioner is an error");
        assert!(
            format!("{error:#}").contains("tool root refused"),
            "{error:#}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn probing_a_pipe_nobody_serves_fails_in_process() {
        let probe = probe_service(&format!(
            r"\\.\pipe\vanora-sandbox-test-{}",
            uuid::Uuid::new_v4()
        ))
        .await;
        assert!(!probe.ok, "{probe:?}");
        assert!(probe.features.is_empty());
        assert!(
            probe
                .reason
                .as_deref()
                .is_some_and(|reason| !reason.is_empty()),
            "{probe:?}"
        );
    }

    #[test]
    fn the_git_root_is_the_nearest_folder_with_git() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested)?;
        std::fs::create_dir(repo.join(".git"))?;
        assert_eq!(git_worktree_root(&nested), Some(repo));
        Ok(())
    }
}
