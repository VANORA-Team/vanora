//! Lifecycle commands for a Vanora Core reachable from remote frontends.

use std::{ffi::OsString, net::SocketAddr, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use url::{Host, Url};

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
    Start(StartArgs),
    /// Show the host Core's URL and process ID.
    Status,
    /// Shut down the host Core.
    Stop,
}

#[derive(Debug, Args)]
struct StartArgs {
    /// Bind address. A non-loopback listener requires TLS.
    #[arg(long, default_value = "127.0.0.1:7717")]
    listen: SocketAddr,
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
}

pub(super) async fn run(args: RemoteControlArgs) -> Result<ExitCode> {
    let path = vanora_core::daemon::daemon_file_path()?;
    match args.command {
        Command::Start(args) => {
            ensure!(
                args.listen.port() != 0 || args.url.is_none(),
                "--url requires a fixed --listen port"
            );
            ensure!(
                args.listen.ip().is_loopback() || args.tls_cert.is_some(),
                "non-loopback listeners require --tls-cert and --tls-key"
            );
            ensure!(
                !args.listen.ip().is_unspecified() || args.url.is_some(),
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
                .unwrap_or_else(|| format!("{scheme}://{}", args.listen));
            let mut forwarded = vec![OsString::from("--listen"), args.listen.to_string().into()];
            for (flag, value) in [
                ("--tls-cert", args.tls_cert.map(PathBuf::into_os_string)),
                ("--tls-key", args.tls_key.map(PathBuf::into_os_string)),
                ("--daemon-url", url.map(OsString::from)),
                ("--tool-dir", args.tool_dir.map(PathBuf::into_os_string)),
                ("--provider", args.provider.map(OsString::from)),
                ("--model", args.model.map(OsString::from)),
            ] {
                if let Some(value) = value {
                    forwarded.extend([flag.into(), value]);
                }
            }
            super::start_daemon(&path, &forwarded, Some(&expected)).await?;
            super::daemon_status(&path)
        }
        Command::Status => super::daemon_status(&path),
        Command::Stop => super::stop_daemon(&path).await,
    }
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
