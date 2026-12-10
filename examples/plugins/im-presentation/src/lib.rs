//! Example plugin for opt-in, per-channel-instance IM presentation and behavior.
//!
//! One `channels[]` object in `im.json` opts in by naming this plugin's
//! published service (`"presentationService": "im.example.reply-heading"`).
//! For every reply the bridge then calls `render` with
//!
//! ```json
//! { "instance": "telegram", "defaultMarkdown": "Done.", "settled": true }
//! ```
//!
//! and accepts either `{ "markdown": "…" }` or `null`. `null` keeps the bridge's
//! own rendering. The plugin needs no permissions: it only decorates the text
//! the bridge already rendered, and it never reads private bridge metadata,
//! redirects a reply, or performs any host side effect. Its separate chat-surface
//! service demonstrates live styling, numbered replies, aliases, and group policy.

use serde_json::Value;
use vanora_plugin_sdk::{EmptyConfig, Plugin, PluginError, PluginResult, Registrar, export_plugin};

/// Service name published in `plugin.json` under `provides`.
pub const SERVICE: &str = "im.example.reply-heading";
const CHAT_SURFACE: &str = "im.example.chat-surface";

/// The reply-heading service supports only this method.
pub const METHOD_RENDER: &str = "render";

/// Heading prepended to a finished reply.
pub const FINISHED_HEADING: &str = "**Reply**";

/// The reply heading plugin.
#[derive(Default)]
pub struct ReplyHeadingPlugin;

/// The `render` request the bridge sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    /// Channel instance name from `channels[]`, so one plugin can serve many.
    pub instance: String,
    /// The markdown the bridge rendered and would send unchanged.
    pub default_markdown: String,
    /// Whether the run reached its final message; streaming edits are partial.
    pub settled: bool,
}

/// Read a `render` payload, rejecting anything the plugin cannot honour.
pub fn parse_request(payload: &Value) -> PluginResult<RenderRequest> {
    let Some(object) = payload.as_object() else {
        return Err(PluginError::invalid_params(
            "render payload must be a JSON object",
        ));
    };
    let field = |key: &str| {
        object.get(key).and_then(Value::as_str).ok_or_else(|| {
            PluginError::invalid_params(format!("render payload needs a string {key}"))
        })
    };
    let settled = match object.get("settled") {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| PluginError::invalid_params("render payload needs a boolean settled"))?,
        None => {
            return Err(PluginError::invalid_params(
                "render payload needs a boolean settled",
            ));
        }
    };
    Ok(RenderRequest {
        instance: field("instance")?.to_owned(),
        default_markdown: field("defaultMarkdown")?.to_owned(),
        settled,
    })
}

/// Prefix a finished reply with a heading, or `None` to keep the default text.
///
/// Returning `None` for every unsuitable case keeps the bridge in charge: it
/// sends its own markdown unchanged, so this plugin can never drop or reword a
/// reply.
pub fn render(request: &RenderRequest) -> Option<String> {
    // Streaming edits still change, so they stay exactly as the bridge rendered them.
    if !request.settled {
        return None;
    }
    // An empty body has nothing to head; a reply that already starts with the
    // heading is left alone so repeated renders stay stable.
    let body = request.default_markdown.trim_end();
    if body.is_empty() || body.starts_with(FINISHED_HEADING) {
        return None;
    }
    Some(format!("{FINISHED_HEADING}\n\n{body}"))
}

impl Plugin for ReplyHeadingPlugin {
    type Config = EmptyConfig;

    /// The plugin contributes no tools, commands, hooks, or seams; discovery
    /// reaches it through the service named in `plugin.json` `provides`.
    fn register(&self, _reg: &mut Registrar, _config: &Self::Config) -> PluginResult<()> {
        Ok(())
    }

    fn handle_service(&self, service: &str, method: &str, payload: Value) -> PluginResult<Value> {
        if service == CHAT_SURFACE {
            return chat_surface(method, &payload);
        }
        if service != SERVICE {
            return Err(PluginError::unsupported(format!(
                "unsupported service: {service}"
            )));
        }
        if method != METHOD_RENDER {
            return Err(PluginError::unsupported(format!(
                "unsupported service method: {service}.{method}"
            )));
        }
        let request = parse_request(&payload)?;
        Ok(match render(&request) {
            Some(markdown) => serde_json::json!({ "markdown": markdown }),
            None => Value::Null,
        })
    }
}

fn chat_surface(method: &str, payload: &Value) -> PluginResult<Value> {
    use serde_json::json;
    let string = |key| {
        payload[key]
            .as_str()
            .ok_or_else(|| PluginError::invalid_params(format!("expected string {key}")))
    };
    let _instance = string("instance")?;
    Ok(match method {
        "render_live" => {
            let body = string("defaultMarkdown")?;
            if body.trim().is_empty() || body.starts_with("_streaming…_") {
                Value::Null
            } else {
                json!({"markdown": format!("_streaming…_\n\n{body}")})
            }
        }
        "numbered_interactions" => json!({"numbered": true}),
        "resolve_alias" => match string("name")? {
            "where" => json!({"command": "status"}),
            "continue" => json!({"command": "use"}),
            _ => Value::Null,
        },
        "group_input" => match payload["mentioned"].as_bool() {
            Some(false) => json!({"chatOnly": true}),
            Some(true) => Value::Null,
            None => return Err(PluginError::invalid_params("expected boolean mentioned")),
        },
        _ => {
            return Err(PluginError::unsupported(format!(
                "unsupported service method: {method}"
            )));
        }
    })
}

export_plugin!(ReplyHeadingPlugin);

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vanora_plugin_sdk::{ErrorCode, MockHost};

    use super::*;

    /// Call `render` the way the bridge does and return the raw JSON response.
    fn render_raw(payload: &Value) -> Value {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner
                .activate_default()
                .expect("the plugin registers nothing and must activate");
            runner
                .handle_service(SERVICE, METHOD_RENDER, payload.clone())
                .expect("render must succeed")
        })
    }

    #[test]
    fn activation_contributes_nothing_and_no_host_side_effects() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            let reg = runner.activate_default().expect("activate");
            assert!(reg.tools.is_empty());
            assert!(reg.commands.is_empty());
            assert!(reg.events.is_empty());
            assert!(reg.seams.is_empty());
            assert!(reg.tui_panels.is_empty());
            runner
                .handle_service(
                    SERVICE,
                    METHOD_RENDER,
                    json!({
                        "instance": "telegram",
                        "defaultMarkdown": "Done.",
                        "settled": true
                    }),
                )
                .unwrap();
        });
        assert!(mock.logs().is_empty());
        assert!(mock.notifications().is_empty());
        assert!(mock.written_files().is_empty());
        assert!(mock.enqueued_prompts().is_empty());
        assert!(mock.abort_reasons().is_empty());
    }

    #[test]
    fn settled_reply_gets_the_exact_heading_and_keeps_the_rendered_body() {
        // The body mirrors what the bridge's renderer produces: text, tool
        // lines, and a notice, already joined with blank lines.
        let body = "Shipped the fix.\n\n- bash · done\n\n_context compacted_";
        let raw = render_raw(&json!({
            "instance": "telegram",
            "defaultMarkdown": body,
            "settled": true
        }));

        assert_eq!(
            raw,
            json!({ "markdown": "**Reply**\n\nShipped the fix.\n\n- bash · done\n\n_context compacted_" })
        );
    }

    #[test]
    fn streaming_edits_empty_and_already_headed_replies_return_null() {
        for payload in [
            // Mid-run edits are still changing; leave them untouched.
            json!({ "instance": "telegram", "defaultMarkdown": "Half an answer", "settled": false }),
            json!({ "instance": "telegram", "defaultMarkdown": "", "settled": true }),
            json!({ "instance": "telegram", "defaultMarkdown": " \n\t", "settled": true }),
            // Re-rendering an already decorated reply is a no-op.
            json!({ "instance": "telegram", "defaultMarkdown": "**Reply**\n\nDone.", "settled": true }),
        ] {
            assert_eq!(render_raw(&payload), Value::Null, "payload {payload}");
        }
    }

    #[test]
    fn trailing_whitespace_is_trimmed_before_the_heading_is_added() {
        let request = RenderRequest {
            instance: "feishu".to_owned(),
            default_markdown: "Done.\n\n".to_owned(),
            settled: true,
        };
        assert_eq!(render(&request).as_deref(), Some("**Reply**\n\nDone."));
    }

    #[test]
    fn every_instance_gets_the_same_heading() {
        for instance in ["telegram", "discord", "feishu", "wecom", "custom-instance"] {
            let raw = render_raw(&json!({
                "instance": instance,
                "defaultMarkdown": "hi",
                "settled": true
            }));
            assert_eq!(raw, json!({ "markdown": "**Reply**\n\nhi" }), "{instance}");
        }
    }

    #[test]
    fn malformed_payloads_are_invalid_params() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            for payload in [
                json!(null),
                json!("Done."),
                json!([1, 2]),
                json!({ "defaultMarkdown": "Done.", "settled": true }),
                json!({ "instance": "telegram", "settled": true }),
                json!({ "instance": "telegram", "defaultMarkdown": "Done." }),
                json!({ "instance": "telegram", "defaultMarkdown": "Done.", "settled": "yes" }),
                json!({ "instance": 7, "defaultMarkdown": "Done.", "settled": true }),
                json!({ "instance": "telegram", "defaultMarkdown": null, "settled": true }),
            ] {
                let error = runner
                    .handle_service(SERVICE, METHOD_RENDER, payload.clone())
                    .expect_err("payload must be rejected");
                assert_eq!(error.code, ErrorCode::InvalidParams, "payload {payload}");
            }
        });
    }

    #[test]
    fn chat_surface_changes_only_the_selected_features() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let call = |method, mut payload: Value| {
                payload["instance"] = json!("chat");
                runner
                    .handle_service(CHAT_SURFACE, method, payload)
                    .unwrap()
            };
            let native = "Partial answer\n\n- read · running";
            assert_eq!(
                call("render_live", json!({"defaultMarkdown": native})),
                json!({"markdown": format!("_streaming…_\n\n{native}")})
            );
            assert_eq!(
                call("numbered_interactions", json!({})),
                json!({"numbered": true})
            );
            assert_eq!(
                call("resolve_alias", json!({"name": "continue"})),
                json!({"command": "use"})
            );
            assert_eq!(
                call("resolve_alias", json!({"name": "where"})),
                json!({"command": "status"})
            );
            assert_eq!(call("resolve_alias", json!({"name": "abort"})), Value::Null);
            assert_eq!(
                call("group_input", json!({"mentioned": false})),
                json!({"chatOnly": true})
            );
            assert_eq!(call("group_input", json!({"mentioned": true})), Value::Null);
        });
        assert!(mock.logs().is_empty());
        assert!(mock.enqueued_prompts().is_empty());
    }

    #[test]
    fn unknown_service_or_method_is_unsupported() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let payload =
                json!({ "instance": "telegram", "defaultMarkdown": "Done.", "settled": true });

            let wrong_service = runner
                .handle_service("im.example.other", METHOD_RENDER, payload.clone())
                .expect_err("unknown service");
            assert_eq!(wrong_service.code, ErrorCode::Unsupported);

            let wrong_method = runner
                .handle_service(SERVICE, "preview", payload)
                .expect_err("unknown method");
            assert_eq!(wrong_method.code, ErrorCode::Unsupported);
        });
    }
}
