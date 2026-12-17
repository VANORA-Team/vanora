//! Services made available to verified plugins by a running host.

use super::{
    PluginEventName, PluginManager, PluginPermissions, schedule::PluginScheduler,
    wasm_bridge::WasmHostBridge,
};
use crate::wasm_host::{WasmError, WasmResult};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, PoisonError, Weak},
};
use tokio::sync::watch;

// A binding route is only usable while the actor still represents the
// authorized session. The actor rechecks it when consuming the notice.
type Outlet = Box<dyn Fn(&str) -> bool + Send + Sync>;
#[derive(Default)]
pub(crate) struct Facilities {
    scheduler: Mutex<Weak<PluginScheduler>>,
    outlets: Mutex<HashMap<(String, String), Outlet>>,
}

/// The server owns the scheduler and drains it before its plugin manager exits.
pub struct ScheduleRunner {
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<Result<()>>,
}
impl ScheduleRunner {
    pub async fn stop(self) -> Result<()> {
        self.shutdown.send_replace(true);
        self.join.await.context("join plugin scheduler")?
    }
}

impl PluginManager {
    pub async fn start_scheduler(self: &Arc<Self>, directory: &Path) -> Result<ScheduleRunner> {
        let owner = self.clone();
        let root = directory.to_owned();
        let scheduler =
            tokio::task::spawn_blocking(move || PluginScheduler::open(&root, &owner)).await??;
        let mut slot = self
            .inner
            .facilities
            .scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ensure!(slot.upgrade().is_none(), "plugin scheduler already running");
        *slot = Arc::downgrade(&scheduler);
        let (shutdown, rx) = watch::channel(false);
        let join = tokio::spawn(scheduler.run(rx));
        Ok(ScheduleRunner { shutdown, join })
    }

    pub(super) async fn deliver_scheduled(
        &self,
        plugin: &str,
        payload: Value,
        _cwd: &Path,
        session: &str,
    ) -> Result<()> {
        let snapshot = self.snapshot();
        let entry = snapshot
            .active_plugins
            .get(&tenon::PluginId::from(plugin))
            .context("timer owner inactive")?;
        let contrib = &entry.contributions;
        let declared = &contrib.manifest.permissions;
        let host = contrib.host.as_ref().context("missing Wasm provider")?;
        ensure!(
            declared.schedule && host.events().contains(&PluginEventName::Scheduled),
            "plugin no longer accepts scheduled callbacks"
        );
        // Never reconstruct workspace privileges or interactive actions from
        // a timer's stored path. The current manifest can also revoke access.
        let permissions = PluginPermissions {
            schedule: true,
            storage: declared.storage,
            net: declared.net.clone(),
            secret_envs: declared.secret_envs.clone(),
            messaging: declared.messaging,
            publish: declared.publish.clone(),
            ..Default::default()
        };
        host.dispatch_with_actions(
            PluginEventName::Scheduled,
            payload,
            Path::new(""),
            session,
            None,
            permissions,
        )
        .await?;
        Ok(())
    }

    pub(crate) fn bind_outlet(&self, plugin: String, binding: String, send: Outlet) {
        self.inner
            .facilities
            .outlets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((plugin, binding), send);
    }
}

impl WasmHostBridge {
    /// Keep these services on the existing call-service ABI. Each operation
    /// is gated here even when invoked directly without the SDK wrappers.
    pub(super) async fn host_service(&self, method: &str, raw: &str) -> WasmResult<String> {
        if raw.len() > 65536 {
            return Err(WasmError::resource_limit("host request exceeds 64 KiB"));
        }
        let args: Value =
            serde_json::from_str(raw).map_err(|e| WasmError::invalid_params(e.to_string()))?;
        let field = |key: &str| {
            args[key]
                .as_str()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| WasmError::invalid_params(format!("missing {key}")))
        };
        match method {
            "publish" => {
                super::events::publish(self, field("name")?, &args["payload"].to_string())?;
                Ok("null".into())
            }
            "schedule" if self.permissions.schedule => {
                if args["action"] != "list" && field("key")?.len() > 256 {
                    return Err(WasmError::invalid_params("timer key exceeds 256 bytes"));
                }
                if args["action"] == "schedule"
                    && !matches!(args["afterMs"].as_u64(), Some(1000..=31_536_000_000))
                {
                    return Err(WasmError::invalid_params(
                        "timer delay must be between one second and one year",
                    ));
                }
                let scheduler = self
                    .facilities
                    .scheduler
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .upgrade()
                    .ok_or_else(|| WasmError::unsupported("scheduler requires a running Core"))?;
                let value = scheduler
                    .request(
                        self.plugin_id.as_str(),
                        args,
                        &self.effective_cwd(),
                        &self.session_id,
                    )
                    .await
                    .map_err(|e| WasmError::runtime_error(e.to_string()))?;
                Ok(value.to_string())
            }
            "send" if self.permissions.messaging => {
                let key = (self.plugin_id.to_string(), field("binding")?.to_string());
                let text = field("text")?;
                let mut outlets = self
                    .facilities
                    .outlets
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if !outlets.get(&key).is_some_and(|send| send(text)) {
                    outlets.remove(&key);
                    return Err(WasmError::permission_denied("no active authorized binding"));
                }
                Ok("null".into())
            }
            _ => Err(WasmError::permission_denied("undeclared runtime service")),
        }
    }
}
