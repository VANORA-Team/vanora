//! Services made available to verified plugins by a running host.

use super::{
    PluginEventName, PluginManager, PluginManagerInner, PluginPermissions, PluginScope,
    schedule::PluginScheduler, wasm_bridge::WasmHostBridge,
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
    /// The other managers that share these services, one per open session.
    sharing: Mutex<Vec<Weak<PluginManagerInner>>>,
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

    /// An empty manager for the plugins of a session in this process.
    ///
    /// They share the scheduler and the chat bindings of this manager, and
    /// receive the timers of their workspace while the session is open.
    pub(crate) fn for_session(&self) -> Self {
        let facilities = &self.inner.facilities;
        let manager = Self::with_facilities(Arc::clone(facilities));
        let mut sharing = facilities
            .sharing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        sharing.retain(|other| other.strong_count() > 0);
        sharing.push(Arc::downgrade(&manager.inner));
        drop(sharing);
        manager
    }

    /// The manager that delivers a timer which `plugin` set in `cwd`.
    ///
    /// Plugins of a project belong to its workspace, where another plugin may
    /// have the same ID. The plugins of the user are the same everywhere, so
    /// this manager can stand in for a session that has ended.
    async fn timer_manager(&self, plugin: &str, cwd: &Path) -> Option<Self> {
        let sessions = self
            .inner
            .facilities
            .sharing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .map(|inner| Self { inner })
            .collect::<Vec<_>>();
        let resolved =
            |path: &Path| dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let cwd = resolved(cwd);
        let id = tenon::PluginId::from(plugin);
        for manager in std::iter::once(self.clone()).chain(sessions) {
            if !manager.snapshot().is_active(&id) {
                continue;
            }
            let workspace = manager.kernel().host_context().await.workspace_dir;
            if workspace.is_some_and(|workspace| cwd.starts_with(resolved(&workspace))) {
                return Some(manager);
            }
        }
        (self.scope_of(plugin) == Some(PluginScope::Global)).then(|| self.clone())
    }

    pub(super) async fn deliver_scheduled(
        &self,
        plugin: &str,
        payload: Value,
        cwd: &Path,
        session: &str,
    ) -> Result<()> {
        let manager = self
            .timer_manager(plugin, cwd)
            .await
            .context("timer owner inactive")?;
        let snapshot = manager.snapshot();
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

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;
    use crate::{
        runtime::workspace_resources::WorkspaceResourceOptions,
        wasm_host::{
            PluginKvConfig, PluginKvStore, ScriptedAction, ScriptedPluginSpec,
            build_json_scripted_component,
        },
    };

    /// A plugin whose tool sets a timer and that stores the last one it received.
    fn write_timer_plugin(plugins: &Path, id: &str, tool: &str) {
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({ "tools": [{ "name": tool }], "events": ["scheduled"] }).to_string(),
        );
        spec.tools.insert(
            tool.to_owned(),
            ScriptedAction::HostCallService {
                service: "vanora:host".to_owned(),
                method: "schedule".to_owned(),
                payload_json: json!({
                    "action": "schedule", "key": "job", "afterMs": 3_600_000, "payload": null
                })
                .to_string(),
            },
        );
        spec.hooks.insert(
            "scheduled".to_owned(),
            ScriptedAction::HostKvSetPayload {
                scope: "global".to_owned(),
                key: "last".to_owned(),
            },
        );
        let package = plugins.join(id);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("plugin.wasm"),
            build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        fs::write(
            package.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": id,
                "version": "1.0.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
                "permissions": { "schedule": true, "storage": true },
            })
            .to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn sessions_use_the_scheduler_of_the_core_and_receive_their_timers() {
        let directory = tempfile::tempdir().unwrap();
        let (user, workspace) = (
            directory.path().join("user"),
            directory.path().join("workspace"),
        );
        let (user, workspace) = (user.as_path(), workspace.as_path());
        write_timer_plugin(&user.join("plugins"), "user-timer", "user_wake");
        write_timer_plugin(
            &workspace.join(".vanora/plugins"),
            "project-timer",
            "project_wake",
        );
        let mut options = WorkspaceResourceOptions::new(user.to_path_buf());
        options.trust_project = true;
        // The Core was started elsewhere and does not know the project.
        let started_in = options.load_with_trust(user, true).await.unwrap();
        let core = Arc::clone(started_in.plugins());
        let schedule = core.start_scheduler(user).await.unwrap();
        options.host_plugins = Some(Arc::clone(&core));
        let session = options.load_with_trust(workspace, true).await.unwrap();

        for tool in ["user_wake", "project_wake"] {
            session
                .plugins()
                .execute_tool_with_actions(tool, json!({}), workspace, "s", None)
                .await
                .unwrap();
        }

        let deliver = async |plugin: &str, payload: u32, cwd: &Path| {
            let event = json!({ "id": "timer", "key": "job", "payload": payload });
            core.deliver_scheduled(plugin, event, cwd, "s").await
        };
        let received = |plugin: &str| {
            let store = PluginKvStore::new(PluginKvConfig::new(plugin, user, None)).unwrap();
            let last = store.get("global", "last").unwrap().unwrap();
            serde_json::from_slice::<Value>(&last).unwrap()["payload"].clone()
        };
        deliver("user-timer", 1, workspace).await.unwrap();
        deliver("project-timer", 2, workspace).await.unwrap();
        assert_eq!(received("user-timer"), 1);
        assert_eq!(received("project-timer"), 2);
        assert!(
            deliver("project-timer", 3, user).await.is_err(),
            "a plugin of another project may have the same ID"
        );

        drop(session);
        deliver("user-timer", 4, workspace).await.unwrap();
        assert_eq!(received("user-timer"), 4);
        assert!(deliver("project-timer", 5, workspace).await.is_err());
        assert_eq!(received("project-timer"), 2);
        schedule.stop().await.unwrap();
    }
}
