//! Ergonomic Rust SDK for authoring `vanora:plugin@2.0.0` WebAssembly plugins.
//!
//! # Dual-target architecture
//!
//! - **`wasm32`**: Generates Component Model guest exports and host imports from `wit/vanora.wit`
//!   via `wit-bindgen`, wiring your [`Plugin`] implementation directly to the `vanora-plugin` world.
//! - **Native (`x86_64`, `aarch64`, macOS, Linux, Windows)**: Compiles cleanly without a Wasm
//!   sysroot and pairs [`NativePluginRunner`] with [`MockHost::scope`] so plugin crates run fast,
//!   deterministic unit tests with `cargo test` and `cargo clippy`.
//!
//! # Native channel adapters
//!
//! On native targets, the opt-in `native-channel` feature exposes `channel`,
//! the existing wire protocol, JSON-lines codec, and adapter loop. The feature
//! is off by default and does not affect the Wasm plugin API.

// Production paths must surface recoverable failures instead of panicking on them; the test
// suites still use `unwrap` for fixtures and assertions.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

pub mod host;
pub mod im;
#[cfg(not(target_arch = "wasm32"))]
pub mod mock;
pub mod registrar;
pub mod types;
#[cfg(target_arch = "wasm32")]
pub mod wasm;

// Native channel adapters speak the IM bridge protocol over JSON lines. The
// module is gated on the feature and on native targets: it uses process,
// async I/O, and SQLite helpers that no Wasm guest can link.
#[cfg(all(feature = "native-channel", not(target_arch = "wasm32")))]
pub mod channel;

#[cfg(not(target_arch = "wasm32"))]
pub use mock::{MockHost, NativePluginRunner};
pub use registrar::{
    CommandSpec, ExecutionMode, HookEvent, Registrar, Registrations, SeamKind, ToolSpec,
    TuiPanelSpec,
};
pub use serde_json;
pub use types::{
    CommandOutput, ContextItemMeta, ContextProjectionPatch, ErrorCode, ExecOptions, ExecOutput,
    HttpRequest, HttpResponse, PluginError, PluginResult, QueueMode, SessionCtx, ToolDescriptor,
    ToolOutput,
};

/// Empty configuration type for plugins that do not accept custom settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyConfig {}

/// Core trait implemented by every Rust Vanora plugin.
///
/// Plugins hold per-instance state via interior mutability (for example `Mutex` or `RefCell`)
/// because Wasm component entrypoints are invoked on a singleton instance.
pub trait Plugin: Default + Send + Sync + 'static {
    /// Strongly-typed plugin configuration deserialized from `activate` and `on-config-change`.
    type Config: DeserializeOwned + Default;

    /// Declare tools, slash commands, hook subscriptions, seams, and TUI panels at startup.
    fn register(&self, reg: &mut Registrar, config: &Self::Config) -> PluginResult<()>;

    /// React to live configuration updates without restarting the plugin instance.
    fn on_config_change(&self, _config: &Self::Config) -> PluginResult<()> {
        Ok(())
    }

    /// Release resources before the host unloads the plugin.
    fn shutdown(&self) {}

    /// Execute a registered model tool.
    fn execute_tool(
        &self,
        name: &str,
        _input: Value,
        _ctx: &SessionCtx,
    ) -> PluginResult<ToolOutput> {
        Err(PluginError::unsupported(format!("unknown tool: {name}")))
    }

    /// Execute a registered slash command.
    fn execute_command(
        &self,
        name: &str,
        _args: &str,
        _ctx: &SessionCtx,
    ) -> PluginResult<CommandOutput> {
        Err(PluginError::unsupported(format!("unknown command: {name}")))
    }

    /// Handle a subscribed lifecycle or agent-loop hook event.
    fn on_hook(
        &self,
        _event: HookEvent,
        _payload: Value,
        _ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        Ok(json!({}))
    }

    /// Observe a named notification listed in the manifest's `permissions.events`.
    ///
    /// The host ignores the response. Registered hooks still go to [`Self::on_hook`].
    fn on_event(&self, name: &str, _payload: Value, _ctx: &SessionCtx) -> PluginResult<Value> {
        Err(PluginError::unsupported(format!("unknown event: {name}")))
    }

    /// Project or summarize transcript items before the provider request is assembled.
    fn on_context_build(
        &self,
        _items: &[ContextItemMeta],
        _ctx: &SessionCtx,
    ) -> PluginResult<ContextProjectionPatch> {
        Ok(ContextProjectionPatch::default())
    }

    /// Handle a cross-plugin or host service RPC request.
    fn handle_service(&self, service: &str, method: &str, _payload: Value) -> PluginResult<Value> {
        Err(PluginError::unsupported(format!(
            "unsupported service method: {service}.{method}"
        )))
    }

    /// Handle an operation on a registered runtime subsystem seam.
    fn invoke_seam(
        &self,
        seam: SeamKind,
        op: &str,
        _payload: Value,
        _ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        Err(PluginError::unsupported(format!(
            "unsupported seam operation: {}.{}",
            seam.as_str(),
            op
        )))
    }

    /// Build the initial view/state payload when a declarative TUI panel opens.
    fn tui_init(&self, panel_id: &str, _args: &str, _ctx: &SessionCtx) -> PluginResult<Value> {
        Err(PluginError::unsupported(format!(
            "unknown TUI panel: {panel_id}"
        )))
    }

    /// Process a UI event against the current state of a declarative TUI panel.
    fn tui_update(
        &self,
        panel_id: &str,
        _event: Value,
        _state: Value,
        _ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        Err(PluginError::unsupported(format!(
            "unknown TUI panel: {panel_id}"
        )))
    }
}

pub(crate) fn parse_config_json<T: DeserializeOwned + Default>(raw: &str) -> PluginResult<T> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(T::default());
    }
    match serde_json::from_str::<T>(trimmed) {
        Ok(config) => Ok(config),
        // Allow `type Config = ();` plugins to activate cleanly when the host passes `{}`.
        Err(_) if trimmed == "{}" => Ok(T::default()),
        Err(error) => Err(PluginError::invalid_params(format!(
            "invalid plugin config: {error}"
        ))),
    }
}

fn parse_json_arg(raw: &str, label: &str) -> PluginResult<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(trimmed)
        .map_err(|error| PluginError::invalid_params(format!("invalid {label} JSON: {error}")))
}

pub(crate) fn dispatch_activate<P: Plugin>(plugin: &P, config_json: &str) -> PluginResult<String> {
    let config = parse_config_json::<P::Config>(config_json)?;
    let mut registrar = Registrar::new();
    plugin.register(&mut registrar, &config)?;
    serde_json::to_string(&registrar.finish()).map_err(|error| {
        PluginError::runtime_error(format!("serialize plugin registrations: {error}"))
    })
}

pub(crate) fn dispatch_config_change<P: Plugin>(plugin: &P, config_json: &str) -> PluginResult<()> {
    let config = parse_config_json::<P::Config>(config_json)?;
    plugin.on_config_change(&config)
}

pub(crate) fn dispatch_tool<P: Plugin>(
    plugin: &P,
    name: &str,
    input_json: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let input = parse_json_arg(input_json, "tool input")?;
    let output = plugin.execute_tool(name, input, ctx)?;
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize tool output: {error}")))
}

pub(crate) fn dispatch_command<P: Plugin>(
    plugin: &P,
    name: &str,
    args: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let output = plugin.execute_command(name, args, ctx)?;
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize command output: {error}")))
}

pub(crate) fn dispatch_hook<P: Plugin>(
    plugin: &P,
    event: &str,
    payload_json: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let payload = parse_json_arg(payload_json, "hook payload")?;
    let output = match HookEvent::from_event_str(event) {
        Some(hook) => plugin.on_hook(hook, payload, ctx)?,
        None => plugin.on_event(event, payload, ctx)?,
    };
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize hook output: {error}")))
}

pub(crate) fn dispatch_context_build<P: Plugin>(
    plugin: &P,
    items: &[ContextItemMeta],
    ctx: &SessionCtx,
) -> PluginResult<ContextProjectionPatch> {
    plugin.on_context_build(items, ctx)
}

pub(crate) fn dispatch_service<P: Plugin>(
    plugin: &P,
    service: &str,
    method: &str,
    payload_json: &str,
) -> PluginResult<String> {
    let payload = parse_json_arg(payload_json, "service payload")?;
    let output = plugin.handle_service(service, method, payload)?;
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize service output: {error}")))
}

pub(crate) fn dispatch_seam<P: Plugin>(
    plugin: &P,
    seam: &str,
    op: &str,
    payload_json: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let seam_kind = SeamKind::from_seam_str(seam)
        .ok_or_else(|| PluginError::unsupported(format!("unsupported seam kind: {seam}")))?;
    let payload = parse_json_arg(payload_json, "seam payload")?;
    let output = plugin.invoke_seam(seam_kind, op, payload, ctx)?;
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize seam output: {error}")))
}

pub(crate) fn dispatch_tui_init<P: Plugin>(
    plugin: &P,
    panel_id: &str,
    args: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let output = plugin.tui_init(panel_id, args, ctx)?;
    serde_json::to_string(&output)
        .map_err(|error| PluginError::runtime_error(format!("serialize tui_init output: {error}")))
}

pub(crate) fn dispatch_tui_update<P: Plugin>(
    plugin: &P,
    panel_id: &str,
    event_json: &str,
    state_json: &str,
    ctx: &SessionCtx,
) -> PluginResult<String> {
    let event = parse_json_arg(event_json, "tui event")?;
    let state = parse_json_arg(state_json, "tui state")?;
    let output = plugin.tui_update(panel_id, event, state, ctx)?;
    serde_json::to_string(&output).map_err(|error| {
        PluginError::runtime_error(format!("serialize tui_update output: {error}"))
    })
}

/// Wire a [`Plugin`] type to a singleton `OnceLock` and export all `vanora-plugin` WIT entrypoints
/// on `wasm32`, while providing `plugin_runner()` -> [`NativePluginRunner`] on native targets.
#[macro_export]
macro_rules! export_plugin {
    ($plugin_ty:ty) => {
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            static __VANORA_PLUGIN_INSTANCE: ::std::sync::OnceLock<$plugin_ty> =
                ::std::sync::OnceLock::new();

            struct __VanoraWitGuest;

            impl $crate::wasm::wit::Guest for __VanoraWitGuest {
                fn activate(
                    config_json: ::std::string::String,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::activate(&__VANORA_PLUGIN_INSTANCE, config_json)
                }

                fn on_config_change(
                    config_json: ::std::string::String,
                ) -> ::std::result::Result<
                    (),
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::on_config_change(&__VANORA_PLUGIN_INSTANCE, config_json)
                }

                fn shutdown() {
                    $crate::wasm::runtime::shutdown(&__VANORA_PLUGIN_INSTANCE);
                }

                fn execute_tool(
                    name: ::std::string::String,
                    input_json: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::execute_tool(
                        &__VANORA_PLUGIN_INSTANCE,
                        name,
                        input_json,
                        ctx,
                    )
                }

                fn execute_command(
                    name: ::std::string::String,
                    args: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::execute_command(
                        &__VANORA_PLUGIN_INSTANCE,
                        name,
                        args,
                        ctx,
                    )
                }

                fn on_hook(
                    event: ::std::string::String,
                    payload_json: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::on_hook(
                        &__VANORA_PLUGIN_INSTANCE,
                        event,
                        payload_json,
                        ctx,
                    )
                }

                fn on_context_build(
                    items: ::std::vec::Vec<
                        $crate::wasm::wit::vanora::plugin::types::ContextItemMeta,
                    >,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    $crate::wasm::wit::vanora::plugin::types::ContextProjectionPatch,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::on_context_build(&__VANORA_PLUGIN_INSTANCE, items, ctx)
                }

                fn handle_service(
                    service: ::std::string::String,
                    method: ::std::string::String,
                    payload_json: ::std::string::String,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::handle_service(
                        &__VANORA_PLUGIN_INSTANCE,
                        service,
                        method,
                        payload_json,
                    )
                }

                fn invoke_seam(
                    seam: ::std::string::String,
                    op: ::std::string::String,
                    payload_json: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::invoke_seam(
                        &__VANORA_PLUGIN_INSTANCE,
                        seam,
                        op,
                        payload_json,
                        ctx,
                    )
                }

                fn tui_init(
                    panel_id: ::std::string::String,
                    args: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::tui_init(
                        &__VANORA_PLUGIN_INSTANCE,
                        panel_id,
                        args,
                        ctx,
                    )
                }

                fn tui_update(
                    panel_id: ::std::string::String,
                    event_json: ::std::string::String,
                    state_json: ::std::string::String,
                    ctx: $crate::wasm::wit::vanora::plugin::types::SessionCtx,
                ) -> ::std::result::Result<
                    ::std::string::String,
                    $crate::wasm::wit::vanora::plugin::types::PluginError,
                > {
                    $crate::wasm::runtime::tui_update(
                        &__VANORA_PLUGIN_INSTANCE,
                        panel_id,
                        event_json,
                        state_json,
                        ctx,
                    )
                }
            }

            $crate::wasm::wit::export_wit_plugin!(__VanoraWitGuest with_types_in $crate::wasm::wit);
        };

        /// Construct an isolated [`NativePluginRunner`]($crate::NativePluginRunner) for native tests.
        #[cfg(not(target_arch = "wasm32"))]
        #[allow(dead_code, private_interfaces)]
        pub fn plugin_runner() -> $crate::NativePluginRunner<$plugin_ty> {
            $crate::NativePluginRunner::<$plugin_ty>::new()
        }
    };
}

/// Alias for [`export_plugin!`] matching the `export_vanora_plugin!(MyPlugin)` naming convention.
#[macro_export]
macro_rules! export_vanora_plugin {
    ($plugin_ty:ty) => {
        $crate::export_plugin!($plugin_ty);
    };
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    struct DemoConfig {
        #[serde(default)]
        greeting: String,
    }

    #[derive(Default)]
    struct DemoPlugin {
        greeting: Mutex<String>,
        shut_down: Mutex<bool>,
    }

    impl Plugin for DemoPlugin {
        type Config = DemoConfig;

        fn register(&self, reg: &mut Registrar, config: &Self::Config) -> PluginResult<()> {
            *self.greeting.lock().unwrap() = if config.greeting.is_empty() {
                "hello".to_owned()
            } else {
                config.greeting.clone()
            };
            reg.tool(ToolSpec {
                name: "demo_echo".to_owned(),
                label: Some("Demo Echo".to_owned()),
                description: "Echo input with host helpers".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"]
                }),
                execution_mode: ExecutionMode::Parallel,
            })
            .command(CommandSpec {
                name: "demo".to_owned(),
                description: "Run demo command".to_owned(),
                argument_hint: Some("<topic>".to_owned()),
            })
            .on(HookEvent::SessionStart)
            .on(HookEvent::BeforeTurn)
            .on(HookEvent::BeforeCompact)
            .on(HookEvent::ContextBuild)
            .seam(SeamKind::ContextIndexer)
            .seam(SeamKind::ImChannel)
            .tui_panel(TuiPanelSpec {
                id: "demo-panel".to_owned(),
                title: "Demo Panel".to_owned(),
                slots: vec!["sidebar".to_owned()],
            });
            Ok(())
        }

        fn on_config_change(&self, config: &Self::Config) -> PluginResult<()> {
            *self.greeting.lock().unwrap() = config.greeting.clone();
            Ok(())
        }

        fn shutdown(&self) {
            *self.shut_down.lock().unwrap() = true;
        }

        fn execute_tool(
            &self,
            name: &str,
            input: Value,
            ctx: &SessionCtx,
        ) -> PluginResult<ToolOutput> {
            if name != "demo_echo" {
                return Err(PluginError::unsupported(format!("unknown tool {name}")));
            }
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| PluginError::invalid_params("missing text"))?;
            let prefix = self.greeting.lock().unwrap().clone();
            host::info(format!("echoing for {}", ctx.session_id));
            host::fs::write("notes/out.txt", format!("{prefix}: {text}"))?;
            host::kv::set_json("session", &ctx.session_id, &json!({ "last": text }))?;
            Ok(ToolOutput::text(format!("{prefix}: {text}"))
                .with_details(json!({ "sessionId": ctx.session_id })))
        }

        fn execute_command(
            &self,
            name: &str,
            args: &str,
            _ctx: &SessionCtx,
        ) -> PluginResult<CommandOutput> {
            if name != "demo" {
                return Err(PluginError::unsupported(format!("unknown command {name}")));
            }
            Ok(CommandOutput::prompt(format!("Investigate {args}")))
        }

        fn on_hook(
            &self,
            event: HookEvent,
            _payload: Value,
            ctx: &SessionCtx,
        ) -> PluginResult<Value> {
            Ok(json!({
                "event": event.as_str(),
                "session": ctx.session_id,
            }))
        }

        fn on_event(&self, name: &str, payload: Value, ctx: &SessionCtx) -> PluginResult<Value> {
            Ok(json!({ "name": name, "count": payload["count"], "session": ctx.session_id }))
        }

        fn on_context_build(
            &self,
            items: &[ContextItemMeta],
            _ctx: &SessionCtx,
        ) -> PluginResult<ContextProjectionPatch> {
            let omit: Vec<u32> = items
                .iter()
                .filter(|item| item.approx_tokens > 1000)
                .map(|item| item.transcript_index)
                .collect();
            Ok(ContextProjectionPatch {
                omit_indices: omit,
                replace_summaries: vec![(0, "condensed".to_owned())],
                prepend_system: Some("context active".to_owned()),
                ephemeral_tail_messages: vec!["reminder".to_owned()],
            })
        }

        fn handle_service(
            &self,
            service: &str,
            method: &str,
            payload: Value,
        ) -> PluginResult<Value> {
            Ok(json!({ "service": service, "method": method, "payload": payload }))
        }

        fn invoke_seam(
            &self,
            seam: SeamKind,
            op: &str,
            payload: Value,
            _ctx: &SessionCtx,
        ) -> PluginResult<Value> {
            Ok(json!({ "seam": seam.as_str(), "op": op, "payload": payload }))
        }

        fn tui_init(&self, panel_id: &str, args: &str, _ctx: &SessionCtx) -> PluginResult<Value> {
            Ok(json!({ "panelId": panel_id, "filter": args }))
        }

        fn tui_update(
            &self,
            panel_id: &str,
            event: Value,
            state: Value,
            _ctx: &SessionCtx,
        ) -> PluginResult<Value> {
            Ok(json!({ "panelId": panel_id, "event": event, "state": state }))
        }
    }

    export_vanora_plugin!(DemoPlugin);

    #[test]
    fn registrar_emits_exact_v2_registration_json_shape() {
        let runner = plugin_runner();
        let raw = runner
            .activate_raw(r#"{"greeting":"hi"}"#)
            .expect("activate should succeed");
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(parsed["tools"][0]["name"], "demo_echo");
        assert_eq!(parsed["tools"][0]["executionMode"], "parallel");
        assert_eq!(parsed["commands"][0]["name"], "demo");
        assert_eq!(parsed["commands"][0]["argumentHint"], "<topic>");
        assert_eq!(
            parsed["events"],
            json!([
                "session_start",
                "before_turn",
                "before_compact",
                "context_build"
            ])
        );
        assert_eq!(parsed["seams"], json!(["context_indexer", "im_channel"]));
        assert_eq!(parsed["tuiPanels"][0]["id"], "demo-panel");
        assert_eq!(parsed["tuiPanels"][0]["slots"], json!(["sidebar"]));
    }

    #[test]
    fn mock_host_exercises_all_host_imports_and_runner_entrypoints() {
        let mock = MockHost::new()
            .with_config_json(r#"{"greeting":"bonjour"}"#)
            .with_tools(vec![ToolDescriptor {
                name: "read".to_owned(),
                description: "Read file".to_owned(),
                schema: json!({"type": "object"}),
                source: "builtin".to_owned(),
            }])
            .with_session_info(json!({"id": "s1"}))
            .with_session_messages(vec![json!({"role": "user", "text": "hi"})])
            .with_session_entries(vec![json!({"kind": "message"})])
            .with_model_info(json!({"id": "claude-sonnet"}))
            .with_setting("theme", json!("gruvbox"))
            .on_http_send(|req| {
                assert_eq!(req.method, "POST");
                assert_eq!(
                    req.secret_header_envs,
                    vec![("Authorization".to_owned(), "API_TOKEN".to_owned())]
                );
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                    body: br#"{"ok":true}"#.to_vec(),
                })
            })
            .on_exec(|program, args, cwd, timeout_ms| {
                assert_eq!(program, "git");
                assert_eq!(args, &["status"]);
                assert_eq!(cwd, Some("sub"));
                assert_eq!(timeout_ms, Some(5000));
                Ok(ExecOutput {
                    stdout: "clean\n".to_owned(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    truncated: false,
                })
            })
            .on_tool_call(|name, input| Ok(ToolOutput::text(format!("called {name} with {input}"))))
            .on_ask_user(|q| Ok(json!({ "answers": q })))
            .on_llm_sample(|req| Ok(json!({ "completion": req["prompt"] })))
            .on_spawn_subagent(|req| {
                let task_id = "sub-1";
                Ok(match req["action"].as_str() {
                    Some(action) => json!({ "content": action, "isError": false, "details": { "taskId": task_id } }),
                    None => json!({ "content": req["task"], "isError": false, "details": { "taskId": task_id } }),
                })
            })
            .on_call_service(|svc, method, payload| {
                Ok(json!({ "svc": svc, "method": method, "echo": payload }))
            });

        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate(r#"{"greeting":"bonjour"}"#).unwrap();
            let ctx = SessionCtx::new("sess-1", "/workspace");

            let out = runner
                .execute_tool("demo_echo", json!({ "text": "world" }), &ctx)
                .unwrap();
            assert_eq!(out.content, "bonjour: world");
            assert_eq!(
                host::fs::read_string("notes/out.txt").unwrap(),
                "bonjour: world"
            );
            assert_eq!(host::fs::list("notes").unwrap(), vec!["out.txt"]);

            let saved: Value = host::kv::get_json("session", "sess-1").unwrap().unwrap();
            assert_eq!(saved["last"], "world");
            host::kv::delete("session", "sess-1").unwrap();
            assert!(host::kv::get("session", "sess-1").unwrap().is_none());

            let cfg: DemoConfig = host::config().unwrap();
            assert_eq!(cfg.greeting, "bonjour");

            let req = HttpRequest::post("https://example.com/api")
                .secret_header_env("Authorization", "API_TOKEN")
                .json_body(&json!({"ping": 1}))
                .unwrap();
            let resp = host::http::send(req).unwrap();
            assert_eq!(resp.status, 200);
            assert_eq!(resp.json::<Value>().unwrap()["ok"], true);

            let exec_out = host::exec::run(
                "git",
                ["status"],
                ExecOptions::new().cwd("sub").timeout_ms(5000),
            )
            .unwrap();
            assert_eq!(exec_out.stdout, "clean\n");
            assert_eq!(exec_out.exit_code, Some(0));

            assert_eq!(host::tools::list().unwrap().len(), 1);
            let tool_res = host::tools::call("read", &json!({"path": "a.txt"})).unwrap();
            assert!(tool_res.content.contains("called read"));

            assert_eq!(host::session::info().unwrap()["id"], "s1");
            assert_eq!(
                host::session::messages(Some(0), Some(10)).unwrap()["total"],
                1
            );
            assert_eq!(host::session::entries().unwrap()["total"], 1);
            assert_eq!(host::model::info().unwrap()["id"], "claude-sonnet");
            assert_eq!(
                host::settings::get_as::<String>("theme").unwrap(),
                "gruvbox"
            );

            let asked = host::interaction::ask(&json!([{"q": "Proceed?"}])).unwrap();
            assert_eq!(asked["answers"][0]["q"], "Proceed?");
            host::interaction::notify("info", "All set");

            host::loop_control::steer("focus on tests").unwrap();
            host::loop_control::follow_up("summarize").unwrap();
            assert!(!host::is_aborted());
            host::loop_control::abort("user stopped").unwrap();
            assert!(host::is_aborted());

            let sampled = host::llm::sample(&json!({"prompt": "hi"})).unwrap();
            assert_eq!(sampled["completion"], "hi");
            let sub = host::subagent::run(&json!({"agent":"explorer","task":"audit"})).unwrap();
            assert_eq!(sub.content, "audit");
            let task_id = "sub-1";
            let background =
                host::subagent::run_background(&json!({ "agent": "explorer", "task": "audit" }))
                    .unwrap();
            assert_eq!(background.details.unwrap()["taskId"], task_id);
            assert_eq!(
                host::subagent::message(task_id, "focus", host::subagent::MessageMode::FollowUp,)
                    .unwrap()
                    .content,
                "message"
            );
            assert_eq!(host::subagent::cancel(task_id).unwrap().content, "cancel");
            assert_eq!(host::subagent::workspaces().unwrap().content, "workspaces");
            assert_eq!(
                host::subagent::resume(task_id, Some("next"))
                    .unwrap()
                    .details
                    .unwrap()["taskId"],
                task_id
            );
            let svc = host::service::call("index", "query", &json!({"q": "fn main"})).unwrap();
            assert_eq!(svc["svc"], "index");

            let cmd = runner
                .execute_command("demo", "architecture", &ctx)
                .unwrap();
            assert_eq!(cmd.prompt.as_deref(), Some("Investigate architecture"));

            let hook_val = runner
                .on_hook_event(HookEvent::BeforeTurn, json!({}), &ctx)
                .unwrap();
            assert_eq!(hook_val["event"], "before_turn");
            let notification = runner
                .on_hook("plugin.index.ready", json!({"count": 12}), &ctx)
                .unwrap();
            assert_eq!(
                notification,
                json!({"name": "plugin.index.ready", "count": 12, "session": "sess-1"})
            );

            let patch = runner
                .on_context_build(
                    &[
                        ContextItemMeta {
                            transcript_index: 0,
                            role: "user".to_owned(),
                            approx_tokens: 50,
                            tool_names: vec![],
                            has_images: false,
                            preview_text: "short".to_owned(),
                        },
                        ContextItemMeta {
                            transcript_index: 1,
                            role: "tool".to_owned(),
                            approx_tokens: 5000,
                            tool_names: vec!["read".to_owned()],
                            has_images: false,
                            preview_text: "huge".to_owned(),
                        },
                    ],
                    &ctx,
                )
                .unwrap();
            assert_eq!(patch.omit_indices, vec![1]);

            let seam_val = runner
                .invoke_seam(SeamKind::ImChannel, "send", json!({"text": "yo"}), &ctx)
                .unwrap();
            assert_eq!(seam_val["seam"], "im_channel");

            let svc_val = runner
                .handle_service("demo", "ping", json!({"v": 1}))
                .unwrap();
            assert_eq!(svc_val["method"], "ping");

            let init_val = runner.tui_init("demo-panel", "br", &ctx).unwrap();
            assert_eq!(init_val["filter"], "br");
            let upd_val = runner
                .tui_update("demo-panel", json!({"key": "Enter"}), init_val, &ctx)
                .unwrap();
            assert_eq!(upd_val["event"]["key"], "Enter");

            runner.on_config_change(r#"{"greeting":"hola"}"#).unwrap();
            runner.shutdown();
            assert!(*runner.plugin().shut_down.lock().unwrap());
        });

        assert_eq!(mock.logs().len(), 1);
        assert_eq!(
            mock.notifications(),
            vec![("info".to_owned(), "All set".to_owned())]
        );
        assert_eq!(mock.enqueued_prompts().len(), 2);
        assert_eq!(mock.abort_reasons(), vec!["user stopped".to_owned()]);
    }

    #[test]
    fn mock_host_rejects_escaping_or_protected_paths() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            assert_eq!(
                host::fs::write("../escape.md", "bad").unwrap_err().code,
                ErrorCode::PermissionDenied
            );
            assert_eq!(
                host::fs::write("/etc/passwd", "bad").unwrap_err().code,
                ErrorCode::PermissionDenied
            );
            assert_eq!(
                host::fs::write(".git/config", "bad").unwrap_err().code,
                ErrorCode::PermissionDenied
            );
        });
    }
}
