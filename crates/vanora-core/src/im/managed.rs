//! Account lifetimes owned by the local Core. Only the local owner can reload the file.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{ImConfig, RunningBridge, runtime, setup};
use crate::{remote::RemotePeer, runtime::plugins::PluginManager};

pub(crate) struct ManagedIm {
    peer: RemotePeer,
    plugins: Arc<PluginManager>,
    accounts: Mutex<BTreeMap<String, Account>>,
}

struct Account {
    config: ImConfig,
    bridge: Result<RunningBridge, String>,
}

impl ManagedIm {
    pub fn new(peer: RemotePeer, plugins: Arc<PluginManager>) -> Self {
        Self {
            peer,
            plugins,
            accounts: Mutex::default(),
        }
    }

    /// Serialize reloads across open panels. Stop replaced listeners before binding
    /// their ports again, leaving unchanged accounts and their active turns alone.
    pub async fn reload(&self) -> Result<()> {
        let mut accounts = self.accounts.lock().await;
        let desired = load_accounts()?;
        let remove: Vec<_> = accounts
            .iter()
            .filter(|(name, account)| {
                desired.get(*name) != Some(&account.config)
                    || account.bridge.as_ref().is_err()
                    || account.bridge.as_ref().is_ok_and(RunningBridge::stopped)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in remove {
            if let Some(Account {
                bridge: Ok(bridge), ..
            }) = accounts.remove(&name)
            {
                bridge.stop().await;
            }
        }
        for (name, config) in desired {
            if accounts.contains_key(&name) {
                continue;
            }
            let bridge = runtime::start_with_peer(
                config.clone(),
                self.peer.clone(),
                Some(self.plugins.clone()),
                &[],
            )
            .await
            .map_err(|error| {
                eprintln!("vanora im: cannot start {name}: {error:#}");
                format!("Error: {error:#}")
            });
            accounts.insert(name, Account { config, bridge });
        }
        Ok(())
    }

    pub async fn status(&self) -> BTreeMap<String, String> {
        self.accounts
            .lock()
            .await
            .iter()
            .map(|(name, account)| {
                let status = match &account.bridge {
                    Ok(bridge) => bridge.status(),
                    Err(error) => error.clone(),
                };
                (name.clone(), status)
            })
            .collect()
    }

    /// Deliver a test message to every running account bound to a service.
    ///
    /// Accounts whose adapters never saw the owner report why instead; a
    /// control surface shows that rather than opening a competing connection.
    pub async fn test_message(&self, service: &str, text: &str) -> Result<Value> {
        let accounts = self.accounts.lock().await;
        let mut sent = 0;
        let mut reasons = Vec::new();
        let mut matched = false;
        for (name, account) in accounts.iter() {
            if !account
                .config
                .channels
                .iter()
                .any(|channel| channel.enabled && channel.agent_service.as_deref() == Some(service))
            {
                continue;
            }
            matched = true;
            match &account.bridge {
                Ok(bridge) => match bridge.test_message(name, text).await {
                    Ok(()) => sent += 1,
                    Err(error) => reasons.push(format!("{name}: {error:#}")),
                },
                Err(error) => reasons.push(format!("{name}: {error}")),
            }
        }
        if !matched {
            reasons.push(format!("no running account is bound to service {service}"));
        }
        Ok(json!({ "sent": sent, "reasons": reasons }))
    }

    pub async fn stop(&self) {
        let mut accounts = self.accounts.lock().await;
        for account in std::mem::take(&mut *accounts).into_values() {
            if let Ok(bridge) = account.bridge {
                bridge.stop().await;
            }
        }
    }
}

fn load_accounts() -> Result<BTreeMap<String, ImConfig>> {
    let path = ImConfig::default_path();
    let mut desired = BTreeMap::new();
    if !path.try_exists()? {
        return Ok(desired);
    }
    let mut config: ImConfig = serde_json::from_slice(&std::fs::read(path)?)?;
    config
        .channels
        .retain(|channel| channel.managed && channel.enabled);
    if config.channels.is_empty() {
        return Ok(desired);
    }
    config.validate()?;
    let mut instances = HashSet::new();
    for channel in std::mem::take(&mut config.channels) {
        let platform = channel
            .adapter
            .as_deref()
            .and_then(setup::platform)
            .filter(|platform| Some(platform.adapter) == channel.adapter.as_deref())
            .context("only built-in accounts can be managed by the daemon")?;
        let instance = channel.env.get(platform.instance_env).cloned().or_else(|| {
            if channel.inherit_env {
                std::env::var(platform.instance_env).ok()
            } else {
                None
            }
        });
        let instance = instance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(platform.adapter);
        ensure!(
            instances.insert(instance.to_owned()),
            "duplicate managed IM instance {instance:?}"
        );
        let mut single = config.clone();
        // Built-in accounts never download attachments. Keep the spool of a
        // separately running custom adapter outside the daemon’s cleanup tasks.
        single.spool_retention_days = 0;
        if single.state == std::path::Path::new("~/.vanora/im/state.sqlite") {
            single.state = crate::runtime::resolve_agent_dir()?.join("im/state.sqlite");
        }
        single
            .owners
            .retain(|owner| owner.split_once(':').is_some_and(|(id, _)| id == instance));
        single.groups.retain(|group| group.channel == instance);
        let name = channel.name.clone();
        single.channels.push(channel);
        desired.insert(name, single);
    }
    Ok(desired)
}
