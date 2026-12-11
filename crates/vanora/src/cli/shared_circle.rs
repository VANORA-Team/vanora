//! Manage account-backed device circles from a terminal.

use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    client::{
        RemoteServerClient,
        relay::{CircleAuthority, relay_workspace_settings},
    },
    protocol::shared_circle::CircleTaskRequest,
    runtime::daemon::daemon_file_path,
    server::HeadlessCircles,
};

#[derive(Debug, Default, Args)]
pub(super) struct HostArgs {
    /// Keep a previously published circle device online and synchronize permissions.
    #[arg(long = "circle", alias = "shared-circle", value_name = "CIRCLE_ID")]
    shared_circle: Vec<Uuid>,
    /// Relay used by the circles. Defaults to the official Relay.
    #[arg(
        long = "circle-relay",
        alias = "shared-circle-relay",
        requires = "shared_circle",
        value_name = "URL"
    )]
    shared_circle_relay: Option<String>,
    /// File containing the current Relay access token. Read again on each refresh.
    #[arg(
        long = "circle-token-file",
        alias = "shared-circle-token-file",
        requires = "shared_circle",
        value_name = "FILE"
    )]
    shared_circle_token_file: Option<PathBuf>,
}

impl HostArgs {
    pub(super) fn into_options(self) -> Result<Option<HeadlessCircles>> {
        if self.shared_circle.is_empty() {
            return Ok(None);
        }
        let authority = CircleAuthority::new(
            self.shared_circle_relay.as_deref(),
            self.shared_circle_token_file,
        )?;
        Ok(Some(HeadlessCircles {
            ids: self.shared_circle.into_iter().collect(),
            authority,
        }))
    }

    pub(super) fn forward(self, args: &mut Vec<OsString>) -> Result<()> {
        let Some(options) = self.into_options()? else {
            return Ok(());
        };
        for circle in options.ids {
            args.extend(["--circle".into(), circle.to_string().into()]);
        }
        args.extend([
            "--circle-relay".into(),
            options.authority.relay().as_str().into(),
        ]);
        if let Some(path) = options.authority.token_file() {
            args.extend(["--circle-token-file".into(), path.as_os_str().into()]);
        }
        Ok(())
    }
}

#[derive(Debug, Parser)]
#[command(bin_name = "vanora circle", about = "Manage device circles")]
pub(super) struct CircleArgs {
    /// Relay address. Defaults to the official Relay.
    #[arg(long, global = true, value_name = "URL")]
    relay: Option<String>,
    /// File containing a static or OAuth access token for this Relay.
    #[arg(long, global = true, value_name = "FILE")]
    token_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show your account ID and joined circles.
    List,
    /// Create a circle.
    Create { name: String },
    /// Create a one-use invitation code.
    Invite {
        circle: Uuid,
        /// Restrict the invitation to this account.
        account: Option<Uuid>,
        /// Acknowledge that this invitation may give access to every Relay workspace on a device.
        #[arg(long)]
        confirm_inherited_access: bool,
    },
    /// Redeem an invitation for your account.
    Join { invitation: String },
    /// List member accounts.
    Members { circle: Uuid },
    /// Remove a member, or leave by supplying your own account ID.
    RemoveMember { circle: Uuid, account: Uuid },
    /// Dissolve a circle you own.
    Delete { circle: Uuid },
    /// List published devices and their current online status.
    Devices {
        circle: Uuid,
        /// Print the updated device list whenever Relay sends an event.
        #[arg(long)]
        watch: bool,
    },
    /// View or replace this computer's allowed Relay workspaces.
    RelayWorkspaces {
        /// JSON array of workspace names and local paths. Omit to view the current settings.
        #[arg(value_name = "MANIFEST")]
        manifest: Option<PathBuf>,
    },
    /// Publish this computer with Relay workspace settings or a narrower selection.
    Publish {
        circle: Uuid,
        /// Local JSON file with the device name and optional workspace selection.
        #[arg(value_name = "MANIFEST")]
        manifest: Option<PathBuf>,
        /// Acknowledge inherited Relay workspace access when publishing to a circle with other members.
        #[arg(long)]
        confirm_inherited_access: bool,
    },
    /// Withdraw a device from the circle.
    Withdraw {
        circle: Uuid,
        #[arg(value_parser = host_id)]
        host: String,
    },
    /// Access a published device through the local Core.
    Device {
        circle: Uuid,
        #[arg(value_parser = host_id)]
        host: String,
        #[command(subcommand)]
        operation: DeviceOperation,
    },
}

#[derive(Debug, Subcommand)]
enum DeviceOperation {
    /// List the published workspaces.
    Workspaces,
    /// List your recent tasks on the device.
    Tasks,
    /// Read a task's status or result.
    Status { task_id: Uuid },
    /// Submit a task. Reuse the same task ID and prompt to retry a lost response.
    Run {
        workspace_id: Uuid,
        prompt: String,
        #[arg(long, default_value_t = Uuid::new_v4())]
        task_id: Uuid,
    },
    /// Cancel one of your tasks.
    Cancel { task_id: Uuid },
}

impl From<DeviceOperation> for CircleTaskRequest {
    fn from(operation: DeviceOperation) -> Self {
        match operation {
            DeviceOperation::Workspaces => Self::Workspaces,
            DeviceOperation::Tasks => Self::Tasks,
            DeviceOperation::Status { task_id } => Self::Status { task_id },
            DeviceOperation::Run {
                workspace_id,
                prompt,
                task_id,
            } => Self::Run {
                workspace_id,
                prompt,
                task_id,
            },
            DeviceOperation::Cancel { task_id } => Self::Cancel { task_id },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    name: String,
    workspaces: Option<Vec<serde_json::Value>>,
}

fn host_id(value: &str) -> std::result::Result<String, &'static str> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(value.to_owned())
    } else {
        Err("expected a 64-character lowercase hexadecimal host ID")
    }
}

pub(super) async fn run(args: CircleArgs) -> Result<ExitCode> {
    if let Command::RelayWorkspaces { manifest } = &args.command {
        let body = if let Some(manifest) = manifest {
            let bytes = tokio::fs::read(manifest)
                .await
                .with_context(|| format!("read {}", manifest.display()))?;
            Some(
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", manifest.display()))?,
            )
        } else {
            None
        };
        let workspaces = relay_workspace_settings(&local_core()?, body).await?;
        println!("{}", serde_json::to_string_pretty(&workspaces)?);
        return Ok(ExitCode::SUCCESS);
    }
    let authority = CircleAuthority::new(args.relay.as_deref(), args.token_file)?;
    let relay = authority.connect().await?;
    let root = "circles";

    let output = match args.command {
        Command::List => relay.request(Method::GET, &[root], None).await?,
        Command::Create { name } => {
            relay
                .request(Method::POST, &[root], Some(json!({ "name": name })))
                .await?
        }
        Command::Invite {
            circle,
            account,
            confirm_inherited_access,
        } => {
            ensure!(
                confirm_inherited_access || !relay.has_inherited_devices(circle).await?,
                "This circle includes devices that share all their Relay workspaces. Rerun with --confirm-inherited-access to invite another account."
            );
            relay.invite(circle, account).await?
        }
        Command::Join { invitation } => {
            relay
                .request(
                    Method::POST,
                    &[root, "join"],
                    Some(json!({ "invitation": invitation })),
                )
                .await?
        }
        Command::Members { circle } => {
            relay
                .request(Method::GET, &[root, &circle.to_string(), "members"], None)
                .await?
        }
        Command::RemoveMember { circle, account } => {
            relay
                .request(
                    Method::DELETE,
                    &[root, &circle.to_string(), "members", &account.to_string()],
                    None,
                )
                .await?
        }
        Command::Delete { circle } => {
            relay
                .request(Method::DELETE, &[root, &circle.to_string()], None)
                .await?
        }
        Command::Devices {
            circle,
            watch: false,
        } => relay.devices(circle).await?,
        Command::Devices {
            circle,
            watch: true,
        } => {
            let mut relay = relay;
            let mut previous = None;
            loop {
                let mut events = relay.events(circle).await?;
                while events.next().await? {
                    let devices = relay.devices(circle).await?;
                    if previous.as_ref() != Some(&devices) {
                        println!("{}", serde_json::to_string(&devices)?);
                        previous = Some(devices);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                relay = authority.connect().await?;
            }
        }
        Command::RelayWorkspaces { .. } => {
            unreachable!("local workspaces are handled before Relay login")
        }
        Command::Withdraw { circle, host } => {
            relay
                .request(
                    Method::DELETE,
                    &[root, &circle.to_string(), "devices", &host],
                    None,
                )
                .await?
        }
        Command::Publish {
            circle,
            manifest,
            confirm_inherited_access,
        } => {
            let publication: Publication = if let Some(manifest) = manifest {
                let bytes = tokio::fs::read(&manifest)
                    .await
                    .with_context(|| format!("read {}", manifest.display()))?;
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", manifest.display()))?
            } else {
                Publication {
                    name: gethostname::gethostname().to_string_lossy().into_owned(),
                    workspaces: None,
                }
            };
            if publication.workspaces.is_none() && !confirm_inherited_access {
                ensure!(
                    relay.members(circle).await?.len() <= 1,
                    "Every member will have access to this device's Relay workspaces. Rerun with --confirm-inherited-access to publish."
                );
            }
            relay
                .publish(
                    &local_core()?,
                    circle,
                    &publication.name,
                    serde_json::to_value(publication.workspaces)?,
                    Some(&authority),
                )
                .await?
        }
        Command::Device {
            circle,
            host,
            operation,
        } => {
            relay
                .device_request(&local_core()?, circle, &host, &operation.into())
                .await?
        }
    };

    if !output.is_null() {
        println!("{}", serde_json::to_string_pretty(&output)?);
    }
    Ok(ExitCode::SUCCESS)
}

fn local_core() -> Result<RemoteServerClient> {
    let path = daemon_file_path()?;
    super::remote_control::local_owner_client(&path)
}
