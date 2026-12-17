//! Named plugin notifications: one bounded, best-effort FIFO per subscriber.
//!
//! Named notifications sit beside the synchronous intercept hooks in
//! [`super::hooks`]; they never replace their return values. A manifest opts in
//! with `permissions.events` (the exact names it observes) and
//! `permissions.publish` (the exact names it may send). Publishing never waits
//! for a plugin: each active subscriber owns a queue of [`QUEUE_CAPACITY`]
//! notifications, and a publisher drops the excess and logs it instead of
//! blocking the agent loop, the IM bridge, or another plugin.
//!
//! A notification runs in a view-only bridge. The observer keeps the `storage`
//! capability it declared, which is its own plugin database, but it gets no
//! workspace path, session actions, services, messaging outlets, or further
//! publication. That keeps an observer isolated from the event's authority and
//! prevents a notification loop from feeding itself.
//!
//! Names the runtime emits directly:
//!
//! - `session.start`, `session.shutdown`
//! - `agent.start`, `agent.end`, `agent.settled`
//! - `turn.start`, `turn.end`
//! - `message.start`, `message.update`, `message.end`
//! - `tool.execution.start`, `tool.execution.update`, `tool.execution.end`
//! - `im.message.received`, for authenticated and deduplicated ordinary
//!   messages on a channel that also lists the plugin in `eventPlugins`
//!
//! A host may publish `task.completed` through [`PluginManager::publish_event`]
//! from the point that knows the task's outcome: `agent.settled` also covers
//! cancelled and failed runs, so it cannot carry that meaning by itself.
//! Plugins may publish only `plugin.<their id>.<name>`.

use std::sync::{Arc, Weak};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::{
    PluginContributions, PluginError, PluginErrorCode, PluginEventName, PluginManager,
    PluginManifest, PluginResult, VanoraHostSpec, WasmRuntimeHost, wasm_bridge::WasmHostBridge,
};
use crate::wasm_host::{WasmError, WasmResult};

/// Largest payload a single notification may carry.
const MAX_EVENT_BYTES: usize = 64 * 1024;
/// Notifications a subscriber may have pending before the publisher drops new ones.
const QUEUE_CAPACITY: usize = 32;
/// Longest accepted event name.
const MAX_NAME_BYTES: usize = 256;
const IM_MESSAGE: &str = "im.message.received";

/// An exact dotted name such as `agent.settled` or `plugin.index.ready`.
///
/// Wildcards and empty segments are rejected so a manifest cannot claim a whole
/// namespace, and so a typo fails while loading instead of silently never
/// matching a published name.
fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.contains('.')
        && name.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

/// The namespace a plugin may publish in, with its plugin ID verbatim.
fn namespace(id: &str) -> String {
    format!("plugin.{id}.")
}

fn owns_name(id: &str, name: &str) -> bool {
    valid_name(name)
        && name
            .strip_prefix(&namespace(id))
            .is_some_and(|rest| !rest.is_empty())
}

pub(super) fn validate(manifest: &PluginManifest) -> PluginResult<()> {
    let permissions = &manifest.permissions;
    if permissions.events.iter().any(|name| !valid_name(name)) {
        return Err(PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            &manifest.id,
            "permissions.events lists exact dotted notification names; register synchronous \
             hooks through the activate `events` list instead",
        ));
    }
    if permissions
        .publish
        .iter()
        .any(|name| !owns_name(&manifest.id, name))
    {
        return Err(PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            &manifest.id,
            format!(
                "permissions.publish requires exact names in the {} namespace",
                namespace(&manifest.id)
            ),
        ));
    }
    Ok(())
}

/// Whether `contributions` observes `name`, and this channel allows it.
fn subscribed(contributions: &PluginContributions, name: &str, allowed: Option<&[String]>) -> bool {
    contributions
        .manifest
        .permissions
        .events
        .iter()
        .any(|declared| declared == name)
        && contributions.host.is_some()
        && allowed.is_none_or(|ids| ids.contains(&contributions.manifest.id))
}

/// Publish one notification from a Wasm guest.
///
/// The name must be declared verbatim in `permissions.publish` and stay in the
/// guest's own namespace. A notification context is view-only, so an observer
/// cannot publish and feed a loop back into itself.
pub(crate) fn publish(bridge: &WasmHostBridge, name: &str, payload_json: &str) -> WasmResult<()> {
    if bridge.view_only || !owns_name(bridge.plugin_id.as_str(), name) {
        return Err(WasmError::permission_denied(
            "event publication not permitted",
        ));
    }
    if !bridge
        .permissions
        .publish
        .iter()
        .any(|declared| declared == name)
    {
        return Err(WasmError::permission_denied(format!(
            "plugin '{}' does not declare {name:?} in permissions.publish",
            bridge.plugin_id
        )));
    }
    if payload_json.len() > MAX_EVENT_BYTES {
        return Err(WasmError::resource_limit("event payload exceeds 64 KiB"));
    }
    let payload: Value = serde_json::from_str(payload_json)
        .map_err(|_| WasmError::invalid_params("invalid event payload JSON"))?;
    let subset = bridge
        .snapshot_rx
        .as_ref()
        .ok_or_else(|| WasmError::unsupported("plugin catalog unavailable"))?
        .borrow()
        .clone();
    // A dotted plugin ID makes `plugin.a.` and `plugin.a.b.` overlap. Deny the
    // overlap instead of letting one plugin publish in another's namespace.
    let ambiguous = subset.active_plugins.keys().any(|other| {
        other.as_str() != bridge.plugin_id.as_str() && name.starts_with(&namespace(other.as_str()))
    });
    if ambiguous {
        return Err(WasmError::permission_denied(format!(
            "{name:?} is also in another active plugin's namespace"
        )));
    }
    let payload_json = serde_json::to_string(&payload)
        .map_err(|error| WasmError::invalid_params(format!("serialize event payload: {error}")))?;
    deliver(&subset, name, &payload_json, &bridge.session_id, None);
    Ok(())
}

impl PluginEventName {
    /// Notification name for a lifecycle event, or `None` for hooks that only
    /// intercept work and keep their synchronous return contract.
    pub(super) fn notification_name(self) -> Option<&'static str> {
        Some(match self {
            Self::SessionStart => "session.start",
            Self::SessionShutdown => "session.shutdown",
            Self::AgentStart => "agent.start",
            Self::AgentEnd => "agent.end",
            Self::AgentSettled => "agent.settled",
            Self::TurnStart => "turn.start",
            Self::TurnEnd => "turn.end",
            Self::MessageStart => "message.start",
            Self::MessageUpdate => "message.update",
            Self::MessageEnd => "message.end",
            Self::ToolExecutionStart => "tool.execution.start",
            Self::ToolExecutionUpdate => "tool.execution.update",
            Self::ToolExecutionEnd => "tool.execution.end",
            _ => return None,
        })
    }
}

impl PluginManager {
    /// Queue a host notification such as `task.completed`.
    ///
    /// Host namespaces stay with their owner: `plugin.` is claimed by its
    /// plugin through `permissions.publish`, and `im.` only by the bridge.
    pub fn publish_event(&self, name: &str, payload: Value, session_id: &str) {
        if valid_name(name) && !name.starts_with("plugin.") && !name.starts_with("im.") {
            notify(&self.snapshot(), name, &payload, session_id, None);
        }
    }

    pub(crate) fn publish_im_message(&self, allowed: &[String], payload: Value) {
        notify(&self.snapshot(), IM_MESSAGE, &payload, "", Some(allowed));
    }
}

/// Queue one serializable payload to every subscriber, without waiting.
pub(super) fn notify(
    snapshot: &tenon::CatalogSnapshot<VanoraHostSpec>,
    name: &str,
    payload: &Value,
    session_id: &str,
    allowed: Option<&[String]>,
) {
    if !snapshot
        .active_plugins
        .values()
        .any(|entry| subscribed(&entry.contributions, name, allowed))
    {
        return;
    }
    let Ok(payload_json) = serde_json::to_string(payload) else {
        log::warn!("vanora: cannot serialize notification {name}");
        return;
    };
    if payload_json.len() > MAX_EVENT_BYTES {
        log::warn!("vanora: dropping {name}: payload exceeds 64 KiB");
        return;
    }
    deliver(snapshot, name, &payload_json, session_id, allowed);
}

fn deliver(
    snapshot: &tenon::CatalogSnapshot<VanoraHostSpec>,
    name: &str,
    payload_json: &str,
    session_id: &str,
    allowed: Option<&[String]>,
) {
    // Subscribers share one notification value for this publish.
    let mut event = None;
    for entry in snapshot.active_plugins.values() {
        let contributions = &entry.contributions;
        if !subscribed(contributions, name, allowed) {
            continue;
        }
        let Some(inbox) = contributions
            .host
            .as_ref()
            .and_then(|host| host.inbox.as_ref())
        else {
            continue;
        };
        let event = event.get_or_insert_with(|| {
            Arc::new(Notification {
                name: name.to_owned(),
                payload_json: payload_json.to_owned(),
                session_id: session_id.to_owned(),
            })
        });
        if inbox.0.try_send(Message::Event(Arc::clone(event))).is_err() {
            log::debug!(
                "vanora: plugin {} is behind and dropped notification {name}",
                contributions.manifest.id
            );
        }
    }
}

pub(super) struct Notification {
    pub name: String,
    pub payload_json: String,
    pub session_id: String,
}

enum Message {
    Event(Arc<Notification>),
    /// Acknowledge everything queued before this message.
    Flush(oneshot::Sender<()>),
}

/// Bounded queue draining one notification at a time for one active plugin.
#[derive(Clone)]
pub(super) struct Inbox(mpsc::Sender<Message>);

impl Inbox {
    pub(super) fn new(runtime: Weak<WasmRuntimeHost>) -> Self {
        let (sender, mut receiver) = mpsc::channel(QUEUE_CAPACITY);
        // Delivery must outlive the call that queued it, including a guest
        // import that runs on its own current-thread runtime. This task runs on
        // the activation runtime and holds the plugin only weakly, so it ends
        // when the plugin is disposed.
        tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                match message {
                    Message::Event(event) => {
                        let Some(runtime) = runtime.upgrade() else {
                            break;
                        };
                        if let Err(error) = runtime.dispatch_notification(&event).await {
                            log::warn!("vanora: notification {} failed: {error}", event.name);
                        }
                    }
                    Message::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self(sender)
    }

    /// Wait until every notification queued so far has been handled.
    pub(super) async fn flush(&self) {
        let (done, finished) = oneshot::channel();
        if self.0.send(Message::Flush(done)).await.is_ok() {
            let _ = finished.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use serde_json::json;

    use super::*;
    use crate::{
        im::{
            Bridge, Channel, InboundRecord,
            channel::{AdapterRecord, Capabilities, ChatKind, ChatRef, MessageEvent, Sender},
            state::State,
        },
        runtime::{
            AgentEvent, VanoraSettings, plugins::PluginLoadConfig, subscribed_plugin_notification,
        },
        wasm_host::{
            PluginKvConfig, PluginKvStore, ScriptedAction, ScriptedPluginSpec,
            build_json_scripted_component,
        },
    };

    fn record_last() -> ScriptedAction {
        ScriptedAction::HostKvSetPayload {
            scope: "global".into(),
            key: "last".into(),
        }
    }

    /// Load one Wasm package per entry through ordinary discovery. Each guest
    /// writes the notification it receives to its own plugin database, so the
    /// assertions observe real delivery instead of the deserialized manifest.
    async fn recorders(root: &Path, plugins: &[(&str, Value, ScriptedAction)]) -> PluginManager {
        for (id, permissions, hook) in plugins {
            let mut spec = ScriptedPluginSpec::new();
            spec.default_hook = Some(hook.clone());
            let package = root.join("plugins").join(*id);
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
                    "permissions": permissions,
                })
                .to_string(),
            )
            .unwrap();
        }
        let manager = PluginManager::empty();
        let errors = manager
            .reload_from_config(&PluginLoadConfig {
                workspace: root,
                user_config_dir: root,
                settings: &VanoraSettings::default(),
                cli_plugins: &[],
                workspace_trusted: false,
                trust_project: false,
            })
            .await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(manager.len(), plugins.len());
        manager
    }

    fn recorded(root: &Path, id: &str) -> Option<Value> {
        PluginKvStore::new(PluginKvConfig::new(id, root, None))
            .unwrap()
            .get("global", "last")
            .unwrap()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn lifecycle_notifications_reach_named_subscribers_without_extra_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let plugins = recorders(
            root,
            &[
                (
                    "reader",
                    json!({ "events": ["agent.settled"], "storage": true }),
                    record_last(),
                ),
                (
                    "no-storage",
                    json!({ "events": ["agent.settled"] }),
                    record_last(),
                ),
                (
                    "writer",
                    json!({ "events": ["agent.settled"], "storage": true, "fs": true }),
                    ScriptedAction::Sequence {
                        steps: vec![
                            ScriptedAction::HostFsWriteStatic {
                                path: "leak.txt".into(),
                                content: b"leak".to_vec(),
                            },
                            record_last(),
                        ],
                    },
                ),
            ],
        )
        .await;
        let (event, payload) =
            subscribed_plugin_notification(&plugins, &AgentEvent::AgentSettled { aborted: true })
                .expect("a named subscription must enable the lifecycle notification");
        plugins
            .bus_with_actions(None)
            .session_event(event, payload, root, "session")
            .await;
        plugins.shutdown_all().await;

        assert_eq!(recorded(root, "reader"), Some(json!({ "aborted": true })));
        // Storage is the only capability kept, and it must still be declared.
        assert_eq!(recorded(root, "no-storage"), None);
        // A notification is view-only: declared fs and later steps never run.
        assert!(!root.join("leak.txt").exists());
        assert_eq!(recorded(root, "writer"), None);
    }

    #[tokio::test]
    async fn guests_can_only_publish_exact_names_in_their_own_namespace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut plugins = recorders(
            root,
            &[(
                "reader",
                json!({ "events": ["plugin.emitter.ready"], "storage": true }),
                record_last(),
            )],
        )
        .await;
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({
                "tools": [{ "name": "emit_ready" }, { "name": "emit_undeclared" }]
            })
            .to_string(),
        );
        for (tool, event) in [
            ("emit_ready", "plugin.emitter.ready"),
            ("emit_undeclared", "plugin.emitter.ready.extra"),
        ] {
            spec.tools.insert(
                tool.into(),
                ScriptedAction::HostCallService {
                    service: "vanora:host".into(),
                    method: "publish".into(),
                    payload_json: json!({ "name": event, "payload": { "count": 42 } }).to_string(),
                },
            );
        }
        fs::write(
            root.join("plugin.wasm"),
            build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        let manifest = |name: &str| -> PluginManifest {
            serde_json::from_value(json!({
                "apiVersion": 2,
                "id": "emitter",
                "version": "1.0.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
                "permissions": { "publish": [name] },
            }))
            .unwrap()
        };
        for name in [
            "im.message.received",
            "plugin.emitter2.ready",
            "plugin.emitter.*",
        ] {
            let error = plugins
                .load_plugin(manifest(name), root.to_owned())
                .await
                .unwrap_err();
            assert_eq!(error.code, PluginErrorCode::InvalidManifest, "{name}");
        }

        plugins
            .load_plugin(manifest("plugin.emitter.ready"), root.to_owned())
            .await
            .unwrap();
        plugins
            .execute_tool_with_actions("emit_ready", json!({}), root, "s", None)
            .await
            .unwrap();
        let denied = plugins
            .execute_tool_with_actions("emit_undeclared", json!({}), root, "s", None)
            .await
            .err()
            .expect("an undeclared name must be rejected");
        assert_eq!(denied.code, PluginErrorCode::PermissionDenied);
        plugins.shutdown_all().await;

        assert_eq!(recorded(root, "reader"), Some(json!({ "count": 42 })));
    }

    #[tokio::test]
    async fn im_notifies_only_consented_subscribers_of_ordinary_authorized_messages() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let subscription = json!({ "events": ["im.message.received"], "storage": true });
        let plugins = recorders(
            root,
            &[
                ("reader", subscription.clone(), record_last()),
                ("no-consent", subscription, record_last()),
                (
                    "other",
                    json!({ "events": ["im.message"], "storage": true }),
                    record_last(),
                ),
            ],
        )
        .await;
        let state = root.join("state.sqlite");
        State::open(&state)
            .unwrap()
            .mark_seen("test", "replay")
            .unwrap();
        // No agentService: observation must not depend on prompt delivery, and
        // the server URL stays unreachable so no prompt can be accepted.
        let config = serde_json::from_value(json!({
            "server": { "url": "http://127.0.0.1:0", "token": "test" },
            "owners": ["test:owner"],
            "state": state,
            "channels": [{
                "name": "test",
                "adapter": "echo",
                "eventPlugins": ["reader", "other"],
            }],
            "groups": [{
                "channel": "test",
                "chatId": "room",
                "members": [{ "senderId": "viewer", "name": "Viewer", "role": "view" }],
            }],
        }))
        .unwrap();
        let (channel, _) = Channel::accepting(Capabilities::minimal(4096), root.to_owned());
        let plugins = Arc::new(plugins);
        let bridge = Bridge::start_with_plugins(config, vec![channel], Some(plugins.clone()))
            .await
            .unwrap();
        for (sender, event_id, text) in [
            ("owner", "platform-id", "hello"),
            ("owner", "replay", "duplicate"),
            ("stranger", "unauthorized", "unknown sender"),
            ("viewer", "view-only", "view only"),
            ("owner", "shortcut", "no approval in chat"),
        ] {
            let text = match event_id {
                "shortcut" => format!("/chat {text}"),
                _ => text.to_owned(),
            };
            bridge
                .ingest(InboundRecord {
                    channel: "test".into(),
                    record: AdapterRecord::Message(Box::new(MessageEvent {
                        event_id: event_id.into(),
                        chat: ChatRef {
                            id: "room".into(),
                            thread_id: None,
                            kind: ChatKind::Group,
                            title: None,
                        },
                        sender: Sender {
                            id: sender.into(),
                            name: None,
                            is_bot: false,
                            dm_chat: None,
                        },
                        message_id: None,
                        text,
                        attachments: Vec::new(),
                        reply_to: None,
                        mention: true,
                        timestamp_ms: 0,
                        chat_capabilities: None,
                    })),
                })
                .await
                .unwrap();
        }
        bridge.stop().await;
        plugins.shutdown_all().await;

        let message = recorded(root, "reader").expect("the authorized message");
        assert_eq!(message["text"], "hello");
        assert!(message["owner"].as_bool().unwrap());
        assert_eq!(message["group"].as_bool(), Some(true));
        let event_id = message["eventId"].as_str().unwrap();
        assert!(!event_id.is_empty() && !event_id.contains("platform-id"));
        // Consent is per channel and subscription names are exact.
        assert_eq!(recorded(root, "no-consent"), None);
        assert_eq!(recorded(root, "other"), None);
    }
}
