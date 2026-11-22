//! Chat IM bridge: drives Vanora sessions from platform-neutral channel adapters.

pub mod binding;
pub mod bridge;
pub mod commands;
pub mod config;
pub mod interactions;
pub mod pacing;
pub mod render;
pub mod spool;
pub mod state;
pub mod supervisor;

use std::path::Path;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch};

pub use bridge::{Bridge, forward_inbound};
pub use config::{ChannelConfig, ImConfig, ServerConfig};
pub use supervisor::{Channel, InboundRecord, spawn_channels};

/// Run the bridge until the process receives Ctrl-C.
pub async fn run(config_path: &Path) -> Result<()> {
    let config = ImConfig::load(config_path)?;
    let state = config.state_path();
    let state_dir = state.parent().unwrap_or_else(|| Path::new("."));
    crate::supervisor::create_private_dir(state_dir)?;
    let spool_root = state_dir.join("spool");
    crate::supervisor::create_private_dir(&spool_root)?;
    if let Some(max_age) = config.spool_retention() {
        spool::spawn_pruner(spool_root.clone(), max_age);
    }

    let (inbound, inbound_rx) = mpsc::channel(256);
    let (shutdown, _) = watch::channel(false);
    let channels = spawn_channels(&config, inbound, &shutdown, &spool_root).await?;
    for channel in &channels {
        eprintln!(
            "vanora im: channel {} ready (instance {}, text limit {} {:?})",
            channel.name,
            channel.instance,
            channel.capabilities.text.max_len,
            channel.capabilities.text.length_unit
        );
    }

    let bridge = Bridge::start(config, channels).await?;
    let forwarding = tokio::spawn(forward_inbound(bridge, inbound_rx));
    let result = tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("listen for Ctrl-C"),
        _ = forwarding => Ok(()),
    };
    let _ = shutdown.send(true);
    result
}
