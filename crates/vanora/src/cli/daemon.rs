//! Detached server lifecycle and discovery for CLI and remote control.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::runtime::daemon::{DaemonDiscovery, DaemonEndpoint, LocalEndpoint};
use crate::runtime::environment_limit_from;

#[derive(Debug, Parser)]
#[command(
    name = "vanora daemon",
    version,
    about = "Run and control the user-level Vanora server that outlives the TUI",
    after_help = "The server publishes its URL, owner token, and PID to $VANORA_DAEMON_FILE, \
                  or ~/.vanora/run/daemon.json when that is unset. `vanora --daemon` starts it on \
                  demand and attaches to a new session, so goal continuation keeps running \
                  after the TUI exits."
)]
struct DaemonArgs {
    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Start a detached server and wait for it to publish its endpoint.
    Start,
    /// Ask the running server to shut down.
    Stop,
    /// Report the running server's URL and PID.
    Status {
        /// Print machine-readable JSON without credentials.
        #[arg(long)]
        json: bool,
    },
}

/// How long `vanora daemon start` waits for the new server to publish its
/// endpoint, and `stop` waits for it to exit after the stop request.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(15);
// HTTPS connections and workers each have a 30-second shutdown grace period.
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(65);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(50);
const DAEMON_START_TIMEOUT_ENV: &str = "VANORA_DAEMON_START_TIMEOUT_MS";
const DAEMON_STOP_TIMEOUT_ENV: &str = "VANORA_DAEMON_STOP_TIMEOUT_MS";
const DAEMON_POLL_INTERVAL_ENV: &str = "VANORA_DAEMON_POLL_INTERVAL_MS";

/// Lifecycle waits for the detached server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DaemonTimings {
    start: Duration,
    stop: Duration,
    poll: Duration,
}

impl DaemonTimings {
    /// Resolve the deployment overrides, keeping the compiled defaults when a
    /// variable is absent, malformed, or zero.
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            start: Duration::from_millis(environment_limit_from(
                &lookup,
                DAEMON_START_TIMEOUT_ENV,
                DAEMON_START_TIMEOUT.as_millis() as u64,
            )),
            stop: Duration::from_millis(environment_limit_from(
                &lookup,
                DAEMON_STOP_TIMEOUT_ENV,
                DAEMON_STOP_TIMEOUT.as_millis() as u64,
            )),
            poll: Duration::from_millis(environment_limit_from(
                &lookup,
                DAEMON_POLL_INTERVAL_ENV,
                DAEMON_POLL_INTERVAL.as_millis() as u64,
            )),
        }
    }

    fn configured() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }
}

/// Render a configured wait for the lifecycle error messages. Whole seconds
/// keep the historical wording; sub-second overrides stay readable.
fn describe_timeout(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

pub(crate) async fn run(argv: impl IntoIterator<Item = OsString>) -> Result<ExitCode> {
    let path = crate::runtime::daemon::daemon_file_path()?;
    match DaemonArgs::parse_from(argv).command {
        DaemonCommand::Start => {
            crate::runtime::storage::migration::migrate_if_needed(
                &crate::runtime::resolve_agent_dir()?,
            )?;
            // The same Core as every other start, so Remote can turn on later
            // without a restart.
            super::remote_control::start_shared_core(&path, None, None).await?;
            Ok(ExitCode::SUCCESS)
        }
        DaemonCommand::Stop => stop_daemon(&path).await,
        DaemonCommand::Status { json } => {
            if json {
                daemon_status_json(&path)
            } else {
                daemon_status(&path)
            }
        }
    }
}

/// Starts a detached server unless the endpoint already names a live process.
///
/// Logs go to a file. The daemon publishes its generated credential through
/// the discovery file.
pub(crate) async fn start_daemon(
    path: &Path,
    args: &[OsString],
    expected: Option<&str>,
    replace: Option<&DaemonEndpoint>,
) -> Result<()> {
    let _lifecycle = lock_daemon_lifecycle(path).await?;
    let running = live_daemon_endpoint(path)?;
    if let Some(previous) = replace {
        // A confirmation applies only to the Core we probed. Keep the lifecycle
        // lock until the replacement publishes its own credentials.
        anyhow::ensure!(
            running.as_ref() == Some(previous) && previous.pid != std::process::id(),
            "The local Core changed. Review Remote settings and try again."
        );
        stop_running_daemon(path, previous).await?;
    } else if let Some(endpoint) = running {
        if let Some(expected) = expected {
            let actual = url::Url::parse(&endpoint.url)?;
            let requested = url::Url::parse(expected)?;
            let same = if requested.port() == Some(0) {
                requested.scheme() == actual.scheme() && requested.host() == actual.host()
            } else {
                requested == actual
            };
            anyhow::ensure!(
                same,
                "Vanora is already running at {}; use `vanora daemon stop` before changing its endpoint",
                endpoint.url
            );
        }
        return Ok(());
    }
    crate::runtime::daemon::remove_daemon_endpoint(path)?;
    cleanup_stale_local_endpoint(path).await;
    let log_path = daemon_log_path(path);
    let parent = log_path
        .parent()
        .context("the Vanora daemon log has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create the Vanora daemon directory {}", parent.display()))?;
    let log = daemon_log_file(&log_path)?;

    let executable = env::current_exe().context("locate the vanora executable")?;
    let mut command = Command::new(executable);
    command.arg("serve");
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        command.arg("--agent-dir").arg(agent_dir);
    }
    // The Core serves every project of the user. Started from a Git hook, it
    // would otherwise run the Git commands of all of them in that repository.
    for name in crate::runtime::REDIRECTING_GIT_VARIABLES {
        command.env_remove(name);
    }
    command
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
        .env_remove("VANORA_RELAY_ACCESS_TOKEN")
        .args(args)
        .arg("--daemon-file")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().with_context(|| {
            format!("duplicate the Vanora daemon log {}", log_path.display())
        })?))
        .stderr(Stdio::from(log));
    let mut child = crate::runtime::daemon::spawn_detached(&mut command)
        .with_context(|| format!("start the Vanora daemon; its log is {}", log_path.display()))?;

    let timings = DaemonTimings::configured();
    let deadline = Instant::now() + timings.start;
    loop {
        if live_daemon_endpoint(path)?.is_some_and(|endpoint| endpoint.pid == child.id()) {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .context("check the Vanora daemon process")?
        {
            bail!(
                "the Vanora daemon exited with {status} before publishing {}; see {}",
                path.display(),
                log_path.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if crate::runtime::daemon::read_daemon_endpoint(path)?
                .is_some_and(|endpoint| endpoint.pid == child.id())
            {
                crate::runtime::daemon::remove_daemon_endpoint(path)?;
            }
            bail!(
                "the Vanora daemon did not publish {} within {}; see {}",
                path.display(),
                describe_timeout(timings.start),
                log_path.display()
            );
        }
        tokio::time::sleep(timings.poll).await;
    }
}

/// Asks the running daemon to shut down and waits for it to exit.
pub(crate) async fn stop_daemon(path: &Path) -> Result<ExitCode> {
    let _lifecycle = lock_daemon_lifecycle(path).await?;
    let Some(endpoint) = live_daemon_endpoint(path)? else {
        crate::runtime::daemon::remove_daemon_endpoint(path)?;
        eprintln!("Vanora daemon is not running");
        return Ok(ExitCode::SUCCESS);
    };
    stop_running_daemon(path, &endpoint).await?;
    crate::runtime::daemon::remove_daemon_endpoint(path)?;
    cleanup_stale_local_endpoint(path).await;
    eprintln!("Stopped the Vanora daemon (pid {})", endpoint.pid);
    Ok(ExitCode::SUCCESS)
}

async fn stop_running_daemon(path: &Path, endpoint: &DaemonEndpoint) -> Result<()> {
    crate::runtime::daemon::terminate_process(endpoint.pid)?;
    let timings = DaemonTimings::configured();
    let deadline = Instant::now() + timings.stop;
    while let Some(published) = crate::runtime::daemon::read_daemon_endpoint(path)? {
        anyhow::ensure!(
            published == *endpoint,
            "The local Core changed during shutdown"
        );
        if !crate::runtime::daemon::endpoint_owner_is_live(endpoint) {
            break;
        }
        if Instant::now() >= deadline {
            bail!(
                "the Vanora daemon (pid {}) did not exit within {} of the stop request",
                endpoint.pid,
                describe_timeout(timings.stop)
            );
        }
        tokio::time::sleep(timings.poll).await;
    }
    Ok(())
}

async fn lock_daemon_lifecycle(path: &Path) -> Result<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    tokio::task::spawn_blocking(move || {
        let parent = lock_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        lock.lock()
            .with_context(|| format!("lock daemon lifecycle at {}", lock_path.display()))?;
        Ok(lock)
    })
    .await?
}

/// Reports the daemon's URL and PID without printing its owner token.
pub(crate) fn daemon_status(path: &Path) -> Result<ExitCode> {
    match live_daemon_discovery(path)? {
        Some(discovery) => {
            let endpoint = discovery.endpoint;
            println!("url: {}", endpoint.url);
            for address in endpoint.additional_lan_addresses {
                println!("lan: https://{address}");
            }
            if let Some(socket) = endpoint.local_socket {
                println!("local: unix://{}", socket.display());
            }
            for local in discovery.local_endpoints {
                match local {
                    LocalEndpoint::Unix { path } => {
                        let scheme = if path.to_string_lossy().starts_with(r"\\.\pipe\") {
                            "pipe"
                        } else {
                            "unix"
                        };
                        println!("local: {scheme}://{}", path.display());
                    }
                }
            }
            println!("pid: {}", endpoint.pid);
            Ok(ExitCode::SUCCESS)
        }
        None => {
            eprintln!("Vanora daemon is not running");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Reports the selected program identity, protocol version, and running
/// instance details as JSON. Credentials from the discovery file are never
/// included.
pub(crate) fn daemon_status_json(path: &Path) -> Result<ExitCode> {
    let value = daemon_status_value(path)?;
    println!("{}", serde_json::to_string(&value)?);
    Ok(ExitCode::SUCCESS)
}

fn daemon_status_value(path: &Path) -> Result<serde_json::Value> {
    let current_identity = crate::runtime::daemon::core_identity();
    let discovery = live_daemon_discovery(path)?;
    Ok(match discovery {
        Some(discovery) => {
            let endpoint = discovery.endpoint;
            serde_json::json!({
                "running": true,
                "url": endpoint.url,
                "localSocket": endpoint.local_socket,
                "localEndpoints": discovery.local_endpoints,
                "pid": endpoint.pid,
                "coreIdentity": endpoint.core_identity.unwrap_or(current_identity),
                "coreVersion": env!("CARGO_PKG_VERSION"),
                "protocolVersion": vanora_core::protocol::PROTOCOL_VERSION,
            })
        }
        None => serde_json::json!({
            "running": false,
            "url": serde_json::Value::Null,
            "localSocket": serde_json::Value::Null,
            "localEndpoints": [],
            "pid": serde_json::Value::Null,
            "coreIdentity": current_identity,
            "coreVersion": env!("CARGO_PKG_VERSION"),
            "protocolVersion": vanora_core::protocol::PROTOCOL_VERSION,
        }),
    })
}

/// Reads a published endpoint whose Core still runs and serves it.
///
/// A corrupt file is reported and then treated as absent, so `start` can
/// replace it and the read-only commands degrade to "not running". So is a
/// file whose PID the system recycled for another program.
pub(crate) fn live_daemon_endpoint(
    path: &Path,
) -> Result<Option<crate::runtime::daemon::DaemonEndpoint>> {
    match crate::runtime::daemon::read_daemon_endpoint(path) {
        Ok(Some(endpoint)) if crate::runtime::daemon::endpoint_is_running(&endpoint) => {
            Ok(Some(endpoint))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            eprintln!("vanora: ignoring the Vanora daemon file: {error:#}");
            Ok(None)
        }
    }
}

/// Reads the complete published discovery document when its Core still runs.
pub(crate) fn live_daemon_discovery(path: &Path) -> Result<Option<DaemonDiscovery>> {
    match crate::runtime::daemon::read_daemon_discovery(path) {
        Ok(Some(discovery)) if crate::runtime::daemon::endpoint_is_running(&discovery.endpoint) => {
            Ok(Some(discovery))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            eprintln!("vanora: ignoring the Vanora daemon file: {error:#}");
            Ok(None)
        }
    }
}

/// Cleans a stale local IPC endpoint while the caller holds the daemon
/// lifecycle lock. Errors are diagnostic only: the loopback HTTP listener
/// must still start if local IPC cannot be prepared.
async fn cleanup_stale_local_endpoint(path: &Path) {
    let daemon_file = path.to_path_buf();
    let outcome = tokio::task::spawn_blocking(move || {
        crate::server::ipc::cleanup_stale_local_endpoint_for_daemon_file(&daemon_file)
    })
    .await;
    match outcome {
        Ok(Ok(
            crate::server::ipc::CleanupOutcome::Absent
            | crate::server::ipc::CleanupOutcome::Removed
            | crate::server::ipc::CleanupOutcome::Unsupported,
        )) => {}
        Ok(Ok(crate::server::ipc::CleanupOutcome::Live)) => {
            eprintln!(
                "vanora: a local IPC endpoint is already listening; continuing without replacing it"
            );
        }
        Ok(Err(error)) => {
            eprintln!("vanora: could not clean the stale local IPC endpoint: {error:#}");
        }
        Err(error) => {
            eprintln!("vanora: local IPC endpoint cleanup task failed: {error}");
        }
    }
}

/// The daemon's standard output and standard error, next to its endpoint.
fn daemon_log_path(path: &Path) -> PathBuf {
    if let Ok(directory) = crate::runtime::resolve_agent_dir()
        && crate::runtime::daemon::default_daemon_path(&directory) == path
    {
        return directory.join("logs").join("daemon.log");
    }
    path.with_file_name("daemon.log")
}

fn daemon_log_file(path: &Path) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options
        .open(path)
        .with_context(|| format!("open the Vanora daemon log {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Older installations may have a log containing a generated token.
        let permissions = log.metadata()?.permissions();
        if permissions.mode() & 0o777 != 0o600 {
            log.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restrict the Vanora daemon log {}", path.display()))?;
        }
    }
    Ok(log)
}

/// Publishes this server's endpoint for `vanora daemon` and the TUI, removing
/// the discovery file when the server exits.
pub(crate) struct DaemonEndpointFile {
    path: PathBuf,
    /// The published local endpoints until the server takes them over.
    local_endpoints: Option<crate::server::ipc::PreparedEndpoints>,
}

impl DaemonEndpointFile {
    pub(crate) fn publish(
        path: &Path,
        url: String,
        token: &str,
        additional_lan_addresses: Vec<std::net::SocketAddr>,
    ) -> Result<Self> {
        let local_endpoints = crate::server::ipc::PreparedEndpoints::prepare(path);
        let local = local_endpoints.registered();
        let endpoint = crate::runtime::daemon::DaemonEndpoint {
            url,
            additional_lan_addresses,
            token: token.to_owned(),
            pid: std::process::id(),
            pid_start_ticks: crate::runtime::daemon::process_start_ticks(std::process::id()),
            core_identity: Some(crate::runtime::daemon::core_identity()),
            local_socket: local.local_socket,
        };
        crate::runtime::daemon::write_daemon_endpoint_with_local_endpoints(
            path,
            &endpoint,
            local.local_endpoints,
        )?;
        Ok(Self {
            path: path.to_path_buf(),
            local_endpoints: Some(local_endpoints),
        })
    }

    /// The local endpoints the discovery file names, for the server to serve.
    pub(crate) fn take_local_endpoints(&mut self) -> Option<crate::server::ipc::PreparedEndpoints> {
        self.local_endpoints.take()
    }
}

impl Drop for DaemonEndpointFile {
    fn drop(&mut self) {
        // Left here only if the server never started.
        drop(self.local_endpoints.take());
        // Only take the file away while it still names this process. A
        // successor that already judged this endpoint dead and published its
        // own must not have its discovery file deleted by this exit.
        let still_ours = crate::runtime::daemon::read_daemon_endpoint(&self.path)
            .ok()
            .flatten()
            .is_none_or(|endpoint| endpoint.pid == std::process::id());
        if !still_ours {
            return;
        }
        if let Err(error) = crate::runtime::daemon::remove_daemon_endpoint(&self.path) {
            eprintln!(
                "vanora: could not remove the Vanora daemon file {}: {error:#}",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deployments can stretch or shorten lifecycle waits, while the compiled
    /// values remain the defaults for every unset variable.
    #[test]
    fn daemon_timings_default_to_the_process_lifetime_and_follow_overrides() {
        let defaults = DaemonTimings::from_lookup(|_: &str| None);
        assert_eq!(defaults.start, DAEMON_START_TIMEOUT);
        assert_eq!(defaults.stop, DAEMON_STOP_TIMEOUT);
        assert_eq!(defaults.poll, DAEMON_POLL_INTERVAL);

        let overrides = DaemonTimings::from_lookup(|key| match key {
            DAEMON_START_TIMEOUT_ENV => Some("1200".to_owned()),
            DAEMON_STOP_TIMEOUT_ENV => Some("2400".to_owned()),
            DAEMON_POLL_INTERVAL_ENV => Some("25".to_owned()),
            _ => None,
        });
        assert_eq!(overrides.start, Duration::from_millis(1_200));
        assert_eq!(overrides.stop, Duration::from_millis(2_400));
        assert_eq!(overrides.poll, Duration::from_millis(25));
    }

    #[test]
    fn a_guard_never_deletes_a_successors_endpoint_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let guard =
            DaemonEndpointFile::publish(&path, "https://127.0.0.1:1".to_owned(), "one", Vec::new())
                .expect("publish our endpoint");
        assert!(path.exists());

        // A successor judged this endpoint dead and published its own.
        crate::runtime::daemon::write_daemon_endpoint(
            &path,
            &crate::runtime::daemon::DaemonEndpoint {
                url: "https://127.0.0.1:2".to_owned(),
                additional_lan_addresses: Vec::new(),
                token: "two".to_owned(),
                pid: std::process::id().wrapping_add(1),
                pid_start_ticks: None,
                core_identity: None,
                local_socket: None,
            },
        )
        .expect("publish successor endpoint");

        drop(guard);
        assert!(
            path.exists(),
            "the exiting server must not delete the successor's discovery file"
        );
        let endpoint = crate::runtime::daemon::read_daemon_endpoint(&path)
            .expect("read successor endpoint")
            .expect("file present");
        assert_eq!(endpoint.token, "two");

        // A guard that still owns its file removes it on drop.
        let own = directory.path().join("own.json");
        let guard = DaemonEndpointFile::publish(
            &own,
            "https://127.0.0.1:3".to_owned(),
            "three",
            Vec::new(),
        )
        .expect("publish own endpoint");
        assert!(own.exists());
        drop(guard);
        assert!(!own.exists(), "our own discovery file is cleaned up");
    }
    #[test]
    fn daemon_status_json_reports_identity_without_the_owner_token() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.json");
        let stopped = daemon_status_value(&missing).unwrap();
        assert_eq!(stopped["running"], false);
        assert!(stopped["url"].is_null());
        assert!(stopped["pid"].is_null());
        assert_eq!(
            stopped["coreIdentity"],
            crate::runtime::daemon::core_identity()
        );
        assert_eq!(stopped["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            stopped["protocolVersion"],
            vanora_core::protocol::PROTOCOL_VERSION
        );

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let path = directory.path().join("daemon.json");
        let token = "daemon-status-secret-token";
        crate::runtime::daemon::write_daemon_endpoint(
            &path,
            &crate::runtime::daemon::DaemonEndpoint {
                url: format!("http://{address}"),
                additional_lan_addresses: Vec::new(),
                token: token.to_owned(),
                pid: std::process::id(),
                pid_start_ticks: crate::runtime::daemon::process_start_ticks(std::process::id()),
                core_identity: Some("0.1.0+core.1".to_owned()),
                local_socket: None,
            },
        )
        .unwrap();
        let running = daemon_status_value(&path).unwrap();
        assert_eq!(running["running"], true);
        assert_eq!(running["url"], format!("http://{address}"));
        assert_eq!(running["pid"], std::process::id());
        assert_eq!(running["coreIdentity"], "0.1.0+core.1");
        assert_eq!(running["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            running["protocolVersion"],
            vanora_core::protocol::PROTOCOL_VERSION
        );
        let encoded = serde_json::to_string(&running).unwrap();
        assert!(!encoded.contains(token), "status JSON leaked token");
        drop(listener);
    }
    #[cfg(unix)]
    #[test]
    fn publish_advertises_a_private_local_unix_endpoint_without_leaking_it_in_logs() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let run_dir = directory.path().join("run");
        let path = run_dir.join("daemon.json");
        let guard = DaemonEndpointFile::publish(
            &path,
            "http://127.0.0.1:1".to_owned(),
            "owner-token-with-at-least-32-visible-ascii-chars",
            Vec::new(),
        )
        .expect("publish endpoint");

        let discovery = crate::runtime::daemon::read_daemon_discovery(&path)
            .expect("read discovery")
            .expect("discovery present");
        assert_eq!(discovery.endpoint.url, "http://127.0.0.1:1");
        assert_eq!(discovery.local_endpoints.len(), 1);
        let socket = discovery.local_endpoints[0].path().to_path_buf();
        assert_eq!(discovery.local_endpoints[0].kind(), "unix");
        assert!(socket.exists(), "local socket is bound before publication");
        assert_eq!(
            std::fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["url"], "http://127.0.0.1:1");
        assert_eq!(stored["localEndpoints"][0]["kind"], "unix");
        assert_eq!(
            stored["localEndpoints"][0]["path"],
            socket.to_string_lossy().as_ref()
        );
        assert!(
            !stored["localEndpoints"][0]
                .to_string()
                .contains("owner-token-with-at-least-32-visible-ascii-chars"),
            "local endpoint metadata must not contain the owner token"
        );

        // The older endpoint reader keeps working with the new document.
        let old_reader = crate::runtime::daemon::read_daemon_endpoint(&path)
            .unwrap()
            .unwrap();
        assert_eq!(old_reader.url, "http://127.0.0.1:1");

        drop(guard);
        assert!(!path.exists(), "discovery file removed on drop");
        assert!(!socket.exists(), "local socket removed on drop");
    }

    /// A Core on Windows names its socket and the pipe for Vanora Desktop in
    /// separate fields, and is found through the socket: the published URL
    /// here answers nobody.
    #[cfg(windows)]
    #[test]
    fn windows_publish_names_the_socket_that_proves_the_core_runs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run").join("daemon.json");
        let guard = DaemonEndpointFile::publish(
            &path,
            "https://127.0.0.1:1".to_owned(),
            "owner-token-with-at-least-32-visible-ascii-chars",
            Vec::new(),
        )
        .expect("publish endpoint");
        let discovery = live_daemon_discovery(&path)
            .unwrap()
            .expect("the Core is found without its URL");
        let socket = discovery.endpoint.local_socket.expect("local socket");
        assert!(socket.exists());
        let kinds = discovery.local_endpoints.iter().map(LocalEndpoint::kind);
        assert_eq!(kinds.collect::<Vec<_>>(), ["windowsPipe"]);
        drop(guard);
        assert!(!path.exists(), "discovery file removed on drop");
        assert!(!socket.exists(), "local socket removed on drop");
    }

    #[cfg(unix)]
    #[test]
    fn publish_keeps_the_loopback_url_when_local_ipc_is_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let endpoint_path = crate::server::ipc::local_endpoint_path_for_daemon_file(&path).unwrap();
        let target = directory.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &endpoint_path).unwrap();

        let guard = DaemonEndpointFile::publish(
            &path,
            "http://127.0.0.1:1".to_owned(),
            "owner-token-with-at-least-32-visible-ascii-chars",
            Vec::new(),
        )
        .expect("publish endpoint despite local IPC failure");

        let discovery = crate::runtime::daemon::read_daemon_discovery(&path)
            .unwrap()
            .unwrap();
        assert_eq!(discovery.endpoint.url, "http://127.0.0.1:1");
        assert!(discovery.local_endpoints.is_empty());
        assert!(
            std::fs::symlink_metadata(&endpoint_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a symlinked endpoint is never removed"
        );
        drop(guard);
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_file(&endpoint_path).unwrap();
    }

    #[tokio::test]
    async fn lifecycle_lock_serializes_concurrent_starters() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let lock_path = directory.path().join("daemon.json.lock");

        let first = lock_daemon_lifecycle(&path).await.unwrap();
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .expect("open the lifecycle lock file");
        assert!(
            matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "the first starter must hold the lifecycle lock"
        );

        let (attempting_tx, attempting_rx) = tokio::sync::oneshot::channel();
        let (acquired_tx, mut acquired_rx) = tokio::sync::oneshot::channel();
        let second_path = path.clone();
        let second = tokio::spawn(async move {
            attempting_tx.send(()).expect("report lock attempt");
            let guard = lock_daemon_lifecycle(&second_path).await?;
            acquired_tx.send(()).expect("report lock acquisition");
            Ok::<_, anyhow::Error>(guard)
        });

        attempting_rx
            .await
            .expect("the second starter attempts the lock");
        assert!(
            acquired_rx.try_recv().is_err(),
            "the second starter acquired the lifecycle lock while the first held it"
        );

        drop(first);
        acquired_rx
            .await
            .expect("the second starter proceeds after the first releases");
        let second = second
            .await
            .expect("the second starter task completes")
            .expect("the second starter acquires the lifecycle lock");
        assert!(
            matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "the second starter must hold the lifecycle lock"
        );

        drop(second);
        assert!(
            probe.try_lock().is_ok(),
            "the lifecycle lock is released when its holder drops"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_cleanup_removes_a_stale_socket_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let endpoint_path = crate::server::ipc::local_endpoint_path_for_daemon_file(&path).unwrap();
        let run_dir = endpoint_path.parent().unwrap();
        std::fs::create_dir_all(run_dir).unwrap();
        std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let stale = std::os::unix::net::UnixListener::bind(&endpoint_path).unwrap();
        drop(stale);
        assert!(endpoint_path.exists());

        cleanup_stale_local_endpoint(&path).await;
        assert!(
            !endpoint_path.exists(),
            "stale endpoint is removed by lifecycle cleanup"
        );

        // A live endpoint is reported, not removed.
        let live = std::os::unix::net::UnixListener::bind(&endpoint_path).unwrap();
        cleanup_stale_local_endpoint(&path).await;
        assert!(
            endpoint_path.exists(),
            "a live endpoint must not be removed"
        );
        drop(live);
    }
}
