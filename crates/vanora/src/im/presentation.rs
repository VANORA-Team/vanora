//! Projection of an already-routed IM reply through an ordinary plugin service,
//! and the small behavior questions the bridge asks an optional service.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tenon::ServiceKey;

use crate::runtime::plugins::PluginManager;

const MAX_MARKDOWN_BYTES: usize = 64 * 1024;
// A JSON escape can occupy six bytes for one byte of decoded content.
const MAX_REPLY_BYTES: usize = MAX_MARKDOWN_BYTES * 6 + 64;
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
// Behavior questions sit on the inbound and live delivery paths, so do not
// queue behind other plugin work and keep their execution budget short.
const BEHAVIOR_TIMEOUT: Duration = Duration::from_millis(75);
const MAX_INSTANCE_BYTES: usize = 128;
const MAX_ALIAS_BYTES: usize = 256;
const MAX_BEHAVIOR_REPLY_BYTES: usize = 4096;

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

/// A channel's optional presentation and input policy. The guest sees only
/// the instance name, the already-routed live markdown or alias name, or a
/// mention flag. It never receives a chat address or an interaction token.
#[derive(Clone)]
pub(crate) struct Behavior {
    plugins: Arc<PluginManager>,
    service: ServiceKey,
}

impl Behavior {
    pub(crate) fn new(plugins: Arc<PluginManager>, service: &str) -> Self {
        Self {
            plugins,
            service: ServiceKey::from(service),
        }
    }

    pub(crate) async fn render_live(&self, instance: &str, markdown: &str) -> Option<String> {
        if markdown.trim().is_empty() || markdown.len() > MAX_MARKDOWN_BYTES {
            return None;
        }
        let reply: RenderReply = self
            .answer(
                "render_live",
                instance,
                MAX_REPLY_BYTES,
                || json!({"instance": instance, "defaultMarkdown": markdown}),
            )
            .await?;
        replacement_markdown(reply, markdown)
    }

    pub(crate) async fn numbered_interactions(&self, instance: &str) -> bool {
        self.answer::<NumberedReply>(
            "numbered_interactions",
            instance,
            MAX_BEHAVIOR_REPLY_BYTES,
            || json!({"instance": instance}),
        )
        .await
        .is_some_and(|reply| reply.numbered)
    }

    pub(crate) async fn group_input(&self, instance: &str, mentioned: bool) -> bool {
        self.answer::<GroupInputReply>(
            "group_input",
            instance,
            MAX_BEHAVIOR_REPLY_BYTES,
            || json!({"instance": instance, "mentioned": mentioned}),
        )
        .await
        .is_some_and(|reply| reply.chat_only)
    }

    pub(crate) async fn resolve_alias(&self, instance: &str, name: &str) -> Option<String> {
        if name.trim().is_empty() || name.len() > MAX_ALIAS_BYTES {
            return None;
        }
        let reply: ResolveAliasReply = self
            .answer(
                "resolve_alias",
                instance,
                MAX_BEHAVIOR_REPLY_BYTES,
                || json!({"instance": instance, "name": name}),
            )
            .await?;
        Some(reply.command)
    }

    /// Missing, disabled, busy, slow, or invalid replies preserve native behavior.
    async fn answer<T: DeserializeOwned>(
        &self,
        method: &str,
        instance: &str,
        max_bytes: usize,
        request: impl FnOnce() -> Value,
    ) -> Option<T> {
        if instance.len() > MAX_INSTANCE_BYTES {
            return None;
        }
        let snapshot = self.plugins.snapshot();
        let provider = snapshot.get_service(&self.service)?;
        let raw = provider
            .host
            .try_handle_service(
                self.service.as_str(),
                method,
                &request().to_string(),
                BEHAVIOR_TIMEOUT,
            )
            .await
            .ok()?;
        if raw.len() > max_bytes {
            return None;
        }
        serde_json::from_str::<Option<T>>(&raw).ok().flatten()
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveAliasReply {
    command: String,
}

/// `numbered_interactions` answers `{ "numbered": true }`. An absent flag (or
/// any other value) keeps the native behavior.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NumberedReply {
    numbered: bool,
}

/// `group_input` answers `{ "chatOnly": true }`. An absent flag (or any other
/// value) keeps the native behavior.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInputReply {
    #[serde(rename = "chatOnly")]
    chat_only: bool,
}

fn replacement(raw: &str, original: &str) -> Option<String> {
    if raw.len() > MAX_REPLY_BYTES {
        return None;
    }
    replacement_markdown(
        serde_json::from_str::<Option<RenderReply>>(raw).ok()??,
        original,
    )
}

fn replacement_markdown(reply: RenderReply, original: &str) -> Option<String> {
    reply.markdown.filter(|text| {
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

    #[test]
    fn behavior_reply_rejects_unrecognized_fields_and_types() {
        for raw in [
            "null",
            "true",
            "{}",
            r#"{"numbered":"yes"}"#,
            r#"{"numbered":true,"extra":1}"#,
            r#"{"chatOnly":true}"#,
        ] {
            let reply: Option<NumberedReply> = serde_json::from_str(raw).ok().flatten();
            assert!(reply.is_none(), "strict numbered reply must reject {raw}");
        }
        assert!(serde_json::from_str::<ResolveAliasReply>(r#"{"command":null}"#).is_err());
        assert!(
            serde_json::from_str::<GroupInputReply>(r#"{"chatOnly":true,"target":"elsewhere"}"#)
                .is_err()
        );
    }

    #[tokio::test]
    async fn behavior_answers_only_from_an_active_configured_service() {
        let directory = tempfile::tempdir().unwrap();
        let mut spec = ScriptedPluginSpec::new();
        spec.services.insert(
            "im.test:render_live".to_owned(),
            ScriptedAction::ok(r#"{"markdown":"live text"}"#),
        );
        spec.services.insert(
            "im.test:numbered_interactions".to_owned(),
            ScriptedAction::ok(r#"{"numbered":true}"#),
        );
        spec.services.insert(
            "im.test:resolve_alias".to_owned(),
            ScriptedAction::ok(r#"{"command":"status"}"#),
        );
        spec.services.insert(
            "im.test:group_input".to_owned(),
            ScriptedAction::ok(r#"{"chatOnly":true}"#),
        );
        std::fs::write(
            directory.path().join("plugin.wasm"),
            build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        let mut plugins = PluginManager::empty();
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2, "id": "test-behavior", "version": "0.1.0", "provides": ["im.test"],
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"},
        }))
        .unwrap();
        plugins
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();
        let plugins = Arc::new(plugins);
        let behavior = Behavior::new(plugins.clone(), "im.test");
        let missing = Behavior::new(plugins.clone(), "im.unknown");

        assert_eq!(
            behavior.render_live("bot", "native").await.as_deref(),
            Some("live text")
        );
        assert_eq!(behavior.render_live("bot", "  ").await, None);
        assert!(behavior.numbered_interactions("bot").await);
        assert_eq!(
            behavior.resolve_alias("bot", "st").await.as_deref(),
            Some("status")
        );
        assert_eq!(behavior.resolve_alias("bot", " ").await, None);
        assert!(behavior.group_input("bot", true).await);

        assert_eq!(missing.render_live("bot", "native").await, None);
        assert!(!missing.numbered_interactions("bot").await);
        assert_eq!(missing.resolve_alias("bot", "st").await, None);
        assert!(!missing.group_input("bot", true).await);

        // Oversized instance names never reach the provider.
        assert_eq!(
            behavior
                .render_live(&"x".repeat(MAX_INSTANCE_BYTES + 1), "native")
                .await,
            None
        );

        plugins
            .set_plugin_enabled("test-behavior", false)
            .await
            .unwrap();
        assert!(!behavior.numbered_interactions("bot").await);
        assert!(!behavior.group_input("bot", true).await);
    }
}
