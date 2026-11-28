//! QuickJS frontend callbacks exchange typed data with the application.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use rquickjs::{CatchResultExt, Context, Function, Object, Runtime};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use vanora_core::plugins::{PluginId, PluginTuiEntry, SessionAccess};

const CALLBACK_BUDGET: Duration = Duration::from_millis(40);
const SETUP_BUDGET: Duration = Duration::from_millis(200);
const MAX_JSON_BYTES: usize = 256 * 1024;
const MAX_TEXT_BYTES: usize = 8 * 1024;
const MAX_LABEL_BYTES: usize = 512;
const MAX_ITEMS: usize = 1024;
const MAX_CONTROLS: usize = 32;
const MAX_REQUESTS: usize = 8;
const PRELUDE: &str = include_str!("script.js");
const CALL: &str = "__vanoraTuiCallback";

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Command {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub has_completion: bool,
}

#[derive(Deserialize)]
pub(super) struct Completion {
    pub value: String,
    pub label: Option<String>,
    pub description: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Effect {
    pub panel: Option<PanelView>,
    #[serde(deserialize_with = "present_json")]
    pub state: Option<Value>,
    pub requests: Vec<Request>,
    pub close: bool,
    pub status: Option<String>,
}

fn present_json<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum PluginBlockedKind {
    Permission,
    Question,
    Login,
}

#[derive(Deserialize)]
pub(super) struct PanelView {
    pub title: String,
    pub controls: Vec<Control>,
    pub focus: Option<String>,
    #[serde(default, rename = "blockedKind")]
    pub blocked_kind: Option<PluginBlockedKind>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum Control {
    Text {
        text: String,
    },
    Input {
        id: String,
        #[serde(default)]
        label: String,
        #[serde(default)]
        value: String,
    },
    List {
        id: String,
        items: Vec<ListItem>,
        selected: Option<usize>,
    },
}

#[derive(Deserialize)]
pub(super) struct ListItem {
    pub id: String,
    pub label: String,
}

#[derive(Deserialize)]
pub(super) struct Request {
    pub id: String,
    pub component: Option<String>,
    pub operation: Operation,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Operation {
    ListSessions,
    GetSession,
}

pub(super) struct Script {
    pub plugin: PluginId,
    commands: Vec<Command>,
    session_access: SessionAccess,
    clock: CallClock,
    // Drop the context before its runtime.
    context: Context,
    _runtime: Runtime,
}

struct CallClock {
    origin: Instant,
    deadline_ms: Arc<AtomicU64>,
}

impl CallClock {
    fn start(budget: Duration) -> Self {
        Self {
            origin: Instant::now(),
            deadline_ms: Arc::new(AtomicU64::new(budget.as_millis() as u64)),
        }
    }

    fn reset(&self, budget: Duration) {
        let deadline = self
            .origin
            .elapsed()
            .as_millis()
            .saturating_add(budget.as_millis());
        self.deadline_ms.store(deadline as u64, Ordering::Relaxed);
    }

    fn expired(&self) -> bool {
        self.origin.elapsed().as_millis() >= self.deadline_ms.load(Ordering::Relaxed).into()
    }
}

impl Script {
    pub(super) fn load(entry: PluginTuiEntry) -> Result<Self> {
        let result = Self::initialize(&entry.source);
        let (context, runtime, clock, commands) =
            result.with_context(|| format!("load TUI plugin {}", entry.plugin))?;
        Ok(Self {
            plugin: entry.plugin,
            commands,
            session_access: entry.session_access,
            clock,
            context,
            _runtime: runtime,
        })
    }

    fn initialize(source: &str) -> Result<(Context, Runtime, CallClock, Vec<Command>)> {
        let runtime = Runtime::new().context("create TUI plugin runtime")?;
        runtime.set_memory_limit(16 * 1024 * 1024);
        runtime.set_max_stack_size(512 * 1024);
        let clock = CallClock::start(SETUP_BUDGET);
        let origin = clock.origin;
        let deadline_ms = Arc::clone(&clock.deadline_ms);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            origin.elapsed().as_millis() >= deadline_ms.load(Ordering::Relaxed).into()
        })));
        let context = Context::full(&runtime).context("create TUI plugin context")?;
        let commands = context.with(|ctx| {
            let result = (|| {
                let prelude: Object = ctx.eval(PRELUDE)?;
                let init: Function = prelude.get("init")?;
                let call: Function = prelude.get("call")?;
                let wrapped = format!(
                    "(function() {{\n'use strict';\nconst module = {{ exports: {{}} }};\n\
                    (function(module, exports) {{\n{source}\n}})(module, module.exports);\n\
                    return module.exports;\n}})()"
                );
                let setup: rquickjs::Value = ctx.eval(wrapped)?;
                let encoded: String = init.call((setup,))?;
                ctx.globals().set(CALL, call)?;
                Ok(encoded)
            })();
            let encoded = result
                .catch(&ctx)
                .map_err(|error| anyhow::anyhow!("{error}"));
            ensure!(!clock.expired(), "TUI setup exceeded its time budget");
            decode(&encoded?)
        })?;
        Ok((context, runtime, clock, commands))
    }

    pub(super) fn commands(&self) -> &[Command] {
        &self.commands
    }

    pub(super) fn execute(&self, name: &str, args: &str, context: &Value) -> Result<Effect> {
        self.effect("execute", name, &json!(args), context)
    }

    pub(super) fn complete(
        &self,
        name: &str,
        preceding: &str,
        prefix: &str,
        context: &Value,
    ) -> Result<Vec<Completion>> {
        let completion: Vec<Completion> = self.invoke(
            "complete",
            name,
            &json!({ "preceding": preceding, "prefix": prefix }),
            context,
        )?;
        ensure!(completion.len() <= 256, "too many TUI argument completions");
        for item in &completion {
            ensure!(
                !item.value.is_empty()
                    && item.value.len() <= MAX_LABEL_BYTES
                    && !item.value.chars().any(char::is_control)
                    && fits(item.label.as_deref(), MAX_LABEL_BYTES)
                    && fits(item.description.as_deref(), MAX_LABEL_BYTES),
                "invalid TUI argument completion"
            );
        }
        Ok(completion)
    }

    pub(super) fn event(
        &self,
        name: &str,
        event: &Value,
        context: &Value,
        state: &Value,
    ) -> Result<Effect> {
        self.effect(
            "event",
            name,
            &json!({ "event": event, "state": state }),
            context,
        )
    }

    fn effect(&self, kind: &str, name: &str, payload: &Value, context: &Value) -> Result<Effect> {
        let effect: Effect = self.invoke(kind, name, payload, context)?;
        effect.validate(self.session_access)?;
        Ok(effect)
    }

    fn invoke<T: DeserializeOwned>(
        &self,
        kind: &str,
        name: &str,
        payload: &Value,
        context: &Value,
    ) -> Result<T> {
        let payload = serde_json::to_string(payload)?;
        let context = serde_json::to_string(context)?;
        ensure!(
            payload.len() <= MAX_JSON_BYTES && context.len() <= MAX_JSON_BYTES,
            "TUI plugin callback input exceeds its size limit"
        );
        self.context
            .with(|ctx| {
                self.clock.reset(CALLBACK_BUDGET);
                let result = (|| {
                    let call: Function = ctx.globals().get(CALL)?;
                    call.call::<_, String>((kind, name, payload, context))
                })();
                let encoded = result.catch(&ctx).map_err(|error| {
                    let message = error.to_string();
                    anyhow::anyhow!(
                        "{}",
                        message.chars().take(MAX_LABEL_BYTES).collect::<String>()
                    )
                });
                ensure!(
                    !self.clock.expired(),
                    "TUI callback exceeded its time budget"
                );
                decode(&encoded?)
            })
            .with_context(|| format!("TUI plugin {} /{name} {kind}", self.plugin))
    }
}

fn decode<T: DeserializeOwned>(encoded: &str) -> Result<T> {
    ensure!(
        encoded.len() <= MAX_JSON_BYTES,
        "TUI callback response exceeds its size limit"
    );
    serde_json::from_str(encoded).context("invalid TUI callback response")
}

fn fits(value: Option<&str>, bytes: usize) -> bool {
    value.is_none_or(|value| value.len() <= bytes)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

impl Effect {
    fn validate(&self, session_access: SessionAccess) -> Result<()> {
        ensure!(
            fits(self.status.as_deref(), MAX_LABEL_BYTES),
            "TUI status is too long"
        );
        ensure!(
            self.requests.len() <= MAX_REQUESTS,
            "too many TUI operation requests"
        );
        let mut requests = HashSet::new();
        for request in &self.requests {
            ensure!(
                valid_id(&request.id)
                    && requests.insert(request.id.as_str())
                    && request.component.as_deref().is_none_or(valid_id),
                "TUI operation request IDs must be valid and unique per callback"
            );
            if session_access != SessionAccess::Read {
                bail!("TUI session operations require permissions.session = \"read\"");
            }
        }
        if let Some(panel) = &self.panel {
            panel.validate()?;
        }
        Ok(())
    }
}

impl PanelView {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.title.len() <= MAX_LABEL_BYTES && self.controls.len() <= MAX_CONTROLS,
            "TUI panel title or control count exceeds its limit"
        );
        let mut ids = HashSet::new();
        for control in &self.controls {
            match control {
                Control::Text { text } => {
                    ensure!(text.len() <= MAX_TEXT_BYTES, "TUI panel text is too long");
                }
                Control::Input { id, label, value } => {
                    ensure!(
                        valid_id(id)
                            && ids.insert(id.as_str())
                            && label.len() <= MAX_LABEL_BYTES
                            && value.len() <= MAX_TEXT_BYTES,
                        "invalid TUI input control"
                    );
                }
                Control::List {
                    id,
                    items,
                    selected,
                } => {
                    ensure!(
                        valid_id(id)
                            && ids.insert(id.as_str())
                            && items.len() <= MAX_ITEMS
                            && selected.is_none_or(|index| index < items.len()),
                        "invalid TUI list control"
                    );
                    let mut item_ids = HashSet::new();
                    ensure!(
                        items.iter().all(|item| valid_id(&item.id)
                            && item_ids.insert(item.id.as_str())
                            && item.label.len() <= MAX_LABEL_BYTES),
                        "TUI list item IDs must be valid and unique"
                    );
                }
            }
        }
        ensure!(
            self.focus.as_deref().is_none_or(|id| ids.contains(id)),
            "TUI focus must name a list or input control"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(source: &str, session_access: SessionAccess) -> Script {
        Script::load(PluginTuiEntry {
            plugin: PluginId::from("test"),
            source: source.to_owned(),
            session_access,
        })
        .unwrap()
    }

    #[test]
    fn demo_registers_filters_and_handles_panel_events() {
        let demo = load(
            include_str!("../../../vanora-tui-sdk/plugins/examples/plugin-demo/tui.js"),
            SessionAccess::Read,
        );
        let context = json!({ "host": "office", "sessionId": "session-a" });
        let command = &demo.commands()[0];
        assert_eq!(command.name, "plugin-demo");
        assert!(command.has_completion);
        let name = &command.name;
        let completions = demo.complete(name, "", "br", &context).unwrap();
        assert_eq!(completions[0].value, "bravo");

        let opened = demo.execute(name, "", &context).unwrap();
        assert_eq!(opened.panel.unwrap().title, "Plugin demo");
        assert_eq!(opened.requests[0].id, "current-session");
        let event = json!({ "kind": "change", "id": "filter", "value": "br" });
        let filtered = demo
            .event(name, &event, &context, &opened.state.unwrap())
            .unwrap();
        let view = filtered.panel.unwrap();
        let Some(Control::List { items, .. }) = view.controls.last() else {
            panic!("expected a list");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "bravo");

        let event = json!({ "kind": "submit", "id": "filter", "value": "br" });
        let detail = demo
            .event(name, &event, &context, &filtered.state.unwrap())
            .unwrap();
        assert_eq!(detail.panel.unwrap().title, "Plugin demo · Details");
        let event = json!({
            "kind": "result", "id": "current-session", "ok": true,
            "value": { "id": "session-a", "name": "A session" }
        });
        let detail = demo
            .event(name, &event, &context, &detail.state.unwrap())
            .unwrap();
        assert_eq!(
            detail.state.as_ref().unwrap()["sessionStatus"],
            "Session data loaded · session-a\nSession name: A session"
        );
        let event = json!({ "kind": "cancel" });
        let back = demo
            .event(name, &event, &context, &detail.state.unwrap())
            .unwrap();
        assert_eq!(back.panel.unwrap().title, "Plugin demo");
        assert!(
            demo.event(name, &event, &context, &back.state.unwrap())
                .unwrap()
                .close
        );
    }

    #[test]
    fn timed_out_callback_leaves_following_callbacks_usable() {
        let script = load(
            r#"
            module.exports = (api) => api.registerCommand("sometimes", {
              argumentHint: "[input]",
              handler(args) {
                if (args === "loop") while (true) {}
                return { status: args };
              }
            });
            "#,
            SessionAccess::None,
        );
        let Err(error) = script.execute("sometimes", "loop", &Value::Null) else {
            panic!("expected a callback timeout");
        };
        assert!(format!("{error:#}").contains("time budget"));
        let effect = script.execute("sometimes", "done", &Value::Null).unwrap();
        assert_eq!(effect.status.as_deref(), Some("done"));
    }

    #[test]
    fn session_requests_require_manifest_permission() {
        let script = load(
            r#"
            module.exports = (api) => api.registerCommand("private", {
              handler() {
                return { requests: [{ id: "test", operation: "listSessions" }] };
              }
            });
            "#,
            SessionAccess::None,
        );
        let Err(error) = script.execute("private", "", &Value::Null) else {
            panic!("expected a permission error");
        };
        assert!(error.to_string().contains("permissions.session"));
    }

    #[test]
    fn panel_view_parses_optional_blocked_kind() {
        let script = load(
            r#"
            module.exports = (api) => api.registerCommand("approve", {
              handler() {
                return {
                  panel: {
                    title: "Approve deploy",
                    blockedKind: "permission",
                    controls: [{ kind: "text", text: "Continue?" }]
                  }
                };
              }
            });
            "#,
            SessionAccess::None,
        );
        let effect = script.execute("approve", "", &Value::Null).unwrap();
        let panel = effect.panel.expect("panel");
        assert_eq!(panel.title, "Approve deploy");
        assert_eq!(panel.blocked_kind, Some(PluginBlockedKind::Permission));
    }
}
