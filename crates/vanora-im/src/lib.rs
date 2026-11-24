//! Chat IM bridge: drives Vanora sessions from platform-neutral channel adapters.
//!
//! [`run`] is `vanora im`: a bridge process that connects to a running Vanora
//! server. [`start`] runs the bridge inside another process; `vanora serve --im`
//! uses it to connect the bridge to its own server.

pub mod binding;
pub mod bridge;
pub mod commands;
pub mod config;
pub mod interactions;
pub mod pacing;
pub mod render;
pub mod setup;
pub mod spool;
pub mod state;
pub mod supervisor;

use std::path::Path;

use anyhow::{Context, Result};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

pub use bridge::{Bridge, forward_inbound};
pub use config::{BUNDLED_ADAPTERS, ChannelConfig, ImConfig, ServerConfig};
pub use supervisor::{Channel, InboundRecord, spawn_channels};

/// A started bridge: its adapters, inbound forwarding, and spool pruning.
pub struct RunningBridge {
    bridge: Bridge,
    shutdown: watch::Sender<bool>,
    /// `None` once [`RunningBridge::finished`] observed it end.
    forwarding: Option<JoinHandle<()>>,
    pruner: Option<JoinHandle<()>>,
}

impl RunningBridge {
    /// Wait until inbound forwarding ends, which happens when every adapter
    /// supervisor has stopped. Cancel safe.
    pub async fn finished(&mut self) {
        if let Some(forwarding) = self.forwarding.as_mut() {
            let _ = forwarding.await;
            self.forwarding = None;
        }
    }

    /// Stop the adapters and the bridge tasks.
    pub async fn stop(mut self) {
        self.stop_forwarding();
        if let Some(forwarding) = self.forwarding.take() {
            let _ = forwarding.await;
        }
        self.bridge.stop().await;
    }

    fn stop_forwarding(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(pruner) = self.pruner.take() {
            pruner.abort();
        }
        if let Some(forwarding) = &self.forwarding {
            forwarding.abort();
        }
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        self.stop_forwarding();
        self.bridge.cancel_actors();
    }
}

/// Start the bridge described by `config`.
///
/// `server` replaces the configured server; `vanora serve --im` passes its own
/// address and owner token so the token never needs to be written down.
/// Returns once every enabled adapter completed its handshake.
pub async fn start(mut config: ImConfig, server: Option<ServerConfig>) -> Result<RunningBridge> {
    if let Some(server) = server {
        config.server = Some(server);
    }
    config.validate()?;
    config.require_server()?;
    let state = config.state_path();
    let state_dir = state.parent().unwrap_or_else(|| Path::new("."));
    supervisor::create_private_dir(state_dir)?;
    let spool_root = state_dir.join("spool");
    supervisor::create_private_dir(&spool_root)?;
    let pruner = config
        .spool_retention()
        .map(|max_age| spool::spawn_pruner(spool_root.clone(), max_age));

    let (inbound, inbound_rx) = mpsc::channel(256);
    let (shutdown, _) = watch::channel(false);
    let channels = match spawn_channels(&config, inbound, &shutdown, &spool_root).await {
        Ok(channels) => channels,
        Err(error) => {
            if let Some(pruner) = pruner {
                pruner.abort();
            }
            return Err(error);
        }
    };
    for channel in &channels {
        eprintln!(
            "vanora im: channel {} ready (instance {}, text limit {} {:?})",
            channel.name,
            channel.instance,
            channel.capabilities.text.max_len,
            channel.capabilities.text.length_unit
        );
    }

    let bridge = match Bridge::start(config, channels).await {
        Ok(bridge) => bridge,
        Err(error) => {
            let _ = shutdown.send(true);
            if let Some(pruner) = pruner {
                pruner.abort();
            }
            return Err(error);
        }
    };
    let forwarding = tokio::spawn(forward_inbound(bridge.clone(), inbound_rx));
    Ok(RunningBridge {
        bridge,
        shutdown,
        forwarding: Some(forwarding),
        pruner,
    })
}

/// Run the bridge against the configured server until the process receives
/// Ctrl-C.
pub async fn run(config_path: &Path) -> Result<()> {
    let config = ImConfig::load(config_path)?;
    config.require_server().with_context(|| {
        format!(
            "IM configuration {}",
            config::expand_home(config_path).display()
        )
    })?;
    let mut bridge = start(config, None).await?;
    let result = tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("listen for Ctrl-C"),
        () = bridge.finished() => Ok(()),
    };
    bridge.stop().await;
    result
}
