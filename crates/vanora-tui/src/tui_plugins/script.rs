//! WebAssembly Component Model frontend callbacks exchange typed data with the TUI.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use vanora_core::runtime::plugins::{PluginId, PluginTuiWasmEntry, SessionAccess};
use vanora_core::wasm_host::{
    SessionCtx, WasmCallTimeouts, WasmError, WasmErrorCode, WasmPluginHost, WasmPluginHostConfig,
};

const CALLBACK_BUDGET: Duration = Duration::from_millis(40);
const SETUP_BUDGET: Duration = Duration::from_millis(500);
const MAX_JSON_BYTES: usize = 256 * 1024;
pub(super) const MAX_TEXT_BYTES: usize = 8 * 1024;
const MAX_DRAFT_BYTES: usize = 64 * 1024;
const MAX_LABEL_BYTES: usize = 512;
const MAX_ITEMS: usize = 1024;
const MAX_WIDGET_DEPTH: usize = 8;
const MAX_WIDGET_NODES: usize = 256;
const MAX_REQUESTS: usize = 8;
const MAX_COMMANDS: usize = 64;
const MAX_COMMAND_NAME_BYTES: usize = 64;
const MAX_SERVICE_NAME_BYTES: usize = 128;
const MAX_CHANNEL_NAME_BYTES: usize = 256;
const MAX_BINDING_CHANNELS: usize = 128;
const MAX_TEST_MESSAGE_BYTES: usize = 2 * 1024;
const DEFAULT_RECENT_MESSAGES_LIMIT: usize = 20;
pub(super) const MAX_RECENT_MESSAGES_LIMIT: usize = 50;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Command {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub has_completion: bool,
    #[serde(default)]
    pub settings_label: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Completion {
    pub value: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CompletionResponse {
    Items(Vec<Completion>),
    Envelope { completions: Vec<Completion> },
}

#[derive(Default)]
pub(super) struct Effect {
    pub panel: Option<PanelView>,
    pub state: Option<Value>,
    pub requests: Vec<Request>,
    pub draft_insert: Option<String>,
    pub close: bool,
    pub status: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawEffect {
    panel: Option<PanelView>,
    view: Option<PanelView>,
    #[serde(deserialize_with = "present_json")]
    state: Option<Value>,
    requests: Vec<RawRequest>,
    effects: Vec<RawEffectItem>,
    draft_insert: Option<String>,
    close: bool,
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawEffectItem {
    Tagged(TaggedEffectItem),
    Request(RawRequest),
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum TaggedEffectItem {
    #[serde(rename = "draft.insert", alias = "draftInsert")]
    DraftInsert { text: String },
    #[serde(rename = "query", alias = "request")]
    Query(RawRequest),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRequest {
    id: String,
    #[serde(default)]
    component: Option<String>,
    operation: OperationKind,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum OperationKind {
    ListSessions,
    GetSession,
    RecentMessages,
    PluginSetup,
    PluginApply,
    TestMessage,
}

/// Bindings accepted by `pluginApply`.
///
/// Deliberately a plain service name plus channel names: credentials,
/// executables, and filesystem paths are never part of an operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OperationBindings {
    pub(crate) service: String,
    pub(crate) channels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawBindings {
    service: String,
    channels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPluginApply {
    config: Value,
    #[serde(default)]
    bindings: Option<RawBindings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawTestMessage {
    service: String,
    text: String,
}

impl RawRequest {
    fn into_request(self) -> Result<Request> {
        let operation = match self.operation {
            OperationKind::ListSessions => Operation::ListSessions,
            OperationKind::GetSession => Operation::GetSession,
            OperationKind::RecentMessages => Operation::RecentMessages {
                limit: self
                    .limit
                    .unwrap_or(DEFAULT_RECENT_MESSAGES_LIMIT)
                    .min(MAX_RECENT_MESSAGES_LIMIT),
            },
            OperationKind::PluginSetup => {
                ensure!(
                    self.limit.is_none() && self.params.is_none_or(|params| params.is_null()),
                    "pluginSetup does not accept params or limit"
                );
                Operation::PluginSetup
            }
            OperationKind::PluginApply => {
                ensure!(self.limit.is_none(), "pluginApply does not accept a limit");
                let params = self.params.context("pluginApply requires params")?;
                let params: RawPluginApply =
                    serde_json::from_value(params).context("invalid pluginApply params")?;
                ensure!(
                    !params.config.is_null(),
                    "pluginApply config must not be null"
                );
                ensure!(
                    serde_json::to_string(&params.config)
                        .is_ok_and(|encoded| encoded.len() <= MAX_JSON_BYTES),
                    "pluginApply config exceeds its size limit"
                );
                let bindings = params
                    .bindings
                    .map(|bindings| -> Result<OperationBindings> {
                        ensure!(
                            valid_service_name(&bindings.service),
                            "invalid pluginApply bindings service"
                        );
                        ensure!(
                            bindings.channels.len() <= MAX_BINDING_CHANNELS,
                            "too many pluginApply binding channels"
                        );
                        ensure!(
                            bindings
                                .channels
                                .iter()
                                .all(|name| valid_channel_name(name)),
                            "invalid pluginApply binding channel"
                        );
                        Ok(OperationBindings {
                            service: bindings.service,
                            channels: bindings.channels,
                        })
                    })
                    .transpose()?;
                Operation::PluginApply {
                    config: params.config,
                    bindings,
                }
            }
            OperationKind::TestMessage => {
                ensure!(self.limit.is_none(), "testMessage does not accept a limit");
                let params = self.params.context("testMessage requires params")?;
                let params: RawTestMessage =
                    serde_json::from_value(params).context("invalid testMessage params")?;
                ensure!(
                    valid_service_name(&params.service),
                    "invalid testMessage service"
                );
                ensure!(
                    !params.text.trim().is_empty()
                        && params.text.len() <= MAX_TEST_MESSAGE_BYTES
                        && !params.text.chars().any(|ch| {
                            (ch.is_control() && !matches!(ch, '\n' | '\t' | '\r')) || ch == '\0'
                        }),
                    "invalid testMessage text"
                );
                Operation::TestMessage {
                    service: params.service,
                    text: params.text,
                }
            }
        };
        Ok(Request {
            id: self.id,
            component: self.component,
            operation,
        })
    }
}

fn valid_service_name(service: &str) -> bool {
    (1..=MAX_SERVICE_NAME_BYTES).contains(&service.len())
        && service
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'-' | b'_'))
}

fn valid_channel_name(name: &str) -> bool {
    (1..=MAX_CHANNEL_NAME_BYTES).contains(&name.len()) && !name.chars().any(char::is_control)
}

impl RawEffect {
    fn into_effect(self) -> Result<Effect> {
        ensure!(
            !(self.panel.is_some() && self.view.is_some()),
            "TUI callback cannot set both panel and view"
        );
        let mut requests: Vec<Request> = self
            .requests
            .into_iter()
            .map(RawRequest::into_request)
            .collect::<Result<_>>()?;
        let mut draft_parts: Vec<String> = self.draft_insert.into_iter().collect();
        for item in self.effects {
            match item {
                RawEffectItem::Tagged(TaggedEffectItem::DraftInsert { text }) => {
                    draft_parts.push(text);
                }
                RawEffectItem::Tagged(TaggedEffectItem::Query(req))
                | RawEffectItem::Request(req) => {
                    requests.push(req.into_request()?);
                }
            }
        }
        let draft_insert = if draft_parts.is_empty() {
            None
        } else {
            Some(draft_parts.concat())
        };
        Ok(Effect {
            panel: self.panel.or(self.view),
            state: self.state,
            requests,
            draft_insert,
            close: self.close,
            status: self.status,
        })
    }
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) enum Presentation {
    #[default]
    Popup,
    Settings,
}

#[derive(Debug, Deserialize)]
pub(super) struct PanelView {
    pub title: String,
    #[serde(default)]
    pub presentation: Presentation,
    #[serde(default, alias = "children")]
    pub controls: Vec<Control>,
    #[serde(default)]
    pub focus: Option<String>,
    #[serde(default, rename = "blockedKind")]
    pub blocked_kind: Option<PluginBlockedKind>,
}

#[derive(Debug, Deserialize)]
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
        #[serde(default)]
        selected: Option<usize>,
    },
    Row {
        #[serde(default, alias = "controls")]
        children: Vec<Control>,
    },
    Column {
        #[serde(default, alias = "controls")]
        children: Vec<Control>,
    },
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ListItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) id: String,
    pub(crate) component: Option<String>,
    pub(crate) operation: Operation,
}

#[derive(Debug)]
pub(crate) enum Operation {
    ListSessions,
    GetSession,
    RecentMessages {
        limit: usize,
    },
    PluginSetup,
    PluginApply {
        config: Value,
        bindings: Option<OperationBindings>,
    },
    TestMessage {
        service: String,
        text: String,
    },
}

impl Operation {
    /// Whether the operation changes host state (plugin configuration, IM
    /// bindings, or the chat accounts behind them).
    pub(crate) fn mutates_host(&self) -> bool {
        matches!(self, Self::PluginApply { .. } | Self::TestMessage { .. })
    }

    /// Host mutations run only for a direct user action in an open panel.
    /// Results delivered from a background request never mutate the host.
    pub(crate) fn ensure_user_initiated(&self, user_initiated: bool) -> Result<()> {
        if self.mutates_host() && !user_initiated {
            bail!("TUI plugin host changes are only allowed during direct user interaction");
        }
        Ok(())
    }

    fn needs_session_access(&self) -> bool {
        matches!(
            self,
            Self::ListSessions | Self::GetSession | Self::RecentMessages { .. }
        )
    }

    /// Mutations may have to start the local Core or reload its plugins.
    pub(crate) fn timeout(&self) -> Duration {
        if self.mutates_host() {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(15)
        }
    }
}

#[cfg(test)]
impl Request {
    pub(crate) fn parse_for_test(value: Value) -> Result<Self> {
        serde_json::from_value::<RawRequest>(value)?.into_request()
    }
}

pub(super) struct Script {
    pub plugin: PluginId,
    commands: Vec<Command>,
    session_access: SessionAccess,
    tui_permissions: HashSet<String>,
    host: Option<WasmPluginHost>,
}

impl Script {
    pub(super) fn load(entry: PluginTuiWasmEntry) -> Result<Self> {
        let config = WasmPluginHostConfig::for_tui(entry.plugin.to_string())
            .with_config_json(entry.config_json.clone())
            .with_timeouts(WasmCallTimeouts {
                tui: CALLBACK_BUDGET,
                lifecycle: SETUP_BUDGET,
                ..WasmCallTimeouts::default()
            });
        let host = WasmPluginHost::load(&entry.wasm_bytes, entry.cache_dir.as_deref(), config)
            .map_err(format_wasm_error)
            .with_context(|| format!("load TUI plugin {}", entry.plugin))?;
        let raw_activation = host
            .activate_sync(&entry.config_json)
            .map_err(format_wasm_error)
            .with_context(|| format!("activate TUI plugin {}", entry.plugin))?;
        let commands = parse_activation_commands(&raw_activation)
            .with_context(|| format!("register TUI commands for {}", entry.plugin))?;
        Ok(Self {
            plugin: entry.plugin,
            commands,
            session_access: entry.session_access,
            tui_permissions: entry.tui_permissions.into_iter().collect(),
            host: Some(host),
        })
    }

    pub(super) fn commands(&self) -> &[Command] {
        &self.commands
    }

    fn host(&self) -> Result<&WasmPluginHost> {
        self.host
            .as_ref()
            .context("TUI plugin host has been shut down")
    }

    pub(super) fn execute(&self, name: &str, args: &str, ctx: &SessionCtx) -> Result<Effect> {
        ensure!(
            args.len() <= MAX_JSON_BYTES,
            "TUI plugin callback input exceeds its size limit"
        );
        let encoded = self
            .host()?
            .tui_init_sync(name, args, ctx)
            .map_err(format_wasm_error)
            .with_context(|| format!("TUI plugin {} /{name} init", self.plugin))?;
        let raw: RawEffect =
            decode(&encoded).with_context(|| format!("TUI plugin {} /{name} init", self.plugin))?;
        let effect = raw.into_effect()?;
        effect.validate(ValidationContext {
            session_access: self.session_access,
            tui_permissions: &self.tui_permissions,
            view_only: ctx.view_only,
            user_initiated: true,
        })?;
        Ok(effect)
    }

    pub(super) fn complete(
        &self,
        name: &str,
        preceding: &str,
        prefix: &str,
        ctx: &SessionCtx,
    ) -> Result<Vec<Completion>> {
        let event_json = serde_json::to_string(&json!({
            "kind": "complete",
            "prefix": prefix,
            "preceding": preceding,
        }))?;
        ensure!(
            event_json.len() <= MAX_JSON_BYTES,
            "TUI plugin callback input exceeds its size limit"
        );
        let encoded = self
            .host()?
            .tui_update_sync(name, &event_json, "null", ctx)
            .map_err(format_wasm_error)
            .with_context(|| format!("TUI plugin {} /{name} complete", self.plugin))?;
        let parsed: CompletionResponse = decode(&encoded)
            .with_context(|| format!("TUI plugin {} /{name} complete", self.plugin))?;
        let completion = match parsed {
            CompletionResponse::Items(items) => items,
            CompletionResponse::Envelope { completions } => completions,
        };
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
        state: &Value,
        ctx: &SessionCtx,
        user_initiated: bool,
    ) -> Result<Effect> {
        let event_json = serde_json::to_string(event)?;
        let state_json = serde_json::to_string(state)?;
        ensure!(
            event_json.len() <= MAX_JSON_BYTES && state_json.len() <= MAX_JSON_BYTES,
            "TUI plugin callback input exceeds its size limit"
        );
        let encoded = self
            .host()?
            .tui_update_sync(name, &event_json, &state_json, ctx)
            .map_err(format_wasm_error)
            .with_context(|| format!("TUI plugin {} /{name} update", self.plugin))?;
        let raw: RawEffect = decode(&encoded)
            .with_context(|| format!("TUI plugin {} /{name} update", self.plugin))?;
        let effect = raw.into_effect()?;
        effect.validate(ValidationContext {
            session_access: self.session_access,
            tui_permissions: &self.tui_permissions,
            view_only: ctx.view_only,
            user_initiated,
        })?;
        Ok(effect)
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        if let Some(mut host) = self.host.take()
            && host.is_healthy()
        {
            let _ = host.shutdown_sync();
        }
    }
}

fn format_wasm_error(error: WasmError) -> anyhow::Error {
    let detail: String = error.message.chars().take(MAX_LABEL_BYTES).collect();
    match error.code {
        WasmErrorCode::Timeout => {
            anyhow::anyhow!("TUI callback exceeded its time budget ({detail})")
        }
        code => anyhow::anyhow!("{code}: {detail}"),
    }
}

fn parse_activation_commands(encoded: &str) -> Result<Vec<Command>> {
    let value: Value = decode(encoded)?;
    let raw_commands = match value {
        Value::Array(_) => serde_json::from_value::<Vec<Command>>(value)
            .context("invalid TUI command registration list")?,
        Value::Object(mut map) => {
            let list = map
                .remove("tuiCommands")
                .filter(|v| !v.is_null())
                .or_else(|| map.remove("commands").filter(|v| !v.is_null()));
            match list {
                Some(items) => serde_json::from_value::<Vec<Command>>(items)
                    .context("invalid TUI command registration list")?,
                None => Vec::new(),
            }
        }
        _ => bail!("TUI activation payload must be a JSON object or array"),
    };
    ensure!(
        raw_commands.len() <= MAX_COMMANDS,
        "TUI plugin registers more than {MAX_COMMANDS} commands"
    );
    let mut seen = HashSet::new();
    for command in &raw_commands {
        ensure!(
            valid_command_name(&command.name),
            "invalid TUI command name {:?}",
            command.name
        );
        ensure!(
            seen.insert(command.name.as_str()),
            "duplicate TUI command /{}",
            command.name
        );
        ensure!(
            command.description.len() <= MAX_LABEL_BYTES
                && fits(command.argument_hint.as_deref(), MAX_LABEL_BYTES)
                && command.settings_label.as_deref().is_none_or(|label| {
                    !label.trim().is_empty()
                        && label.len() <= MAX_LABEL_BYTES
                        && !label.chars().any(char::is_control)
                }),
            "TUI command metadata exceeds its size limit"
        );
    }
    Ok(raw_commands)
}

fn valid_command_name(name: &str) -> bool {
    (1..=MAX_COMMAND_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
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

struct ValidationContext<'a> {
    session_access: SessionAccess,
    tui_permissions: &'a HashSet<String>,
    view_only: bool,
    user_initiated: bool,
}

impl Effect {
    fn validate(&self, ctx: ValidationContext<'_>) -> Result<()> {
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
            request
                .operation
                .ensure_user_initiated(ctx.user_initiated)?;
            if request.operation.mutates_host() && ctx.view_only {
                bail!("TUI plugin host changes are unavailable in a view-only session");
            }
            if request.operation.needs_session_access() && ctx.session_access != SessionAccess::Read
            {
                bail!("TUI session operations require permissions.session = \"read\"");
            }
            if matches!(request.operation, Operation::RecentMessages { .. })
                && !ctx.tui_permissions.contains("session.recentMessages")
            {
                bail!("TUI recentMessages requires tui permission \"session.recentMessages\"");
            }
        }
        if let Some(draft) = &self.draft_insert {
            ensure!(
                draft.len() <= MAX_DRAFT_BYTES,
                "TUI draftInsert exceeds its size limit"
            );
            if !ctx.tui_permissions.contains("draft.insert") {
                bail!("TUI draftInsert requires tui permission \"draft.insert\"");
            }
            if ctx.view_only {
                bail!("TUI draftInsert is unavailable in a view-only session");
            }
            if !ctx.user_initiated {
                bail!("TUI draftInsert is only allowed during direct user interaction");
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
            self.title.len() <= MAX_LABEL_BYTES,
            "TUI panel title exceeds its limit"
        );
        let mut ids = HashSet::new();
        let mut total_nodes = 0usize;
        validate_controls(&self.controls, 1, &mut total_nodes, &mut ids)?;
        ensure!(
            self.focus.as_deref().is_none_or(|id| ids.contains(id)),
            "TUI focus must name a list or input control"
        );
        Ok(())
    }
}

fn validate_controls<'a>(
    controls: &'a [Control],
    depth: usize,
    total_nodes: &mut usize,
    ids: &mut HashSet<&'a str>,
) -> Result<()> {
    ensure!(
        depth <= MAX_WIDGET_DEPTH,
        "TUI widget tree depth exceeds maximum of {MAX_WIDGET_DEPTH}"
    );
    for control in controls {
        *total_nodes += 1;
        ensure!(
            *total_nodes <= MAX_WIDGET_NODES,
            "TUI widget tree node count exceeds maximum of {MAX_WIDGET_NODES}"
        );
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
                        && item.label.len() <= MAX_LABEL_BYTES
                        && fits(item.value.as_deref(), MAX_LABEL_BYTES)
                        && fits(item.description.as_deref(), MAX_TEXT_BYTES)),
                    "TUI list items must have valid and unique IDs and bounded text"
                );
            }
            Control::Row { children } | Control::Column { children } => {
                validate_controls(children, depth + 1, total_nodes, ids)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod test_wasm {
    use std::fmt::Write as _;

    use serde_json::Value;
    use vanora_core::wasm_host::component_builder::{
        ScriptedPluginSpec, build_json_scripted_component, compile_wat_component,
    };

    /// Reply action for a routed Wasm TUI fixture export.
    #[derive(Clone)]
    pub(in crate::tui_plugins) enum TuiReply {
        Json(Value),
        Raw(String),
        EchoEventAsState,
        InfiniteLoop,
    }

    /// Builder that compiles a real `vanora:plugin@2.0.0` `.wasm` component with
    /// substring-based routing on `tui-init` (`args`) and `tui-update` (`event_json`, `state_json`).
    #[derive(Default)]
    pub(in crate::tui_plugins) struct RoutedTuiComponent {
        activate_json: String,
        init_panel_routes: Vec<(String, TuiReply)>,
        init_routes: Vec<(String, TuiReply)>,
        default_init: Option<TuiReply>,
        update_routes: Vec<(String, Option<String>, TuiReply)>,
        default_update: Option<TuiReply>,
    }

    impl RoutedTuiComponent {
        pub(in crate::tui_plugins) fn new(activate: Value) -> Self {
            Self {
                activate_json: activate.to_string(),
                ..Self::default()
            }
        }

        pub(in crate::tui_plugins) fn on_init_panel(
            mut self,
            panel_eq: impl Into<String>,
            reply: TuiReply,
        ) -> Self {
            self.init_panel_routes.push((panel_eq.into(), reply));
            self
        }

        pub(in crate::tui_plugins) fn on_init_args(
            mut self,
            args_eq: impl Into<String>,
            reply: TuiReply,
        ) -> Self {
            self.init_routes.push((args_eq.into(), reply));
            self
        }

        pub(in crate::tui_plugins) fn on_init_default(mut self, reply: TuiReply) -> Self {
            self.default_init = Some(reply);
            self
        }

        pub(in crate::tui_plugins) fn on_update_event_contains(
            mut self,
            needle: impl Into<String>,
            reply: TuiReply,
        ) -> Self {
            self.update_routes.push((needle.into(), None, reply));
            self
        }

        pub(in crate::tui_plugins) fn on_update_default(mut self, reply: TuiReply) -> Self {
            self.default_update = Some(reply);
            self
        }

        pub(in crate::tui_plugins) fn build(&self) -> Vec<u8> {
            const RET_AREA: u32 = 64;
            const DATA_START: u32 = 256;

            let mut data = Vec::<u8>::new();
            let mut intern = |s: &str| -> (u32, u32) {
                if s.is_empty() {
                    return (DATA_START, 0);
                }
                let off = DATA_START + u32::try_from(data.len()).unwrap();
                let len = u32::try_from(s.len()).unwrap();
                data.extend_from_slice(s.as_bytes());
                (off, len)
            };

            let (act_p, act_l) = intern(&self.activate_json);
            let (state_pre_p, state_pre_l) = intern("{\"state\":");
            let (state_suf_p, state_suf_l) = intern("}");
            let emit_reply =
                |reply: &TuiReply, intern: &mut dyn FnMut(&str) -> (u32, u32)| -> String {
                    match reply {
                        TuiReply::Json(v) => {
                            let s = v.to_string();
                            let (p, l) = intern(&s);
                            format!("(call $write_ok (i32.const {p}) (i32.const {l}))")
                        }
                        TuiReply::Raw(s) => {
                            let (p, l) = intern(s);
                            format!("(call $write_ok (i32.const {p}) (i32.const {l}))")
                        }
                        TuiReply::EchoEventAsState => {
                            "(call $echo_event_state (local.get $ev_ptr) (local.get $ev_len))"
                                .to_owned()
                        }
                        TuiReply::InfiniteLoop => "(loop $spin (br $spin))".to_owned(),
                    }
                };

            let mut init_wat = String::new();
            for (expected_panel, reply) in &self.init_panel_routes {
                let (pp, pl) = intern(expected_panel);
                let body = emit_reply(reply, &mut intern);
                let _ = writeln!(
                    init_wat,
                    "      (if (call $streq (local.get $p_ptr) (local.get $p_len) (i32.const {pp}) (i32.const {pl}))\n\
                     \x20       (then {body} (br $done)))"
                );
            }
            for (expected_args, reply) in &self.init_routes {
                let (ap, al) = intern(expected_args);
                let body = emit_reply(reply, &mut intern);
                let _ = writeln!(
                    init_wat,
                    "      (if (call $streq (local.get $args_ptr) (local.get $args_len) (i32.const {ap}) (i32.const {al}))\n\
                     \x20       (then {body} (br $done)))"
                );
            }
            let default_init_wat = emit_reply(
                self.default_init
                    .as_ref()
                    .unwrap_or(&TuiReply::Raw("{}".to_owned())),
                &mut intern,
            );

            let mut update_wat = String::new();
            for (ev_needle, st_needle, reply) in &self.update_routes {
                let (ep, el) = intern(ev_needle);
                let cond = if let Some(st) = st_needle {
                    let (sp, sl) = intern(st);
                    format!(
                        "(i32.and (call $contains (local.get $ev_ptr) (local.get $ev_len) (i32.const {ep}) (i32.const {el})) \
                         (call $contains (local.get $st_ptr) (local.get $st_len) (i32.const {sp}) (i32.const {sl})))"
                    )
                } else {
                    format!(
                        "(call $contains (local.get $ev_ptr) (local.get $ev_len) (i32.const {ep}) (i32.const {el}))"
                    )
                };
                let body = emit_reply(reply, &mut intern);
                let _ = writeln!(
                    update_wat,
                    "      (if {cond}\n\
                     \x20       (then {body} (br $done)))"
                );
            }
            let default_update_wat = emit_reply(
                self.default_update
                    .as_ref()
                    .unwrap_or(&TuiReply::Raw("{}".to_owned())),
                &mut intern,
            );

            let (err_p, err_l) = intern("unsupported");
            let end = DATA_START + u32::try_from(data.len()).unwrap();
            let heap_base = (end + 65535).max(65536) & !65535;
            let pages = heap_base / 65536 + 1;
            let mut escaped = String::new();
            for &b in &data {
                let _ = write!(escaped, "\\{b:02x}");
            }

            let wat = format!(
                "(module\n\
                 \x20 (memory (export \"memory\") {pages})\n\
                 \x20 (global $heap (mut i32) (i32.const {heap_base}))\n\
                 \x20 (data (i32.const {DATA_START}) \"{escaped}\")\n\
                 \x20 (func $cabi_realloc (export \"cabi_realloc\") (param $op i32) (param $os i32) (param $al i32) (param $ns i32) (result i32)\n\
                 \x20   (local $p i32) (local $end i32) (local $cap i32)\n\
                 \x20   (local.set $p (i32.and (i32.add (global.get $heap) (i32.sub (local.get $al) (i32.const 1))) (i32.xor (i32.sub (local.get $al) (i32.const 1)) (i32.const -1))))\n\
                 \x20   (if (i32.eqz (local.get $ns)) (then (return (local.get $al))))\n\
                 \x20   (local.set $end (i32.add (local.get $p) (local.get $ns)))\n\
                 \x20   (local.set $cap (i32.shl (memory.size) (i32.const 16)))\n\
                 \x20   (if (i32.gt_u (local.get $end) (local.get $cap))\n\
                 \x20     (then (if (i32.eq (memory.grow (i32.shr_u (i32.add (i32.sub (local.get $end) (local.get $cap)) (i32.const 65535)) (i32.const 16))) (i32.const -1)) (then (unreachable)))))\n\
                 \x20   (global.set $heap (local.get $end))\n\
                 \x20   (local.get $p))\n\
                 \x20 (func $streq (param $p1 i32) (param $l1 i32) (param $p2 i32) (param $l2 i32) (result i32)\n\
                 \x20   (local $i i32)\n\
                 \x20   (if (i32.ne (local.get $l1) (local.get $l2)) (then (return (i32.const 0))))\n\
                 \x20   (block $d (loop $lp (br_if $d (i32.ge_u (local.get $i) (local.get $l1)))\n\
                 \x20     (if (i32.ne (i32.load8_u (i32.add (local.get $p1) (local.get $i))) (i32.load8_u (i32.add (local.get $p2) (local.get $i)))) (then (return (i32.const 0))))\n\
                 \x20     (local.set $i (i32.add (local.get $i) (i32.const 1))) (br $lp)))\n\
                 \x20   (i32.const 1))\n\
                 \x20 (func $contains (param $hp i32) (param $hl i32) (param $np i32) (param $nl i32) (result i32)\n\
                 \x20   (local $pos i32)\n\
                 \x20   (if (i32.eqz (local.get $nl)) (then (return (i32.const 1))))\n\
                 \x20   (if (i32.lt_u (local.get $hl) (local.get $nl)) (then (return (i32.const 0))))\n\
                 \x20   (block $done (loop $scan\n\
                 \x20     (br_if $done (i32.gt_u (i32.add (local.get $pos) (local.get $nl)) (local.get $hl)))\n\
                 \x20     (if (call $streq (i32.add (local.get $hp) (local.get $pos)) (local.get $nl) (local.get $np) (local.get $nl))\n\
                 \x20       (then (return (i32.const 1))))\n\
                 \x20     (local.set $pos (i32.add (local.get $pos) (i32.const 1))) (br $scan)))\n\
                 \x20   (i32.const 0))\n\
                 \x20 (func $write_ok (param $p i32) (param $l i32)\n\
                 \x20   (i32.store8 (i32.const {RET_AREA}) (i32.const 0))\n\
                 \x20   (i32.store (i32.const {ok_ptr}) (local.get $p))\n\
                 \x20   (i32.store (i32.const {ok_len}) (local.get $l)))\n\
                 \x20 (func $echo_event_state (param $ep i32) (param $el i32)\n\
                 \x20   (local $tot i32) (local $buf i32)\n\
                 \x20   (local.set $tot (i32.add (local.get $el) (i32.const {state_wrap_len})))\n\
                 \x20   (local.set $buf (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 1) (local.get $tot)))\n\
                 \x20   (memory.copy (local.get $buf) (i32.const {state_pre_p}) (i32.const {state_pre_l}))\n\
                 \x20   (memory.copy (i32.add (local.get $buf) (i32.const {state_pre_l})) (local.get $ep) (local.get $el))\n\
                 \x20   (memory.copy (i32.add (local.get $buf) (i32.add (i32.const {state_pre_l}) (local.get $el))) (i32.const {state_suf_p}) (i32.const {state_suf_l}))\n\
                 \x20   (call $write_ok (local.get $buf) (local.get $tot)))\n\
                 \x20 (func $write_unsupported\n\
                 \x20   (i32.store8 (i32.const {RET_AREA}) (i32.const 1))\n\
                 \x20   (i32.store8 (i32.const {err_code}) (i32.const 5))\n\
                 \x20   (i32.store (i32.const {err_ptr}) (i32.const {err_p}))\n\
                 \x20   (i32.store (i32.const {err_len}) (i32.const {err_l})))\n\
                 \x20 (func (export \"activate\") (param i32 i32) (result i32)\n\
                 \x20   (call $write_ok (i32.const {act_p}) (i32.const {act_l})) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"on-config-change\") (param i32 i32) (result i32)\n\
                 \x20   (i32.store8 (i32.const {RET_AREA}) (i32.const 0)) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"shutdown\"))\n\
                 \x20 (func (export \"execute-tool\") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (call $write_unsupported) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"execute-command\") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (call $write_unsupported) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"on-hook\") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (call $write_unsupported) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"on-context-build\") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (i32.store8 (i32.const {RET_AREA}) (i32.const 0))\n\
                 \x20   (memory.fill (i32.const {ok_ptr}) (i32.const 0) (i32.const 36))\n\
                 \x20   (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"handle-service\") (param i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (call $write_unsupported) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"invoke-seam\") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (call $write_unsupported) (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"tui-init\") (param $p_ptr i32) (param $p_len i32) (param $args_ptr i32) (param $args_len i32) (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (block $done\n\
                 {init_wat}\x20     {default_init_wat})\n\
                 \x20   (i32.const {RET_AREA}))\n\
                 \x20 (func (export \"tui-update\") (param $p_ptr i32) (param $p_len i32) (param $ev_ptr i32) (param $ev_len i32) (param $st_ptr i32) (param $st_len i32) (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)\n\
                 \x20   (block $done\n\
                 {update_wat}\x20     {default_update_wat})\n\
                 \x20   (i32.const {RET_AREA})))\n",
                ok_ptr = RET_AREA + 4,
                ok_len = RET_AREA + 8,
                err_code = RET_AREA + 4,
                err_ptr = RET_AREA + 8,
                err_len = RET_AREA + 12,
                state_wrap_len = state_pre_l + state_suf_l,
            );
            compile_wat_component(&wat).expect("compile routed TUI component")
        }
    }

    pub(in crate::tui_plugins) fn build_scripted(spec: &ScriptedPluginSpec) -> Vec<u8> {
        build_json_scripted_component(spec).expect("compile scripted TUI component")
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use vanora_core::wasm_host::component_builder::{ScriptedAction, ScriptedPluginSpec};

    use super::{
        test_wasm::{RoutedTuiComponent, TuiReply, build_scripted},
        *,
    };

    fn load_wasm(
        wasm_bytes: Vec<u8>,
        session_access: SessionAccess,
        tui_permissions: &[&str],
    ) -> Script {
        Script::load(PluginTuiWasmEntry {
            plugin: PluginId::from("test"),
            wasm_bytes,
            config_json: "{}".to_owned(),
            cache_dir: None,
            session_access,
            tui_permissions: tui_permissions.iter().map(|s| (*s).to_owned()).collect(),
        })
        .unwrap()
    }

    fn test_ctx(view_only: bool) -> SessionCtx {
        SessionCtx {
            session_id: "session-a".to_owned(),
            cwd: "/workspace".to_owned(),
            host_id: Some("office".to_owned()),
            view_only,
        }
    }

    #[test]
    fn session_and_recent_messages_requests_require_manifest_permissions() {
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({
                "tuiCommands": [
                    { "name": "list-cmd", "description": "List sessions" },
                    { "name": "recent-cmd", "description": "Read recent messages" }
                ]
            })
            .to_string(),
        );
        spec.tui_init.insert(
            "list-cmd".to_owned(),
            ScriptedAction::ok(
                json!({
                    "requests": [{ "id": "r1", "operation": "listSessions" }]
                })
                .to_string(),
            ),
        );
        spec.tui_init.insert(
            "recent-cmd".to_owned(),
            ScriptedAction::ok(
                json!({
                    "effects": [{ "kind": "query", "id": "r2", "operation": "recentMessages", "limit": 10 }]
                })
                .to_string(),
            ),
        );
        let wasm = build_scripted(&spec);
        let ctx = test_ctx(false);

        let no_session = load_wasm(wasm.clone(), SessionAccess::None, &[]);
        let err = no_session
            .execute("list-cmd", "", &ctx)
            .err()
            .expect("expected permission error");
        assert!(format!("{err:#}").contains("permissions.session"));

        let with_recent = load_wasm(wasm, SessionAccess::Read, &["session.recentMessages"]);
        let effect = with_recent.execute("recent-cmd", "", &ctx).unwrap();
        assert!(matches!(
            effect.requests[0].operation,
            Operation::RecentMessages { limit: 10 }
        ));
    }

    #[test]
    fn draft_insert_enforces_permission_writable_session_and_user_interaction() {
        let wasm = RoutedTuiComponent::new(json!({
            "tuiCommands": [{ "name": "quote", "description": "Insert quote" }]
        }))
        .on_init_default(TuiReply::Json(json!({
            "draftInsert": "quoted snippet"
        })))
        .on_update_default(TuiReply::Json(json!({
            "effects": [{ "kind": "draft.insert", "text": "from update" }]
        })))
        .build();

        let unprivileged = load_wasm(wasm.clone(), SessionAccess::None, &[]);
        let err = unprivileged
            .execute("quote", "", &test_ctx(false))
            .err()
            .expect("missing draft.insert must fail");
        assert!(format!("{err:#}").contains("draft.insert"));

        let privileged = load_wasm(wasm, SessionAccess::None, &["draft.insert"]);
        let ok_init = privileged.execute("quote", "", &test_ctx(false)).unwrap();
        assert_eq!(ok_init.draft_insert.as_deref(), Some("quoted snippet"));

        let ok_user = privileged
            .event(
                "quote",
                &json!({"kind": "submit"}),
                &Value::Null,
                &test_ctx(false),
                true,
            )
            .unwrap();
        assert_eq!(ok_user.draft_insert.as_deref(), Some("from update"));
    }

    #[test]
    fn panel_view_validates_nested_rows_columns_depth_and_node_limits() {
        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({
                "tuiCommands": [
                    { "name": "nested", "description": "Valid nested layout" },
                    { "name": "too-deep", "description": "Exceeds depth 8" },
                    { "name": "too-many", "description": "Exceeds 256 nodes" },
                    { "name": "approve", "description": "Blocked status" }
                ]
            })
            .to_string(),
        );
        spec.tui_init.insert(
            "nested".to_owned(),
            ScriptedAction::ok(
                json!({
                    "view": {
                        "title": "Review Layout",
                        "focus": "findings",
                        "controls": [{
                            "kind": "row",
                            "children": [
                                {
                                    "kind": "column",
                                    "children": [
                                        { "kind": "text", "text": "Findings" },
                                        {
                                            "kind": "list",
                                            "id": "findings",
                                            "items": [{ "id": "f1", "label": "Issue 1" }],
                                            "selected": 0
                                        }
                                    ]
                                },
                                {
                                    "kind": "column",
                                    "children": [
                                        { "kind": "input", "id": "note", "label": "Note", "value": "ok" }
                                    ]
                                }
                            ]
                        }]
                    }
                })
                .to_string(),
            ),
        );

        let mut deep = json!({ "kind": "text", "text": "leaf" });
        for _ in 0..MAX_WIDGET_DEPTH {
            deep = json!({ "kind": "column", "children": [deep] });
        }
        spec.tui_init.insert(
            "too-deep".to_owned(),
            ScriptedAction::ok(
                json!({
                    "panel": { "title": "Deep", "controls": [deep] }
                })
                .to_string(),
            ),
        );

        let many: Vec<Value> = (0..=MAX_WIDGET_NODES)
            .map(|i| json!({ "kind": "text", "text": format!("n{i}") }))
            .collect();
        spec.tui_init.insert(
            "too-many".to_owned(),
            ScriptedAction::ok(
                json!({
                    "panel": { "title": "Many", "controls": many }
                })
                .to_string(),
            ),
        );

        spec.tui_init.insert(
            "approve".to_owned(),
            ScriptedAction::ok(
                json!({
                    "panel": {
                        "title": "Approve deploy",
                        "blockedKind": "permission",
                        "controls": [{ "kind": "text", "text": "Continue?" }]
                    }
                })
                .to_string(),
            ),
        );

        let wasm = build_scripted(&spec);
        let cache = tempdir().unwrap();
        let script = Script::load(PluginTuiWasmEntry {
            plugin: PluginId::from("layout"),
            wasm_bytes: wasm,
            config_json: "{}".to_owned(),
            cache_dir: Some(cache.path().to_path_buf()),
            session_access: SessionAccess::None,
            tui_permissions: Vec::new(),
        })
        .unwrap();
        let ctx = test_ctx(false);

        let ok = script.execute("nested", "", &ctx).unwrap();
        assert_eq!(ok.panel.unwrap().title, "Review Layout");

        let deep_err = script.execute("too-deep", "", &ctx).err().unwrap();
        assert!(format!("{deep_err:#}").contains("depth"));

        let many_err = script.execute("too-many", "", &ctx).err().unwrap();
        assert!(format!("{many_err:#}").contains("node count"));

        let blocked = script.execute("approve", "", &ctx).unwrap();
        let panel = blocked.panel.expect("panel");
        assert_eq!(panel.title, "Approve deploy");
        assert_eq!(panel.blocked_kind, Some(PluginBlockedKind::Permission));
    }

    #[test]
    fn host_mutations_require_direct_user_interaction() {
        let effect = Effect {
            requests: vec![Request {
                id: "apply".to_owned(),
                component: None,
                operation: Operation::PluginApply {
                    config: json!({ "greeting": "hi" }),
                    bindings: None,
                },
            }],
            ..Effect::default()
        };
        let permissions = HashSet::new();
        let error = effect
            .validate(ValidationContext {
                session_access: SessionAccess::None,
                tui_permissions: &permissions,
                view_only: false,
                user_initiated: false,
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("direct user interaction"));

        effect
            .validate(ValidationContext {
                session_access: SessionAccess::None,
                tui_permissions: &permissions,
                view_only: false,
                user_initiated: true,
            })
            .unwrap();
    }
}
