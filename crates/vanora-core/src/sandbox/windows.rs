//! Windows specifics of the sandbox: the broker service, the elevated
//! provisioner and tool-root grants.
//!
//! On Windows, sandboxed commands run as a separate, locked-down local
//! account, and a broker service owns its logons, file permissions, firewall
//! filters, desktops and Job objects. Vanora is the service's client: it
//! uses the sandbox library to run commands and discover the capabilities
//! of the installed service. What needs another identity runs separately:
//!
//! - The provisioner role built into `vanora.exe` installs,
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

/// Internal leading flag used when `vanora.exe` re-invokes itself as the
/// Windows sandbox provisioner.
pub(crate) const WINDOWS_PROVISIONER_DISPATCH_FLAG: &str = "--vanora-sandbox-provisioner";

/// Which Windows sandbox role `vanora.exe` was invoked to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowsSandboxRole {
    Broker,
    Runner,
    Provisioner,
}

/// Returns whether the current process should dispatch directly into one of
/// the Windows sandbox entry points instead of starting the CLI.
pub fn windows_sandbox_role_invocation() -> Option<WindowsSandboxRole> {
    let exe = std::env::current_exe().ok();
    let arg1 = std::env::args_os().nth(1);
    windows_sandbox_role_from(exe.as_deref(), arg1.as_deref())
}

fn windows_sandbox_role_from(
    exe: Option<&Path>,
    first_arg: Option<&OsStr>,
) -> Option<WindowsSandboxRole> {
    if let Some(name) = exe
        .and_then(Path::to_str)
        .and_then(|path| path.rsplit(['\\', '/']).next())
        .map(str::to_ascii_lowercase)
    {
        match name.as_str() {
            "sandbox-broker.exe" | "sandbox-broker" => return Some(WindowsSandboxRole::Broker),
            "sandbox-runner.exe" | "sandbox-runner" => return Some(WindowsSandboxRole::Runner),
            "sandbox-provisioner.exe" | "sandbox-provisioner" => {
                return Some(WindowsSandboxRole::Provisioner);
            }
            _ => {}
        }
    }
    if first_arg == Some(OsStr::new(WINDOWS_PROVISIONER_DISPATCH_FLAG)) {
        return Some(WindowsSandboxRole::Provisioner);
    }
    None
}

/// `sc.exe query` exits with this code for a service that does not exist.
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
/// Nothing started the service since boot, as with installs from before
/// automatic start.
const ERROR_SERVICE_NEVER_STARTED: u64 = 1077;

const SERVICE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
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
    pub workspace: Option<&'a Path>,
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
    let mut args = vec![WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned()];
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
        if let Some(workspace) = paths.workspace {
            args.extend(["--workspace".to_owned(), path_arg(workspace)]);
        }
        args.extend(["--pipe".to_owned(), paths.pipe.to_owned()]);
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
        WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned(),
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
        WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned(),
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
        WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned(),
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
/// The provisioner itself is what `Start-Process -Verb RunAs` starts, so the
/// UAC prompt names the program that will run as administrator. (Starting an
/// elevated PowerShell that ran it showed Microsoft's signed PowerShell
/// instead, whatever provisioner that PowerShell would then run.) The
/// elevated console cannot be redirected and closes when it exits, so the
/// provisioner writes its output to `log` (`--output-file`).
pub(crate) fn elevated_provisioner_script(
    provisioner: &Path,
    args: &[String],
    log: &Path,
    follow_up: &[String],
) -> String {
    let command_line = args
        .iter()
        .map(String::as_str)
        .chain(["--output-file", &path_arg(log)])
        .map(windows_command_line_argument)
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        "$ProgressPreference='SilentlyContinue'".to_owned(),
        format!(
            "$child=Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath {} -ArgumentList {}",
            quote_powershell(&path_arg(provisioner)),
            quote_powershell(&command_line)
        ),
        "if($child.ExitCode -ne 0){exit $child.ExitCode}".to_owned(),
    ];
    lines.extend(follow_up.iter().cloned());
    script_reporting_errors_as_text(&lines)
}

/// `argument` quoted for a Windows command line as the C runtime, and Rust's
/// `std::env::args`, split it back. `Start-Process -ArgumentList` passes one
/// string through unchanged, while an array of them is joined with spaces and
/// no quoting, which would split a path such as `C:\Program Files\Git`.
pub(crate) fn windows_command_line_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0usize;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote escaped.
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled so it stays a quote.
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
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
    let script = elevated_provisioner_script(provisioner, args, &log, follow_up);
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

/// The `safe.directory` values of the user's global Git configuration
/// (`~/.gitconfig` and `$XDG_CONFIG_HOME/git/config`), in the order Git reads
/// them, with an empty value clearing those before it as in Git. Includes
/// are not followed.
pub(crate) fn user_git_safe_directories(
    home: &Path,
    xdg_config_home: Option<&OsStr>,
) -> Vec<String> {
    let xdg = xdg_config_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("git")
        .join("config");
    let mut values = Vec::new();
    for file in [xdg, home.join(".gitconfig")] {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for value in git_config_safe_directories(&text) {
                if value.is_empty() {
                    values.clear();
                } else {
                    values.push(value);
                }
            }
        }
    }
    values
}

/// The `directory` values of the `[safe]` sections of Git configuration
/// `text`. Enough of Git's syntax for this key: comments, quotes and the
/// escapes Git writes; a value continued over lines is skipped.
fn git_config_safe_directories(text: &str) -> Vec<String> {
    let mut in_safe = false;
    let mut values = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let name = section.split(']').next().unwrap_or_default().trim();
            in_safe = name.eq_ignore_ascii_case("safe");
            continue;
        }
        if !in_safe {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("directory") || value.trim_end().ends_with('\\') {
            continue;
        }
        let mut parsed = String::new();
        let mut quoted = false;
        let mut chars = value.trim().chars();
        while let Some(character) = chars.next() {
            match character {
                '"' => quoted = !quoted,
                '\\' => match chars.next() {
                    Some('t') => parsed.push('\t'),
                    Some('n') => parsed.push('\n'),
                    Some(other) => parsed.push(other),
                    None => {}
                },
                '#' | ';' if !quoted => break,
                other => parsed.push(other),
            }
        }
        values.push(parsed.trim_end().to_owned());
    }
    values
}

/// Whether Git's `safe.directory` `values` trust the repository at `root`:
/// a value `*`, the root itself, or a value ending in `/*` above it. Paths
/// compare without regard to case or separators, as Git for Windows does.
pub(crate) fn git_safe_directory_trusts(values: &[String], root: &Path) -> bool {
    let root = comparable(root);
    values.iter().any(|value| {
        if value == "*" {
            return true;
        }
        let value = expand_home(value, &home_for_git())
            .to_string_lossy()
            .into_owned();
        match value
            .strip_suffix("/*")
            .or_else(|| value.strip_suffix("\\*"))
        {
            Some(parent) => {
                let parent = comparable(Path::new(parent));
                root.starts_with(&format!("{parent}{}", std::path::MAIN_SEPARATOR))
            }
            None => comparable(Path::new(&value)) == root,
        }
    })
}

/// The home folder Git expands `~` to.
fn home_for_git() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Whether the current user owns `path`, as Git checks before it uses a
/// repository. Unreadable owners count as someone else's.
#[cfg(windows)]
pub(crate) fn owned_by_current_user(path: &Path) -> bool {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree},
        Security::{
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    /// Frees what Win32 allocated with `LocalAlloc`.
    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { LocalFree(self.0) };
            }
        }
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut owner = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    // The owner points into the descriptor.
    let _descriptor = Local(descriptor);
    if status != ERROR_SUCCESS || owner.is_null() {
        return false;
    }
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = Token(token);
    let mut needed = 0u32;
    unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed) };
    // `u64` cells keep the SID pointer inside `TOKEN_USER` aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut needed,
        )
    } == 0
    {
        return false;
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    unsafe { EqualSid(owner, user.User.Sid) != 0 }
}

#[cfg(not(windows))]
pub(crate) fn owned_by_current_user(_path: &Path) -> bool {
    false
}

/// Which identity of the sandbox could change one of `programs` in `folder`,
/// as a sentence, or `None` when none can.
///
/// `install`, `upgrade` and `uninstall` run the provisioner as administrator,
/// and it installs the broker as a LocalSystem service. A folder sandboxed
/// commands can write, such as a build folder inside a sandbox workspace,
/// would let them replace those programs first. Match the provisioner's source
/// checks for the sandbox account, workspace groups, and broad Windows groups.
pub(crate) fn programs_writable_by_sandbox(folder: &Path, programs: &[&str]) -> Option<String> {
    if let Some(writer) = sandbox_writer(folder, true) {
        return Some(format!(
            "{writer} can change the folder {}",
            folder.display()
        ));
    }
    programs.iter().find_map(|program| {
        let path = folder.join(program);
        sandbox_writer(&path, false).map(|writer| format!("{writer} can change {}", path.display()))
    })
}

/// The first sandbox identity that owns `path` or has a right to change it.
/// An unreadable access control list counts as writable.
#[cfg(windows)]
fn sandbox_writer(path: &Path, directory: bool) -> Option<String> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_SUCCESS, LocalFree},
        Security::{
            ACL,
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        },
    };

    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { LocalFree(self.0) };
            }
        }
    }

    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut owner = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    // The owner and list point into the descriptor.
    let _descriptor = Local(descriptor);
    if status != ERROR_SUCCESS {
        return Some(format!(
            "anyone (its permissions cannot be read: error {status})"
        ));
    }
    if dacl.is_null() {
        return Some("anyone (it has no access control list)".to_owned());
    }
    if owner.is_null() {
        return Some("anyone (its owner cannot be read)".to_owned());
    }
    if let Some(writer) = sandbox_identity(owner) {
        return Some(writer);
    }
    unsafe { sandbox_dacl_writer(dacl, directory) }
}

/// # Safety
/// `dacl` points to a valid Windows ACL that remains allocated during the check.
#[cfg(windows)]
unsafe fn sandbox_dacl_writer(
    dacl: *const windows_sys::Win32::Security::ACL,
    directory: bool,
) -> Option<String> {
    use std::{ffi::c_void, ptr};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL_SIZE_INFORMATION, AclSizeInformation, GetAce,
        GetAclInformation,
    };

    const ACCESS_ALLOWED: u8 = 0;
    const INHERIT_ONLY: u8 = 0x08;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    // Write data / add file, and append data / add subfolder.
    const WRITE_CONTENT: u32 = 0x0002 | 0x0004;
    const DELETE_CHILD: u32 = 0x0040;
    let mut rights = GENERIC_ALL | GENERIC_WRITE | DELETE | WRITE_DAC | WRITE_OWNER | WRITE_CONTENT;
    if directory {
        rights |= DELETE_CHILD;
    }

    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Some("anyone (its permissions cannot be read)".to_owned());
    }
    (0..size.AceCount).find_map(|index| {
        let mut ace: *mut c_void = ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 || ace.is_null() {
            return Some("anyone (its permissions cannot be read)".to_owned());
        }
        let header_ptr: *const ACE_HEADER = ace.cast_const().cast();
        let (ace_type, ace_flags) = unsafe {
            (
                std::ptr::addr_of!((*header_ptr).AceType).read(),
                std::ptr::addr_of!((*header_ptr).AceFlags).read(),
            )
        };
        // Deny entries can only narrow what is granted; entries that only
        // pass to children do not apply to `path` itself.
        if ace_type != ACCESS_ALLOWED || ace_flags & INHERIT_ONLY != 0 {
            return None;
        }
        let ace_ptr: *const ACCESS_ALLOWED_ACE = ace.cast_const().cast();
        let mask = unsafe { std::ptr::addr_of!((*ace_ptr).Mask).read() };
        if mask & rights == 0 {
            return None;
        }
        // Compute the variable-length SID pointer from the raw ACE pointer so
        // no intermediate reference narrows provenance to the 4-byte SidStart.
        let sid_ptr = unsafe { std::ptr::addr_of!((*ace_ptr).SidStart) }
            .cast_mut()
            .cast::<c_void>();
        sandbox_identity(sid_ptr)
    })
}

#[cfg(not(windows))]
fn sandbox_writer(_path: &Path, _directory: bool) -> Option<String> {
    None
}

/// The name of `sid` when sandboxed commands hold it.
#[cfg(windows)]
fn sandbox_identity(sid: *mut std::ffi::c_void) -> Option<String> {
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::ConvertSidToStringSidW, LookupAccountSidW, SID_NAME_USE},
    };

    let mut text = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } != 0 && !text.is_null() {
        let length = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        let string = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
        unsafe { LocalFree(text.cast()) };
        match string.as_str() {
            "S-1-1-0" => return Some("Everyone".to_owned()),
            "S-1-5-11" => return Some("Authenticated Users (S-1-5-11)".to_owned()),
            "S-1-5-12" => return Some("RESTRICTED".to_owned()),
            "S-1-5-32-545" => return Some("BUILTIN\\Users (S-1-5-32-545)".to_owned()),
            _ => {}
        }
    }
    let mut name = vec![0u16; 256];
    let mut name_length = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_length = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    if unsafe {
        LookupAccountSidW(
            ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_length,
            domain.as_mut_ptr(),
            &mut domain_length,
            &mut kind,
        )
    } == 0
    {
        return None;
    }
    let name = String::from_utf16_lossy(&name[..name_length as usize]);
    let sandboxed = name.eq_ignore_ascii_case("VanoraSandboxRuntime")
        || name
            .get(..13)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("AgentSandbox-"));
    sandboxed.then_some(name)
}

/// The programs a shell reported it could not find in `output`: bash's
/// `name: command not found` and PowerShell's English `The term 'name' is
/// not recognized`. At most three, each once.
fn missing_programs(output: &str) -> Vec<String> {
    let patterns = [
        r"(?m)(?:^|: )([A-Za-z0-9][A-Za-z0-9._+-]*): command not found",
        r"The term '([A-Za-z0-9][A-Za-z0-9._+-]*)' is not recognized",
    ];
    let mut names: Vec<String> = Vec::new();
    for pattern in patterns {
        let pattern = regex::Regex::new(pattern).expect("valid missing-program pattern");
        for captures in pattern.captures_iter(output) {
            let name = captures[1].to_owned();
            if !names.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
    }
    names.truncate(3);
    names
}

/// The folder of `PATH` that holds the program `name`, trying it as written
/// and with each `PATHEXT` extension.
fn find_on_path(name: &str, path: &OsStr, extensions: &[String]) -> Option<PathBuf> {
    std::env::split_paths(path).find(|folder| {
        folder.is_absolute()
            && std::iter::once("")
                .chain(extensions.iter().map(String::as_str))
                .any(|extension| folder.join(format!("{name}{extension}")).is_file())
    })
}

/// A note for a sandboxed command whose shell could not find a program that
/// the user's own `PATH` (`path`) has in a folder under `home` that no tool
/// root covers. The sandbox account cannot read such folders, so the program
/// is missing inside the sandbox only, and granting its folder fixes that.
pub(crate) fn missing_tool_hint(
    output: &str,
    path: Option<&OsStr>,
    home: &Path,
    tool_roots: &[String],
) -> Option<String> {
    let names = missing_programs(output);
    if names.is_empty() {
        return None;
    }
    let path = path?;
    let extensions = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let roots = tool_roots
        .iter()
        .map(|root| expand_home(root, home))
        .collect::<Vec<_>>();
    let unreachable = names
        .into_iter()
        .filter_map(|name| {
            let folder = find_on_path(&name, path, &extensions)?;
            (path_is_within(&folder, home)
                && !roots.iter().any(|root| path_is_within(&folder, root)))
            .then(|| format!("`{name}` ({})", folder.display()))
        })
        .collect::<Vec<_>>();
    if unreachable.is_empty() {
        return None;
    }
    Some(format!(
        "vanora-sandbox: {} is on the user's PATH in a folder under their profile, which sandboxed commands cannot read. `vanora sandbox suggest --add` (or `/sandbox suggest add`) grants the sandbox access to such tool folders.",
        unreachable.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn provisioning_rejects_broad_group_write_access() {
        use std::ptr;
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                GetSecurityDescriptorDacl,
            },
        };

        for (sddl, expected) in [
            ("D:(A;;FW;;;AU)", Some("Authenticated Users (S-1-5-11)")),
            ("D:(A;;FW;;;BU)", Some("BUILTIN\\Users (S-1-5-32-545)")),
            ("D:(A;;FR;;;AU)(A;;FR;;;BU)", None),
        ] {
            let encoded = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
            let mut descriptor = ptr::null_mut();
            assert_ne!(
                unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        encoded.as_ptr(),
                        SDDL_REVISION_1,
                        &mut descriptor,
                        ptr::null_mut(),
                    )
                },
                0,
                "{sddl}"
            );
            let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut());
            assert_ne!(
                unsafe {
                    GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
                },
                0
            );
            assert!(present != 0 && !dacl.is_null());
            let writer = unsafe { sandbox_dacl_writer(dacl, false) };
            unsafe { LocalFree(descriptor) };
            assert_eq!(writer.as_deref(), expected, "{sddl}");
        }
    }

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

    fn paths<'a>(workspace: &'a Path) -> ProvisionPaths<'a> {
        ProvisionPaths {
            broker: Path::new(r"C:\rt\sandbox-broker.exe"),
            runner: Path::new(r"C:\rt\sandbox-runner.exe"),
            install_root: Path::new(r"C:\ProgramData\Vanora\Sandbox"),
            workspace: Some(workspace),
            pipe: DEFAULT_PIPE_NAME,
            service: DEFAULT_SERVICE_NAME,
        }
    }

    #[test]
    fn windows_sandbox_roles_dispatch_from_exe_name_or_provisioner_flag() {
        assert_eq!(
            windows_sandbox_role_from(
                Some(Path::new(r"C:\Sandbox\broker\sandbox-broker.exe")),
                None
            ),
            Some(WindowsSandboxRole::Broker)
        );
        assert_eq!(
            windows_sandbox_role_from(
                Some(Path::new(r"C:\Sandbox\runner\SANDBOX-RUNNER.EXE")),
                None
            ),
            Some(WindowsSandboxRole::Runner)
        );
        assert_eq!(
            windows_sandbox_role_from(
                Some(Path::new(r"C:\Vanora\vanora.exe")),
                Some(OsStr::new(WINDOWS_PROVISIONER_DISPATCH_FLAG))
            ),
            Some(WindowsSandboxRole::Provisioner)
        );
        assert_eq!(
            windows_sandbox_role_from(
                Some(Path::new(r"C:\Vanora\vanora.exe")),
                Some(OsStr::new("sandbox"))
            ),
            None
        );
    }

    #[test]
    fn install_and_reinstall_provision_the_workspace_and_pipe() {
        let workspace = Path::new(r"C:\work");
        let install = provision_args(ProvisionOperation::Install, &paths(workspace));
        assert_eq!(
            install,
            [
                WINDOWS_PROVISIONER_DISPATCH_FLAG,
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
    fn service_only_install_omits_the_workspace_and_keeps_the_pipe() {
        let paths = ProvisionPaths {
            workspace: None,
            ..paths(Path::new(r"C:\Vanora"))
        };
        for operation in [ProvisionOperation::Install, ProvisionOperation::Reinstall] {
            let args = provision_args(operation, &paths);
            assert!(!args.iter().any(|arg| arg == "--workspace"));
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--pipe", DEFAULT_PIPE_NAME])
            );
        }
    }

    #[test]
    fn upgrade_keeps_the_provisioned_workspace() {
        let args = provision_args(ProvisionOperation::Upgrade, &paths(Path::new(r"C:\work")));
        assert_eq!(
            args.get(..2),
            Some(
                &[
                    WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned(),
                    "--upgrade".to_owned(),
                ][..]
            )
        );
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
                WINDOWS_PROVISIONER_DISPATCH_FLAG,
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
                WINDOWS_PROVISIONER_DISPATCH_FLAG,
                "--suggest-tool-roots",
                "--tool-roots-record",
                r"C:\agent\sandbox-tool-roots.json",
            ]
        );
        let uninstall = uninstall_args(Path::new(r"C:\Install"), "Svc", record);
        assert_eq!(
            uninstall.get(..2),
            Some(
                &[
                    WINDOWS_PROVISIONER_DISPATCH_FLAG.to_owned(),
                    "--uninstall".to_owned(),
                ][..]
            )
        );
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
    fn the_elevated_script_starts_the_provisioner_and_runs_the_follow_up_unelevated() {
        let script = elevated_provisioner_script(
            Path::new(r"C:\rt\sandbox-provisioner.exe"),
            &[
                "--install-root".to_owned(),
                r"C:\Program Files\it's".to_owned(),
            ],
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
        // UAC names the provisioner, not PowerShell.
        assert!(
            script.contains(r"-FilePath 'C:\rt\sandbox-provisioner.exe'"),
            "{script}"
        );
        // One command line, quoted for the C runtime, then for PowerShell.
        assert!(
            script.contains(
                r#"-ArgumentList '--install-root "C:\Program Files\it''s" --output-file C:\Temp\log.txt'"#
            ),
            "{script}"
        );
        // The follow-up runs after the elevated child, in the outer script.
        let start = script.find("Start-Process").unwrap();
        let follow_up = script.find("Get-Service -Name 'Svc'").unwrap();
        assert!(follow_up > start, "{script}");
    }

    #[test]
    fn command_line_arguments_split_back_as_given() {
        assert_eq!(windows_command_line_argument("plain"), "plain");
        assert_eq!(windows_command_line_argument(""), r#""""#);
        assert_eq!(
            windows_command_line_argument(r"C:\Program Files\Git"),
            r#""C:\Program Files\Git""#
        );
        // A trailing backslash would otherwise escape the closing quote.
        assert_eq!(windows_command_line_argument(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(
            windows_command_line_argument(r#"say "hi""#),
            r#""say \"hi\"""#
        );
        assert_eq!(windows_command_line_argument(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(windows_command_line_argument(r"a\b"), r"a\b");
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

    #[test]
    fn missing_programs_are_read_from_bash_and_powershell_errors() {
        assert_eq!(
            missing_programs(
                "/usr/bin/bash: line 1: node: command not found\nbash: npm: command not found\n/usr/bin/bash: line 1: node: command not found\n"
            ),
            ["node", "npm"]
        );
        assert_eq!(
            missing_programs(
                "python : The term 'python' is not recognized as the name of a cmdlet"
            ),
            ["python"]
        );
        assert!(missing_programs("error: could not compile `x`").is_empty());
        assert!(missing_programs("bash: line 1: a b: command not found").is_empty());
    }

    #[test]
    fn a_missing_tool_under_the_profile_outside_the_tool_roots_gets_a_hint() -> Result<()> {
        let home = tempfile::tempdir()?;
        let tools = home.path().join("scoop").join("shims");
        let granted = home.path().join(".cargo").join("bin");
        std::fs::create_dir_all(&tools)?;
        std::fs::create_dir_all(&granted)?;
        let executable = if cfg!(windows) { "node.exe" } else { "node" };
        std::fs::write(tools.join(executable), b"")?;
        std::fs::write(
            granted.join(if cfg!(windows) { "cargo.exe" } else { "cargo" }),
            b"",
        )?;
        let path = std::env::join_paths([&granted, &tools])?;
        let roots = ["~/.cargo/bin".to_owned()];
        let hint = missing_tool_hint(
            "bash: line 1: node: command not found\nbash: line 1: cargo: command not found\nbash: line 1: absent: command not found",
            Some(&path),
            home.path(),
            &roots,
        )
        .expect("node is under the profile and not granted");
        assert!(hint.contains("`node`"), "{hint}");
        assert!(hint.contains(&tools.display().to_string()), "{hint}");
        assert!(hint.contains("vanora sandbox suggest --add"), "{hint}");
        // A granted tool is missing for another reason, and so is one that
        // is nowhere on the user's PATH.
        assert!(!hint.contains("cargo"), "{hint}");
        assert!(!hint.contains("absent"), "{hint}");
        assert_eq!(
            missing_tool_hint(
                "bash: line 1: cargo: command not found",
                Some(&path),
                home.path(),
                &roots
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn safe_directories_are_read_from_the_safe_sections_of_git_configuration() {
        let text = "[user]\n\tdirectory = not-this\n[safe]\n\tdirectory = C:/work/repo\n\tdirectory = \"C:/with space/x\" # note\n\tDirectory=C:\\\\escaped\\\\path\n[Safe]\n\tdirectory =\n\tdirectory = *\n[core]\n\tdirectory = nor-this\n";
        assert_eq!(
            git_config_safe_directories(text),
            [
                "C:/work/repo",
                "C:/with space/x",
                r"C:\escaped\path",
                "",
                "*"
            ]
        );
    }

    #[test]
    fn the_users_global_safe_directories_are_read_in_order_and_an_empty_value_resets() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join(".config").join("git"))?;
        std::fs::write(
            home.path().join(".config").join("git").join("config"),
            "[safe]\n\tdirectory = /cleared\n",
        )?;
        std::fs::write(
            home.path().join(".gitconfig"),
            "[safe]\n\tdirectory =\n\tdirectory = /kept\n",
        )?;
        assert_eq!(user_git_safe_directories(home.path(), None), ["/kept"]);
        assert!(user_git_safe_directories(&home.path().join("missing"), None).is_empty());
        Ok(())
    }

    #[test]
    fn safe_directory_values_trust_the_root_by_name_wildcard_or_parent() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\Work\Repo")
        } else {
            PathBuf::from("/work/repo")
        };
        let trusts = |value: &str| git_safe_directory_trusts(&[value.to_owned()], &root);
        assert!(trusts("*"));
        if cfg!(windows) {
            assert!(trusts("C:/work/repo"));
            assert!(trusts("c:/WORK/repo/"));
            assert!(trusts("C:/work/*"));
            assert!(!trusts("C:/work"));
            assert!(!trusts("C:/work/repo/*"));
            assert!(!trusts("C:/work/rep"));
        } else {
            assert!(trusts("/work/repo"));
            assert!(trusts("/work/*"));
            assert!(!trusts("/work"));
        }
        assert!(!git_safe_directory_trusts(&[], &root));
    }

    /// Whether a new folder is the user's depends on elevation (an elevated
    /// administrator's folders belong to Administrators), so only folders
    /// that are never the user's are checked here.
    #[cfg(windows)]
    #[test]
    fn folders_of_other_owners_and_missing_ones_are_not_the_users() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!owned_by_current_user(&dir.path().join("missing")));
        // The system folder belongs to TrustedInstaller.
        assert!(!owned_by_current_user(&system32_tool("")));
        Ok(())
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
