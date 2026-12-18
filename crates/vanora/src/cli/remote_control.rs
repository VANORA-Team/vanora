//! Lifecycle commands for a Vanora Core reachable from remote frontends.

use std::{
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    net::{IpAddr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::client::{
    RemoteServerClient,
    devices::RemoteSwitches,
    relay::{RelayInviteOptions, RelayPairingDecision, RelaySettings},
    validate_pairing_name,
};
use crate::protocol::lan::{INVITE_TTL_SECONDS, is_direct_ip, is_lan_ip};
use crate::remote::devices::pair_device;
use crate::remote::{PairingInvite, RemoteOptions};
use crate::runtime::daemon::{DaemonEndpoint, daemon_file_path};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use crossterm::{
    queue,
    style::{Color, ResetColor, SetBackgroundColor, SetForegroundColor},
    terminal,
};
use url::{Host, Url};

use super::daemon::{daemon_status, live_daemon_endpoint, start_daemon};

#[derive(Debug, Parser)]
#[command(
    bin_name = "vanora remote-control",
    about = "Manage Remote access to this computer"
)]
pub(super) struct RemoteControlArgs {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Enable LAN access and start the background Core if needed.
    #[command(visible_alias = "enable")]
    Start(Box<StartArgs>),
    /// Show the Remote and Relay switches, Core URL and process ID.
    Status,
    /// Print a one-time invitation to this Core.
    Pair {
        /// Enable Remote and Relay before issuing the invitation.
        #[arg(long)]
        relay: bool,
        /// Host name shown to the paired device. Defaults to the system hostname.
        #[arg(long)]
        name: Option<String>,
    },
    /// Read a pairing code or scanned link from stdin and save the host for --host.
    PairWith {
        /// Name that the host will see while approving this device.
        #[arg(long)]
        name: Option<String>,
    },
    /// List paired devices.
    Devices,
    /// Show a Relay device waiting for approval.
    Pending,
    /// Approve the specified pending Relay device.
    Approve { request: String },
    /// Decline the specified pending Relay device.
    Decline { request: String },
    /// Read the local Core's delegated task records.
    Tasks { id: Option<String> },
    /// Remove a device and invalidate its credential.
    Revoke { device: String },
    /// Disable Remote without stopping the Core or its tasks. Use `vanora daemon stop` to exit.
    #[command(visible_alias = "disable")]
    Stop,
}

#[derive(Clone, Debug, Default, Args)]
struct StartArgs {
    /// Use managed pairing with automatic TLS on all active LAN interfaces by default.
    #[arg(long, conflicts_with_all = ["tls_cert", "tls_key", "url"])]
    lan: bool,
    /// Also allow access through the configured Relay.
    #[arg(long, conflicts_with_all = ["tls_cert", "tls_key", "url"])]
    relay: bool,
    /// Bind address. An explicit loopback address alone runs a local HTTP Core.
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// PEM certificate chain for the listener.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key for the listener.
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// URL published for remote peers, including the certificate hostname or proxy prefix.
    #[arg(long)]
    url: Option<String>,
    /// Host workspace. Defaults to the current folder.
    #[arg(long)]
    tool_dir: Option<PathBuf>,
    /// Provider for new host sessions.
    #[arg(long)]
    provider: Option<String>,
    /// Model for new host sessions.
    #[arg(long)]
    model: Option<String>,
    /// Set the host approval policy for new sessions.
    #[arg(long, value_name = "POLICY")]
    approval_policy: Option<crate::runtime::permissions::ApprovalPolicy>,
}

impl StartArgs {
    fn managed(&self) -> bool {
        self.lan
            || self.relay
            || (self.tls_cert.is_none()
                && self.url.is_none()
                && self
                    .listen
                    .is_none_or(|address| !address.ip().is_loopback()))
    }
}

pub(super) async fn run(args: RemoteControlArgs) -> Result<ExitCode> {
    if matches!(
        args.command,
        Command::Start(_) | Command::Pair { .. } | Command::PairWith { .. } | Command::Tasks { .. }
    ) {
        crate::runtime::storage::migration::migrate_if_needed(&super::user_config_dir()?)?;
    }
    let path = daemon_file_path()?;
    match args.command {
        Command::Start(args) => {
            if args.managed() {
                let switches = RemoteSwitches {
                    enabled: true,
                    relay: args.relay,
                };
                configure_remote(&path, switches, *args, Restart::Cli).await?;
            } else {
                start(&path, *args, None).await?;
            }
            daemon_status(&path)
        }
        Command::Status => {
            let switches = RemoteSwitches::load()?;
            println!("remote: {}", switches.enabled);
            println!("relay: {}", switches.enabled && switches.relay);
            daemon_status(&path)
        }
        Command::Stop => {
            set_remote_switches(RemoteSwitches::default(), None, Restart::Cli).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Pair { relay, name } => {
            let invite = create_invitation(&path, None, name, relay).await?;
            print_invitation(&invite)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::PairWith { name } => {
            let mut code = String::new();
            if io::stdin().is_terminal() {
                eprintln!("Enter the pairing code or scanned link:");
            }
            io::stdin().read_line(&mut code)?;
            let device =
                name.unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned());
            let host = pair_device(code.trim(), device).await?;
            println!("{}", host.name);
            Ok(ExitCode::SUCCESS)
        }
        Command::Devices => {
            let (_, _, peer) = pairing_admin(&path)?;
            for device in peer.list_lan_devices().await? {
                println!("{}  {}", device.id, device.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Pending => {
            let (_, _, peer) = pairing_admin(&path)?;
            if let Some(device) = peer.pending_relay_pairing(None).await? {
                println!("{}  {}  {}", device.id, device.name, device.fingerprint);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Approve { ref request } | Command::Decline { ref request } => {
            let (_, _, peer) = pairing_admin(&path)?;
            peer.decide_relay_pairing(&RelayPairingDecision {
                id: request.clone(),
                approve: matches!(args.command, Command::Approve { .. }),
            })
            .await
            .context("respond to the pending Relay device")?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Tasks { id } => {
            let records =
                crate::server::read_local_host_tasks(&super::user_config_dir()?, id.as_deref())?;
            if let Some(id) = id {
                let task = records
                    .first()
                    .with_context(|| format!("Host task {id} not found"))?;
                println!("{}", serde_json::to_string_pretty(task)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&records)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Revoke { device } => {
            let (_, _, peer) = pairing_admin(&path)?;
            peer.revoke_lan_device(&device).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(feature = "tui")]
pub(super) fn tui_callbacks() -> crate::tui::RemoteCallbacks {
    crate::tui::RemoteCallbacks {
        im: |apply, tool_dir| Box::pin(im_control(apply, tool_dir)),
        im_test: |service, text| Box::pin(im_test(service, text)),
        start: |_, tool_dir| {
            Box::pin(
                async move { create_invitation(&daemon_file_path()?, tool_dir, None, false).await },
            )
        },
        restore: |tool_dir| Box::pin(restore_if_enabled(tool_dir)),
        set_switches: |switches, tool_dir, prompt| {
            Box::pin(set_remote_switches(
                switches,
                tool_dir,
                Restart::Tui(prompt),
            ))
        },
        pairing_admin: local_pairing_admin,
        owner: local_owner_client,
    }
}

async fn restore_if_enabled(tool_dir: Option<PathBuf>) -> Result<()> {
    let switches = RemoteSwitches::load()?;
    if !switches.enabled {
        return Ok(());
    }
    let path = daemon_file_path()?;
    let running = live_daemon_endpoint(&path)?.is_some();
    let options = RemoteOptions::load()?;
    let args = StartArgs {
        tool_dir,
        relay: switches.relay,
        ..StartArgs::default()
    };
    if running {
        restart_outdated_core(&path, args).await?;
    } else {
        ensure_managed_core(&path, &args, &options).await?;
    }
    if switches.relay {
        match RelaySettings::from_configured_url(options.relay_url.as_deref()) {
            Ok(settings)
                if !settings.uses_vanora_account() && RemoteSwitches::load()? == switches =>
            {
                let (endpoint, _, client) = pairing_admin(&path)?;
                let name = pairing_name(options.hostname, &endpoint.url)?;
                if let Err(error) = client
                    .set_remote_switches(switches, name, Some(settings))
                    .await
                {
                    if client.legacy_remote_settings(&error).await {
                        anyhow::bail!(
                            "Open /remote to restart the outdated local Core and restore Relay."
                        );
                    }
                    return Err(error).context("update Remote access on the local Core");
                }
            }
            Err(error) if !running => {
                eprintln!("vanora: LAN is enabled, but Relay could not be restored: {error:#}");
            }
            _ => {}
        }
    }
    Ok(())
}

enum Restart {
    Cli,
    #[cfg(feature = "tui")]
    Tui(crate::tui::CoreRestartPrompt),
}

impl Restart {
    async fn confirm(self, client: &RemoteServerClient) -> Result<bool> {
        let active_tasks = client.host_tasks(None).await.ok().map(|tasks| {
            tasks
                .iter()
                .filter(|task| !task.status.is_terminal())
                .count()
        });
        #[cfg(feature = "tui")]
        if let Self::Tui(prompt) = self {
            return Ok(prompt.confirm(active_tasks).await);
        }
        ensure!(
            io::stdin().is_terminal() && io::stderr().is_terminal(),
            "The local Core is too old to change Remote settings. After active tasks finish, run `vanora daemon stop` and retry."
        );
        eprintln!("This Core is too old to change Remote settings.");
        if let Some(count) = active_tasks.filter(|count| *count > 0) {
            eprintln!("Unfinished Host tasks: {count}");
        }
        eprintln!("Restarting disconnects clients and cancels active runs.");
        eprint!("Restart the local Core and retry? [y/N]: ");
        io::stderr().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        ensure!(
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "Core restart cancelled"
        );
        Ok(true)
    }
}

async fn set_remote_switches(
    switches: RemoteSwitches,
    tool_dir: Option<PathBuf>,
    restart: Restart,
) -> Result<()> {
    let args = StartArgs {
        tool_dir,
        relay: switches.relay,
        ..StartArgs::default()
    };
    configure_remote(&daemon_file_path()?, switches, args, restart).await
}

async fn configure_remote(
    path: &Path,
    switches: RemoteSwitches,
    mut args: StartArgs,
    restart: Restart,
) -> Result<()> {
    let (endpoint, client, name, settings) = if switches.enabled {
        let options = RemoteOptions::load()?;
        let settings = switches
            .relay
            .then(|| RelaySettings::from_configured_url(options.relay_url.as_deref()))
            .transpose()?;
        if let Some(name) = options.hostname.as_deref() {
            validate_pairing_name(name)?;
        }
        ensure_managed_core(path, &args, &options).await?;
        let (endpoint, _, client) = pairing_admin(path)?;
        let name = pairing_name(options.hostname, &endpoint.url)?;
        (endpoint, client, name, settings)
    } else {
        let Some(endpoint) = live_daemon_endpoint(path)? else {
            return switches.save();
        };
        let Some(certificate) = managed_certificate(path, &endpoint)? else {
            switches.save()?;
            eprintln!("The unmanaged Core is still running. Use `vanora daemon stop` to exit.");
            return Ok(());
        };
        let name = default_pair_name(host_ip(&Url::parse(&endpoint.url)?)?);
        let client = managed_client(&endpoint, &certificate)?;
        (endpoint, client, name, None)
    };
    let Err(error) = client
        .set_remote_switches(switches, name.clone(), settings.clone())
        .await
    else {
        return Ok(());
    };
    if !client.legacy_remote_settings(&error).await {
        return Err(error).context("update Remote access on the local Core");
    }
    let saved = RemoteSwitches::load()?;
    if !restart.confirm(&client).await? {
        return Ok(());
    }
    ensure!(
        RemoteSwitches::load()? == saved,
        "Remote settings changed. Review them and try again."
    );
    drop(client);
    args.lan = true;
    start(path, args, Some(&endpoint))
        .await
        .context("restart the local Core")?;
    // The replacement has a new owner credential. Only retry this update once.
    let (_, _, client) = pairing_admin(path)?;
    client
        .set_remote_switches(switches, name, settings)
        .await
        .context("update Remote access after restarting the local Core")
}

async fn ensure_managed_core(path: &Path, args: &StartArgs, options: &RemoteOptions) -> Result<()> {
    let mut args = args.clone();
    if args.listen.is_none() {
        args.listen = options.listen_address()?;
    }
    if let Some(endpoint) = live_daemon_endpoint(path)? {
        if let Some(address) = args.listen {
            let actual = Url::parse(&endpoint.url)?;
            ensure!(
                endpoint.additional_lan_addresses.is_empty()
                    && host_ip(&actual)? == address.ip()
                    && (address.port() == 0
                        || actual.port_or_known_default() == Some(address.port())),
                "Core is already listening at {}{}. After active tasks finish, use `vanora daemon stop` before changing the listen address",
                endpoint.url,
                if endpoint.additional_lan_addresses.is_empty() {
                    ""
                } else {
                    " and other LAN addresses"
                }
            );
        }
        return restart_outdated_core(path, args).await;
    }
    args.lan = true;
    start(path, args, None).await
}

async fn restart_outdated_core(path: &Path, mut args: StartArgs) -> Result<()> {
    let Ok((endpoint, _, client)) = pairing_admin(path) else {
        return Ok(());
    };
    // On Linux /proc keeps pointing to the actual binary even after an upgrade.
    // Elsewhere the discovery file records when the daemon published its endpoint.
    #[cfg(target_os = "linux")]
    let running = fs::metadata(format!("/proc/{}/exe", endpoint.pid));
    #[cfg(not(target_os = "linux"))]
    let running = fs::metadata(path);
    let Ok(started) = running.and_then(|file| file.modified()) else {
        return Ok(());
    };
    if fs::metadata(std::env::current_exe()?)?.modified()? <= started
        || !client.access().await.is_ok_and(|access| access.is_owner())
    {
        return Ok(());
    }
    ensure!(
        client
            .host_tasks(None)
            .await?
            .iter()
            .all(|task| task.status.is_terminal()),
        "Finish active Host tasks before restarting the outdated Core."
    );
    if let Ok(workspace) = client.host_workspace(None).await {
        args.tool_dir = Some(workspace.path.into());
    }
    drop(client);
    args.lan = true;
    start(path, args, Some(&endpoint))
        .await
        .context("restart outdated Core")
}

async fn create_invitation(
    path: &Path,
    tool_dir: Option<PathBuf>,
    name: Option<String>,
    enable_relay: bool,
) -> Result<PairingInvite> {
    let mut switches = RemoteSwitches::load()?;
    ensure!(
        switches.enabled || enable_relay,
        "Remote is off. Enable it with `vanora remote-control start` or /remote."
    );
    let options = RemoteOptions::load()?;
    let settings = if enable_relay {
        let settings = RelaySettings::from_configured_url(options.relay_url.as_deref())?;
        if settings.uses_vanora_account() {
            crate::runtime::resolve_vanora_relay_token().await?;
        }
        Some(settings)
    } else if switches.relay {
        match RelaySettings::from_configured_url(options.relay_url.as_deref()) {
            Ok(settings) => Some(settings),
            Err(error) => {
                eprintln!("Relay is unavailable, creating a LAN invitation. {error:#}");
                None
            }
        }
    } else {
        None
    };
    if enable_relay && (!switches.enabled || !switches.relay) {
        switches.enabled = true;
        switches.relay = true;
        set_remote_switches(switches, tool_dir, Restart::Cli).await?;
    } else {
        restore_if_enabled(tool_dir).await?;
    }
    let (endpoint, certificate, client) = pairing_admin(path)?;
    let name = pairing_name(name.or(options.hostname), &endpoint.url)?;
    if let Some(settings) = settings {
        let result = client
            .create_relay_invitation(&RelayInviteOptions {
                settings,
                name: name.clone(),
                certificate: certificate.clone(),
                auto_approve_same_account: options.relay_auto_approve_same_account,
            })
            .await;
        match result {
            Ok(invitation) => {
                return Ok(PairingInvite::Relay {
                    invitation,
                    admin: client,
                });
            }
            Err(error) if enable_relay => {
                return Err(error).context("register Core with the configured Relay");
            }
            Err(error) => eprintln!("Relay is unavailable, creating a LAN invitation. {error:#}"),
        }
    }
    client
        .create_lan_pairing_invitation_on(
            name,
            endpoint.url,
            certificate,
            &endpoint.additional_lan_addresses,
        )
        .await
        .map(PairingInvite::Lan)
}

async fn start(path: &Path, mut args: StartArgs, replace: Option<&DaemonEndpoint>) -> Result<()> {
    let (listen, additional_ips) = if let Some(endpoint) = replace {
        // An upgrade must not expose a previously restricted Core on new interfaces.
        let url = Url::parse(&endpoint.url)?;
        let port = url.port_or_known_default().context("missing Core port")?;
        (
            SocketAddr::new(host_ip(&url)?, port),
            endpoint
                .additional_lan_addresses
                .iter()
                .map(SocketAddr::ip)
                .collect(),
        )
    } else {
        match args.listen {
            Some(listen) => (listen, Vec::new()),
            None if args.lan => match default_lan_listeners() {
                Err(_) if args.relay => (SocketAddr::from(([127, 0, 0, 1], 0)), Vec::new()),
                result => result?,
            },
            None => (SocketAddr::from(([127, 0, 0, 1], 7717)), Vec::new()),
        }
    };
    if args.lan {
        ensure!(
            is_direct_ip(listen.ip())
                || ((args.relay || replace.is_some())
                    && listen.ip() == IpAddr::from([127, 0, 0, 1])),
            "LAN hosting needs a private IP address in --listen"
        );
        let identity = lan_identity(path, listen.ip())?;
        args.tls_cert = Some(identity.clone());
        args.tls_key = Some(identity);
    }
    ensure!(
        listen.port() != 0 || args.url.is_none(),
        "--url requires a fixed --listen port"
    );
    ensure!(
        listen.ip().is_loopback() || args.tls_cert.is_some(),
        "non-loopback listeners require --tls-cert and --tls-key"
    );
    ensure!(
        !listen.ip().is_unspecified() || args.url.is_some(),
        "a wildcard listener requires --url for peer connections"
    );
    let scheme = if args.tls_cert.is_some() {
        "https"
    } else {
        "http"
    };
    let url = args.url.map(|raw| advertised_url(&raw)).transpose()?;
    let expected = url
        .clone()
        .unwrap_or_else(|| format!("{scheme}://{listen}"));
    let mut forwarded = vec![OsString::from("--listen"), listen.to_string().into()];
    if args.lan {
        forwarded.push("--lan-pairing".into());
        for ip in additional_ips {
            forwarded.extend([OsString::from("--lan-listen"), ip.to_string().into()]);
        }
    }
    for (flag, value) in [
        ("--tls-cert", args.tls_cert.map(PathBuf::into_os_string)),
        ("--tls-key", args.tls_key.map(PathBuf::into_os_string)),
        ("--daemon-url", url.map(OsString::from)),
        ("--tool-dir", args.tool_dir.map(PathBuf::into_os_string)),
        ("--provider", args.provider.map(OsString::from)),
        ("--model", args.model.map(OsString::from)),
        (
            "--approval-policy",
            args.approval_policy
                .map(|policy| OsString::from(policy.to_string())),
        ),
    ] {
        if let Some(value) = value {
            forwarded.extend([flag.into(), value]);
        }
    }
    start_daemon(path, &forwarded, Some(&expected), replace).await
}

fn pairing_name(name: Option<String>, url: &str) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => Ok(default_pair_name(host_ip(&Url::parse(url)?)?)),
    }
}

fn print_invitation(pairing: &PairingInvite) -> Result<()> {
    let mut output = io::stdout().lock();
    if !output.is_terminal() {
        match pairing {
            PairingInvite::Lan(pairing) => writeln!(output, "{}", pairing.invitation.encode()?)?,
            PairingInvite::Relay { invitation, .. } => writeln!(output, "{}", invitation.code)?,
        }
        return Ok(output.flush()?);
    }
    let (code, qr_text) = match pairing {
        PairingInvite::Lan(pairing) => (pairing.pairing_code.to_string(), pairing.qr_text()?),
        PairingInvite::Relay { invitation, .. } => {
            (invitation.code.clone(), invitation.code.clone())
        }
    };
    // The shared core owns the QR renderer so the pair command works headless.
    let columns = terminal::size().map_or(80, |(columns, _)| usize::from(columns));
    let qr = crate::remote::PairingQr::new(&qr_text).and_then(|qr| qr.rows(columns));
    eprintln!(
        "Open /remote on the other device. The pairing code expires in {} minutes.",
        INVITE_TTL_SECONDS / 60
    );
    writeln!(output, "Pairing code {code}")?;
    if let Some(rows) = qr {
        writeln!(output)?;
        for row in rows {
            queue!(
                output,
                SetForegroundColor(Color::Black),
                SetBackgroundColor(Color::White)
            )?;
            write!(output, "{row}")?;
            queue!(output, ResetColor)?;
            writeln!(output)?;
        }
    }
    Ok(output.flush()?)
}

fn default_pair_name(ip: IpAddr) -> String {
    let hostname = gethostname::gethostname();
    let short_name = hostname
        .to_string_lossy()
        .split('.')
        .next()
        .unwrap_or_default()
        .chars()
        .take(48)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>();
    let name = short_name.trim_matches('-');
    if name.eq_ignore_ascii_case("local") || !name.bytes().any(|byte| byte.is_ascii_alphanumeric())
    {
        format!("lan-{}", ip.to_string().replace([':', '.'], "-"))
    } else {
        name.to_owned()
    }
}

fn preferred_lan_ip() -> Option<IpAddr> {
    // A UDP connect selects the route without sending any datagram.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn default_lan_listeners() -> Result<(SocketAddr, Vec<IpAddr>)> {
    let interfaces = if_addrs::get_if_addrs().context("list host interfaces")?;
    lan_listeners(
        interfaces
            .iter()
            .filter(|item| item.is_oper_up())
            .map(|item| item.ip()),
        preferred_lan_ip(),
    )
}

fn lan_listeners(
    interfaces: impl Iterator<Item = IpAddr>,
    preferred: Option<IpAddr>,
) -> Result<(SocketAddr, Vec<IpAddr>)> {
    let mut addresses = interfaces.filter(|ip| is_lan_ip(*ip)).collect::<Vec<_>>();
    let primary = addresses
        .iter()
        .copied()
        .min_by_key(|ip| {
            let link_local = matches!(ip, IpAddr::V4(ip) if ip.is_link_local());
            (Some(*ip) != preferred, link_local, ip.is_ipv6())
        })
        .context("no active private address was found for LAN pairing")?;
    addresses.retain(|ip| *ip != primary);
    addresses.sort_unstable();
    addresses.dedup();
    Ok((SocketAddr::new(primary, 7717), addresses))
}

fn host_ip(url: &Url) -> Result<IpAddr> {
    match url.host() {
        Some(Host::Ipv4(ip)) => Ok(ip.into()),
        Some(Host::Ipv6(ip)) => Ok(ip.into()),
        _ => anyhow::bail!("LAN pairing needs a private IP address"),
    }
}

fn default_data_dir(daemon_file: &Path) -> Option<PathBuf> {
    let directory = crate::runtime::resolve_agent_dir().ok()?;
    (crate::runtime::daemon::default_daemon_path(&directory) == daemon_file).then_some(directory)
}

fn identity_path(daemon_file: &Path) -> PathBuf {
    if let Some(directory) = default_data_dir(daemon_file) {
        return directory.join("identity/lan.pem");
    }
    let mut path = daemon_file.as_os_str().to_owned();
    path.push(".lan.pem");
    PathBuf::from(path)
}

fn legacy_identity_path(daemon_file: &Path, ip: IpAddr) -> PathBuf {
    if let Some(directory) = default_data_dir(daemon_file) {
        return crate::runtime::daemon::lan_identity_path(&directory, ip);
    }
    let mut path = daemon_file.as_os_str().to_owned();
    path.push(format!(".lan-{}.pem", ip.to_string().replace(':', "_")));
    PathBuf::from(path)
}

fn previous_identity(parent: &Path, daemon_file: &Path, ip: IpAddr) -> Result<Option<PathBuf>> {
    let current = legacy_identity_path(daemon_file, ip);
    if current.is_file() {
        return Ok(Some(current));
    }
    let Some(filename) = daemon_file.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let prefix = if default_data_dir(daemon_file).is_some() {
        let legacy = parent.join("legacy-lan.pem");
        if legacy.is_file() {
            return Ok(Some(legacy));
        }
        "lan-".to_owned()
    } else {
        format!("{filename}.lan-")
    };
    let mut candidates = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(address) = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.strip_suffix(".pem"))
            .and_then(|name| name.replace('_', ":").parse::<IpAddr>().ok())
        else {
            continue;
        };
        if (is_direct_ip(address) || address.is_loopback()) && entry.file_type()?.is_file() {
            candidates.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    Ok(candidates.into_iter().max().map(|(_, path)| path))
}

fn lan_identity(daemon_file: &Path, ip: IpAddr) -> Result<PathBuf> {
    let path = identity_path(daemon_file);
    if !path.try_exists()? {
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        if let Some(previous) = previous_identity(parent, daemon_file, ip)? {
            let pem = fs::read_to_string(previous)?;
            pairing_certificate(&pem)?;
            file.write_all(pem.as_bytes())?;
        } else {
            let mut names = vec![ip.to_string()];
            if ip != IpAddr::from([127, 0, 0, 1]) {
                names.push("127.0.0.1".to_owned());
            }
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(names)?;
            file.write_all(cert.pem().as_bytes())?;
            file.write_all(signing_key.serialize_pem().as_bytes())?;
        }
        file.as_file().sync_all()?;
        if let Err(error) = file.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
    }
    Ok(path)
}

#[cfg(feature = "tui")]
pub(super) fn local_pairing_admin() -> Result<RemoteServerClient> {
    pairing_admin(&daemon_file_path()?).map(|(_, _, client)| client)
}

fn pairing_admin(path: &Path) -> Result<(DaemonEndpoint, String, RemoteServerClient)> {
    let endpoint =
        live_daemon_endpoint(path)?.context("start the host with `vanora remote-control start`")?;
    let certificate = managed_certificate(path, &endpoint)?.context(
        "The current Core does not support managed Remote. Use `vanora daemon stop` when ready to stop its tasks, then `vanora remote-control start`.",
    )?;
    let client = managed_client(&endpoint, &certificate)?;
    Ok((endpoint, certificate, client))
}

fn managed_certificate(path: &Path, endpoint: &DaemonEndpoint) -> Result<Option<String>> {
    let url = Url::parse(&endpoint.url)?;
    let Ok(ip) = host_ip(&url) else {
        return Ok(None);
    };
    if url.scheme() != "https" || url.path() != "/" || !(is_direct_ip(ip) || ip.is_loopback()) {
        return Ok(None);
    }
    for candidate in [identity_path(path), legacy_identity_path(path, ip)] {
        if candidate.try_exists()? {
            return pairing_certificate(&fs::read_to_string(candidate)?).map(Some);
        }
    }
    Ok(None)
}

fn managed_client(endpoint: &DaemonEndpoint, certificate: &str) -> Result<RemoteServerClient> {
    RemoteServerClient::with_core_pairing_certificate(
        &endpoint.url,
        endpoint.token.as_str(),
        certificate,
    )
}

fn pairing_certificate(pem: &str) -> Result<String> {
    let begin = "-----BEGIN CERTIFICATE-----";
    let end = "-----END CERTIFICATE-----";
    let (body, _) = pem
        .split_once(begin)
        .and_then(|(_, rest)| rest.split_once(end))
        .context("invalid LAN identity file")?;
    ensure!(!body.contains("-----"), "invalid LAN identity file");
    Ok(format!("{begin}{body}{end}\n"))
}

/// A status refresh never starts a process. Applying a change can start the
/// same user daemon as `--daemon`, without switching on Remote access.
#[cfg(feature = "tui")]
async fn im_control(
    apply: bool,
    tool_dir: Option<PathBuf>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let path = daemon_file_path()?;
    if live_daemon_endpoint(&path)?.is_none() {
        if !apply
            || !crate::im::setup::inspect(&crate::im::ImConfig::default_path())
                .channels
                .iter()
                .any(|entry| entry.managed && entry.enabled)
        {
            return Ok(Default::default());
        }
        let mut args = vec![OsString::from("--listen"), "127.0.0.1:0".into()];
        if let Some(dir) = tool_dir {
            args.extend([OsString::from("--tool-dir"), dir.into_os_string()]);
        }
        start_daemon(&path, &args, None, None).await?;
    }
    local_owner_client()?.im_accounts(apply).await
}

#[cfg(feature = "tui")]
async fn im_test(service: String, text: String) -> Result<serde_json::Value> {
    local_owner_client()?.im_test(&service, &text).await
}

#[cfg(feature = "tui")]
pub(crate) fn local_owner_client() -> Result<RemoteServerClient> {
    let path = daemon_file_path()?;
    let endpoint =
        live_daemon_endpoint(&path)?.context("start the local Core with `vanora daemon start`")?;
    if let Some(certificate) = managed_certificate(&path, &endpoint)? {
        return managed_client(&endpoint, &certificate);
    }
    RemoteServerClient::new(&endpoint.url, endpoint.token)
}

pub(super) fn advertised_url(raw: &str) -> Result<String> {
    let url = Url::parse(raw).context("parse the host URL")?;
    let host = url.host().context("the host URL requires a hostname")?;
    let loopback = match host {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(domain) => domain == "localhost",
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "the host URL must use HTTPS (HTTP is accepted on loopback)"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "the host URL must not contain credentials, a query, or a fragment"
    );
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        client::verify_server_name,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
        server::ParsedCertificate,
    };

    fn start_args(arguments: &[&str]) -> Box<StartArgs> {
        let command = RemoteControlArgs::try_parse_from(
            std::iter::once("remote-control").chain(arguments.iter().copied()),
        )
        .unwrap()
        .command;
        let Command::Start(args) = command else {
            panic!("expected the start command");
        };
        args
    }

    #[test]
    fn remote_defaults_to_lan_and_relay_is_opt_in() {
        for command in ["start", "enable"] {
            let args = start_args(&[command]);
            assert!(args.managed());
            assert!(!args.relay);
            let args = start_args(&[command, "--relay"]);
            assert!(args.managed());
            assert!(args.relay);
        }
        for command in ["stop", "disable"] {
            let args = RemoteControlArgs::try_parse_from(["remote-control", command]).unwrap();
            assert!(matches!(args.command, Command::Stop));
        }
    }

    #[test]
    fn all_lan_addresses_are_used_even_when_a_tunnel_owns_the_default_route() -> Result<()> {
        let wifi = IpAddr::from([192, 168, 1, 20]);
        let ethernet = IpAddr::from([10, 1, 2, 3]);
        let tunnel = IpAddr::from([198, 18, 0, 1]);
        let local = IpAddr::from([169, 254, 1, 2]);
        let ula = "fd00::1234".parse()?;
        let excluded = [
            tunnel,
            IpAddr::from([127, 0, 0, 1]),
            IpAddr::from([100, 64, 1, 2]),
            "2001:db8::1".parse()?,
        ];
        let addresses = [local, ula, wifi, ethernet, wifi]
            .into_iter()
            .chain(excluded);
        let (primary, extra) = lan_listeners(addresses.clone(), Some(tunnel))?;
        assert_eq!(primary, SocketAddr::new(wifi, 7717));
        assert_eq!(extra, [ethernet, local, ula]);
        let (primary, extra) = lan_listeners(addresses, Some(ethernet))?;
        assert_eq!(primary, SocketAddr::new(ethernet, 7717));
        assert_eq!(extra, [local, wifi, ula]);
        assert!(lan_listeners(excluded.into_iter(), Some(wifi)).is_err());
        Ok(())
    }

    #[test]
    fn explicit_local_http_and_custom_tls_keep_their_own_listeners() {
        assert!(!start_args(&["start", "--listen", "127.0.0.1:0"]).managed());
        assert!(start_args(&["start", "--listen", "192.168.0.1:0"]).managed());
        let args = start_args(&[
            "start",
            "--listen",
            "0.0.0.0:7717",
            "--tls-cert",
            "chain.pem",
            "--tls-key",
            "key.pem",
            "--url",
            "https://example.org",
        ]);
        assert!(!args.managed());
    }

    #[test]
    fn managed_identity_survives_address_changes_and_covers_loopback() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let daemon = directory.path().join("daemon.json");
        let first_ip = IpAddr::from([192, 168, 1, 10]);
        let path = lan_identity(&daemon, first_ip)?;
        let pem = fs::read_to_string(&path)?;
        let public = pairing_certificate(&pem)?;
        assert!(!public.contains("PRIVATE KEY"));
        let leaf = CertificateDer::from_pem_slice(public.as_bytes())?;
        let parsed = ParsedCertificate::try_from(&leaf)?;
        for ip in [first_ip, IpAddr::from([127, 0, 0, 1])] {
            verify_server_name(&parsed, &ServerName::from(ip))?;
        }
        let next = lan_identity(&daemon, IpAddr::from([10, 0, 0, 9]))?;
        assert_eq!(path, next);
        assert!(fs::read_to_string(next)? == pem);
        Ok(())
    }

    #[test]
    fn an_old_address_identity_is_reused_after_moving_networks() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let daemon = directory.path().join("daemon.json");
        let old_ip = IpAddr::from([192, 168, 1, 10]);
        let old_path = legacy_identity_path(&daemon, old_ip);
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![old_ip.to_string()])?;
        let old_pem = cert.pem() + &signing_key.serialize_pem();
        fs::write(&old_path, &old_pem)?;
        let path = lan_identity(&daemon, IpAddr::from([10, 0, 0, 9]))?;
        assert!(fs::read_to_string(path)? == old_pem);
        assert!(fs::read_to_string(old_path)? == old_pem);
        Ok(())
    }
}
