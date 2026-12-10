//! Projection of an already-routed IM reply through an ordinary plugin service.

use std::{sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::json;
use tenon::ServiceKey;

use crate::runtime::plugins::PluginManager;

const MAX_MARKDOWN_BYTES: usize = 64 * 1024;
// A JSON escape can occupy six bytes for one byte of decoded content.
const MAX_REPLY_BYTES: usize = MAX_MARKDOWN_BYTES * 6 + 64;
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct Presentation {
    plugins: Arc<PluginManager>,
    service: ServiceKey,
}

impl Presentation {
    pub(crate) fn new(plugins: Arc<PluginManager>, service: &str) -> Self {
        Self {
            plugins,
            service: ServiceKey::from(service),
        }
    }

    /// Return a replacement only. A stale, missing, or failing provider keeps the native text.
    pub(crate) async fn render(&self, instance: &str, markdown: &str) -> Option<String> {
        if markdown.trim().is_empty() || markdown.len() > MAX_MARKDOWN_BYTES {
            return None;
        }
        let snapshot = self.plugins.snapshot();
        let provider = snapshot.get_service(&self.service)?;
        let request = request_json(instance, markdown);
        // This is an optional projection, not a queued task. Use the worker's own budget
        // and restricted service context so a busy plugin cannot delay native delivery.
        let response = provider
            .host
            .try_handle_service(self.service.as_str(), "render", &request, CALL_TIMEOUT)
            .await
            .ok()?;
        replacement(&response, markdown)
    }
}

fn request_json(instance: &str, markdown: &str) -> String {
    json!({"instance": instance, "defaultMarkdown": markdown, "settled": true}).to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderReply {
    markdown: Option<String>,
}

fn replacement(raw: &str, original: &str) -> Option<String> {
    if raw.len() > MAX_REPLY_BYTES {
        return None;
    }
    let reply: Option<RenderReply> = serde_json::from_str(raw).ok()?;
    reply?.markdown.filter(|text| {
        !text.trim().is_empty() && text.len() <= MAX_MARKDOWN_BYTES && text != original
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        runtime::plugins::PluginManifest,
        wasm_host::{ScriptedAction, ScriptedPluginSpec, build_json_scripted_component},
    };

    #[test]
    fn projection_has_only_already_routed_text_and_the_configured_instance() {
        let value: serde_json::Value =
            serde_json::from_str(&request_json("bot", "A reply.")).unwrap();
        assert_eq!(
            value,
            json!({"instance": "bot", "defaultMarkdown": "A reply.", "settled": true})
        );
    }

    #[test]
    fn invalid_and_unusable_replies_leave_native_text_intact() {
        for raw in [
            "null",
            "{}",
            "not json",
            r#"{"markdown":42}"#,
            r#"{"markdown":" "}"#,
            r#"{"markdown":"native"}"#,
            r#"{"markdown":"hello","route":"other"}"#,
        ] {
            assert_eq!(replacement(raw, "native"), None, "reply: {raw}");
        }
        let exact = "你".repeat(MAX_MARKDOWN_BYTES / 3);
        assert_eq!(
            replacement(&json!({"markdown": exact}).to_string(), "native"),
            Some(exact)
        );
        let over = "x".repeat(MAX_MARKDOWN_BYTES + 1);
        assert_eq!(
            replacement(&json!({"markdown": over}).to_string(), "native"),
            None
        );
    }

    #[tokio::test]
    async fn only_an_active_configured_service_can_replace_a_reply() {
        let directory = tempfile::tempdir().unwrap();
        let mut spec = ScriptedPluginSpec::new();
        spec.services.insert(
            "im.test:render".to_owned(),
            ScriptedAction::ok(r#"{"markdown":"Changed by a plugin"}"#),
        );
        std::fs::write(
            directory.path().join("plugin.wasm"),
            build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        let mut plugins = PluginManager::empty();
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2, "id": "test-renderer", "version": "0.1.0", "provides": ["im.test"],
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"},
        }))
        .unwrap();
        plugins
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();
        let plugins = Arc::new(plugins);
        let selected = Presentation::new(plugins.clone(), "im.test");
        let missing = Presentation::new(plugins.clone(), "im.unknown");
        assert_eq!(
            selected.render("bot", "native").await.as_deref(),
            Some("Changed by a plugin")
        );
        assert_eq!(selected.render("bot", "").await, None);
        assert_eq!(
            selected
                .render("bot", &"x".repeat(MAX_MARKDOWN_BYTES + 1))
                .await,
            None
        );
        assert_eq!(missing.render("bot", "native").await, None);
        plugins
            .set_plugin_enabled("test-renderer", false)
            .await
            .unwrap();
        assert_eq!(selected.render("bot", "native").await, None);
    }
}
