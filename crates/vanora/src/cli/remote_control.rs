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
    LanPairingInvitation, RemoteServerClient,
    relay::{RelayInvitation, RelayInviteOptions, RelayPairingDecision, RelaySettings},
};
use crate::protocol::lan::{INVITE_TTL_SECONDS, is_direct_ip, is_lan_ip};
use crate::tui::{HostTransport, RemoteOptions};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use crossterm::{
    queue,
    style::{Color, ResetColor, SetBackgroundColor, SetForegroundColor},
    terminal,
};
use url::{Host, Url};

use super::shared_circle::HostArgs;

#[derive(Debug, Parser)]
#[command(
    bin_name = "vanora remote-control",
    about = "Run the host Core in the background"
)]
pub(super) struct RemoteControlArgs {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the host Core as a detached process.
    #[command(visible_alias = "enable")]
    Start(Box<StartArgs>),
    /// Show the host Core's URL and process ID.
    Status,
    /// Print a one-time invitation to this Core.
    Pair {
        /// Make the Core reachable through the configured public Relay.
        #[arg(long)]
        relay: bool,
        /// Host name shown to the paired device. Defaults to the system hostname.
        #[arg(long)]
        name: Option<String>,
    },
    /// Read a Relay pairing code from stdin and save the paired host for --host.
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
    /// Shut down the host Core.
    Stop,
}

#[derive(Debug, Default, Args)]
struct StartArgs {
    /// Enable automatic TLS and device pairing on a private network.
    #[arg(long, conflicts_with_all = ["tls_cert", "tls_key", "url"])]
    lan: bool,
    /// Bind address. A non-loopback listener requires TLS.
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// PEM certificate chain for the listener.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key for the listener.
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// URL published for clients, including the certificate hostname or proxy prefix.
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
    #[command(flatten)]
    shared_circles: HostArgs,
}

pub(super) async fn run(args: RemoteControlArgs) -> Result<ExitCode> {
    let path = crate::runtime::daemon::daemon_file_path()?;
    match args.command {
        Command::Start(mut args) => {
            if args.lan && args.listen.is_none() {
                args.listen = RemoteOptions::load()?.listen_address()?;
            }
            start(&path, *args, false).await?;
            crate::cli::daemon::daemon_status(&path)
        }
        Command::Status => crate::cli::daemon::daemon_status(&path),
        Command::Stop => crate::cli::daemon::stop_daemon(&path).await,
        Command::Pair { relay: true, name } => {
            let mut options = RemoteOptions::load()?;
            options.hostname = name.or(options.hostname);
            let (invite, _) = start_relay_and_invite(None, options).await?;
            println!("{}", invite.code);
            Ok(ExitCode::SUCCESS)
        }
        Command::Pair { relay: false, name } => {
            let invite = create_invitation(&path, name.or(RemoteOptions::load()?.hostname)).await?;
            print_invitation(&invite)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::PairWith { name } => {
            let mut code = String::new();
            if io::stdin().is_terminal() {
                eprintln!("Enter the Relay pairing code:");
            }
            io::stdin().read_line(&mut code)?;
            let device =
                name.unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned());
            let host = crate::tui::pair_relay_host_from_cli(code.trim(), device).await?;
            println!("{host}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Devices => {
            let (_, _, client) = pairing_admin(&path)?;
            for device in client.list_lan_devices().await? {
                println!("{}  {}", device.id, device.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Pending => {
            let (_, _, client) = pairing_admin(&path)?;
            if let Some(device) = client.pending_relay_pairing(None).await? {
                println!("{}  {}  {}", device.id, device.name, device.fingerprint);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Approve { ref request } | Command::Decline { ref request } => {
            let (_, _, client) = pairing_admin(&path)?;
            client
                .decide_relay_pairing(&RelayPairingDecision {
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
            let (_, _, client) = pairing_admin(&path)?;
            client.revoke_lan_device(&device).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

pub(super) async fn start_tui_host(
    transport: HostTransport,
    tool_dir: Option<PathBuf>,
) -> Result<crate::tui::PairingInvite> {
    let options = RemoteOptions::load()?;
    match transport {
        HostTransport::Lan => {
            let path = start_pairing_core(tool_dir, options.listen_address()?, transport).await?;
            create_invitation(&path, options.hostname)
                .await
                .map(crate::tui::PairingInvite::Lan)
        }
        HostTransport::Relay => start_relay_and_invite(tool_dir, options)
            .await
            .map(|(invitation, admin)| crate::tui::PairingInvite::Relay { invitation, admin }),
    }
}

/// Use the same detached Core for Relay and LAN pairing.
async fn start_pairing_core(
    tool_dir: Option<PathBuf>,
    requested: Option<SocketAddr>,
    transport: HostTransport,
) -> Result<PathBuf> {
    let path = crate::runtime::daemon::daemon_file_path()?;
    let relay = transport == HostTransport::Relay;
    if let Some(address) = requested {
        ensure!(
            is_direct_ip(address.ip()) || (relay && address.ip().is_loopback()),
            "LAN pairing needs a private listen address; loopback is available for Relay hosting"
        );
    }
    if let Some(endpoint) = crate::cli::daemon::live_daemon_endpoint(&path)? {
        if let Some(address) = requested {
            let actual = Url::parse(&endpoint.url)?;
            ensure!(
                host_ip(&actual)? == address.ip()
                    && (address.port() == 0
                        || actual.port_or_known_default() == Some(address.port())),
                "Core is already listening at {}; use `vanora remote-control stop` before changing the listen address",
                endpoint.url
            );
        }
    } else {
        let listen = requested.or_else(|| {
            relay.then(|| {
                default_lan_ip()
                    .map(|ip| SocketAddr::new(ip, 7717))
                    .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)))
            })
        });
        start(
            &path,
            StartArgs {
                lan: true,
                listen,
                tool_dir,
                ..StartArgs::default()
            },
            relay,
        )
        .await?;
    }
    Ok(path)
}

/// Register the same detached Core used for LAN pairing with a remote Relay.
async fn start_relay_and_invite(
    tool_dir: Option<PathBuf>,
    options: RemoteOptions,
) -> Result<(RelayInvitation, RemoteServerClient)> {
    let settings = RelaySettings::from_configured_url(options.relay_url.as_deref())?;
    if settings.uses_vanora_account() {
        crate::runtime::resolve_vanora_relay_token().await?;
    }
    let path =
        start_pairing_core(tool_dir, options.listen_address()?, HostTransport::Relay).await?;
    let (url, certificate, client) = pairing_admin(&path)?;
    let name = match options.hostname {
        Some(name) => name,
        None => default_pair_name(host_ip(&Url::parse(&url)?)?),
    };
    let invitation = client
        .create_relay_invitation(&RelayInviteOptions {
            settings,
            name,
            certificate,
            auto_approve_same_account: options.relay_auto_approve_same_account,
        })
        .await
        .context("register Core with the configured Relay")?;
    Ok((invitation, client))
}

async fn start(path: &Path, mut args: StartArgs, allow_loopback_pairing: bool) -> Result<()> {
    let listen = match args.listen {
        Some(listen) => listen,
        None if args.lan => SocketAddr::new(default_lan_ip()?, 7717),
        None => "127.0.0.1:7717".parse()?,
    };
    if args.lan {
        ensure!(
            is_direct_ip(listen.ip()) || (allow_loopback_pairing && listen.ip().is_loopback()),
            "--lan needs a private IP address in --listen"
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
        "a wildcard listener requires --url for client connections"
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
    args.shared_circles.forward(&mut forwarded)?;
    crate::cli::daemon::start_daemon(path, &forwarded, Some(&expected)).await?;
    if args.lan {
        let (_, _, client) = pairing_admin(path)?;
        client
            .list_lan_devices()
            .await
            .context("check the running LAN pairing listener")?;
    }
    Ok(())
}

async fn create_invitation(path: &Path, name: Option<String>) -> Result<LanPairingInvitation> {
    let (url, certificate, client) = pairing_admin(path)?;
    let name = match name {
        Some(name) => name,
        None => default_pair_name(host_ip(&Url::parse(&url)?)?),
    };
    client
        .create_lan_pairing_invitation(name, url, certificate)
        .await
}

fn print_invitation(pairing: &LanPairingInvitation) -> Result<()> {
    let invitation = pairing.invitation.encode()?;
    let mut output = io::stdout().lock();
    let interactive = output.is_terminal();
    let qr = if interactive {
        let columns = terminal::size().map_or(80, |(columns, _)| usize::from(columns));
        crate::tui::PairingQr::new(&pairing.qr_text()?).and_then(|qr| qr.rows(columns))
    } else {
        None
    };
    eprintln!(
        "Open /remote > Pair with a LAN host on the client. The pairing invitation expires in {} minutes.",
        INVITE_TTL_SECONDS / 60
    );
    writeln!(output, "{invitation}")?;
    if interactive {
        writeln!(output, "\nPairing code {}", pairing.pairing_code)?;
    }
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

fn default_lan_ip() -> Result<IpAddr> {
    // A UDP connect selects the route without sending any datagram.
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0")
        && socket.connect("192.0.2.1:9").is_ok()
        && let Ok(address) = socket.local_addr()
        && is_lan_ip(address.ip())
    {
        return Ok(address.ip());
    }
    let interfaces = if_addrs::get_if_addrs().context("list host interfaces")?;
    let mut addresses = interfaces
        .into_iter()
        .map(|interface| interface.ip())
        .filter(|ip| is_lan_ip(*ip))
        .collect::<Vec<_>>();
    addresses.sort_unstable();
    addresses.dedup();
    match addresses.as_slice() {
        [ip] => Ok(*ip),
        [] => anyhow::bail!("no private address was found for LAN pairing"),
        _ => {
            anyhow::bail!("multiple private addresses were found; choose one with --listen IP:PORT")
        }
    }
}

fn host_ip(url: &Url) -> Result<IpAddr> {
    match url.host() {
        Some(Host::Ipv4(ip)) => Ok(ip.into()),
        Some(Host::Ipv6(ip)) => Ok(ip.into()),
        _ => anyhow::bail!("LAN pairing needs a private IP address"),
    }
}

fn identity_path(daemon_file: &Path, ip: IpAddr) -> PathBuf {
    let mut path = daemon_file.as_os_str().to_owned();
    path.push(format!(".lan-{}.pem", ip.to_string().replace(':', "_")));
    PathBuf::from(path)
}

fn lan_identity(daemon_file: &Path, ip: IpAddr) -> Result<PathBuf> {
    let path = identity_path(daemon_file, ip);
    if !path.try_exists()? {
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![ip.to_string()])?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(cert.pem().as_bytes())?;
        file.write_all(signing_key.serialize_pem().as_bytes())?;
        file.as_file().sync_all()?;
        if let Err(error) = file.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
    }
    Ok(path)
}

pub(super) fn local_pairing_admin() -> Result<RemoteServerClient> {
    let path = crate::runtime::daemon::daemon_file_path()?;
    pairing_admin(&path).map(|(_, _, client)| client)
}

fn pairing_admin(path: &Path) -> Result<(String, String, RemoteServerClient)> {
    let endpoint = crate::cli::daemon::live_daemon_endpoint(path)?
        .context("start the host with `vanora remote-control start --lan`")?;
    let ip = host_ip(&Url::parse(&endpoint.url)?)?;
    let pem = fs::read_to_string(identity_path(path, ip))
        .context("start the host with `vanora remote-control start --lan`")?;
    let certificate = pairing_certificate(&pem)?;
    let client = RemoteServerClient::with_core_pairing_certificate(
        &endpoint.url,
        endpoint.token,
        &certificate,
    )?;
    Ok((endpoint.url, certificate, client))
}

fn pairing_certificate(pem: &str) -> Result<String> {
    let marker = "-----END CERTIFICATE-----";
    let (public, _) = pem
        .split_once(marker)
        .context("invalid LAN identity file")?;
    Ok(format!("{public}{marker}\n"))
}

pub(super) fn local_owner_client(path: &Path) -> Result<RemoteServerClient> {
    let endpoint = crate::cli::daemon::live_daemon_endpoint(path)?
        .context("start the local Core with `vanora remote-control start`")?;
    let url = Url::parse(&endpoint.url)?;
    if url.scheme() == "https"
        && let Ok(ip) = host_ip(&url)
    {
        let identity = identity_path(path, ip);
        if identity.try_exists()? {
            let certificate = pairing_certificate(&fs::read_to_string(identity)?)?;
            return RemoteServerClient::with_additional_ca_pem(
                &endpoint.url,
                endpoint.token,
                certificate.as_bytes(),
            );
        }
    }
    RemoteServerClient::new(&endpoint.url, endpoint.token)
}

pub(crate) async fn start_circle_core(workspace: &Path) -> Result<RemoteServerClient> {
    let path = crate::runtime::daemon::daemon_file_path()?;
    if crate::cli::daemon::live_daemon_endpoint(&path)?.is_none() {
        let args = [
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--tool-dir".into(),
            workspace.as_os_str().into(),
        ];
        crate::cli::daemon::start_daemon(&path, &args, None).await?;
    }
    local_owner_client(&path)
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
