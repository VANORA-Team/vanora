//! Lifecycle of the IM bridge and its adapter processes.

use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use crate::im::{Bridge, ImConfig, ServerConfig, config, forward_inbound, spool, supervisor};
use crate::runtime::{VanoraSettings, plugins::PluginManager, resolve_agent_dir};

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
        // Stop accepting new inbound messages first while keeping adapters alive
        // so in-flight outbound actions can finish cleanly during bridge stop.
        self.stop_intake();
        if let Some(forwarding) = self.forwarding.take() {
            let _ = forwarding.await;
        }
        self.bridge.stop().await;
        let _ = self.shutdown.send(true);
        // A replacement may need the very same callback port or long poll.
        self.shutdown.closed().await;
    }

    /// Deliver one host-originated message to a channel's owner conversation.
    pub(crate) async fn test_message(&self, channel: &str, text: &str) -> Result<()> {
        self.bridge.test_message(channel, text).await
    }

    pub(super) fn status(&self) -> String {
        self.bridge.channels()[0].connection_status()
    }

    pub(super) fn stopped(&self) -> bool {
        self.shutdown.receiver_count() == 0
    }

    fn stop_intake(&mut self) {
        if let Some(pruner) = self.pruner.take() {
            pruner.abort();
        }
        if let Some(forwarding) = &self.forwarding {
            forwarding.abort();
        }
    }

    fn stop_forwarding(&mut self) {
        let _ = self.shutdown.send(true);
        self.stop_intake();
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        self.stop_forwarding();
        self.bridge.cancel_actors();
    }
}

/// Apply an in-process server override while preserving any `server.tokenEnv`
/// name from the original configuration so child adapter processes still strip
/// that environment variable.
pub(crate) fn apply_server_override(
    config: &mut ImConfig,
    server: Option<ServerConfig>,
) -> Vec<String> {
    let mut secret_env = Vec::new();
    if let Some(token_env) = config
        .server
        .as_ref()
        .and_then(|existing| existing.token_env.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        secret_env.push(token_env.to_owned());
    }
    if let Some(server) = server {
        config.server = Some(server);
    }
    secret_env
}

/// Start the bridge described by `config`.
///
/// `server` replaces the configured server; `vanora serve --im` passes its own
/// address and owner token so the token never needs to be written down.
/// Returns once every enabled adapter completed its handshake.
pub async fn start(config: ImConfig, server: Option<ServerConfig>) -> Result<RunningBridge> {
    start_with_plugins(config, server, None).await
}

pub async fn start_with_plugins(
    mut config: ImConfig,
    server: Option<ServerConfig>,
    plugins: Option<Arc<PluginManager>>,
) -> Result<RunningBridge> {
    let extra_secret_env = apply_server_override(&mut config, server);
    config.validate()?;
    let peer =
        crate::remote::RemotePeer::new(&config.require_server()?.url, config.server_token()?)?;
    start_with_peer(config, peer, plugins, &extra_secret_env).await
}

pub(super) async fn start_with_peer(
    config: ImConfig,
    peer: crate::remote::RemotePeer,
    plugins: Option<Arc<PluginManager>>,
    extra_secret_env: &[String],
) -> Result<RunningBridge> {
    config.validate()?;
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
    let channels = match supervisor::spawn_channels_with_extra_secrets(
        &config,
        extra_secret_env,
        inbound,
        &shutdown,
        &spool_root,
    )
    .await
    {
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

    let bridge = match Bridge::start_with_peer(config, channels, plugins, peer).await {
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
    let plugins = load_standalone_plugins(&config).await;
    let result = async {
        let mut bridge = start_with_plugins(config, None, plugins.clone()).await?;
        let result = tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("listen for Ctrl-C"),
            () = bridge.finished() => Ok(()),
        };
        bridge.stop().await;
        result
    }
    .await;
    if let Some(plugins) = plugins {
        plugins.shutdown_all().await;
    }
    result
}

async fn load_standalone_plugins(config: &ImConfig) -> Option<Arc<PluginManager>> {
    // The optional selectors name ordinary user services; one manager holds
    // every named service so a single plugin can serve multiple roles.
    let services: Vec<_> = config
        .channels
        .iter()
        .filter(|entry| entry.enabled)
        .flat_map(|entry| {
            [
                &entry.presentation_service,
                &entry.behavior_service,
                &entry.agent_service,
            ]
            .into_iter()
            .filter_map(|service| service.as_deref())
        })
        .collect();
    let observers: Vec<&str> = config
        .channels
        .iter()
        .filter(|channel| channel.enabled)
        .flat_map(|channel| channel.event_plugins.iter().map(String::as_str))
        .collect();
    if services.is_empty() && observers.is_empty() {
        return None;
    }
    let user_config_dir = match resolve_agent_dir() {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("vanora im: keeping native presentation: {error}");
            return None;
        }
    };
    let settings = VanoraSettings::read_for_user(&user_config_dir);
    let (manager, errors) = PluginManager::load_user_plugin_services(
        &user_config_dir,
        &settings,
        &services,
        &observers,
    )
    .await;
    for error in errors {
        eprintln!("vanora im: plugin: {error}");
    }
    Some(Arc::new(manager))
}
