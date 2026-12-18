//! Discover selectable chat and classifier models from a llama.cpp router.
//!
//! Discovery reads the template only for loaded or sleeping models. Asking
//! the router to load a model merely to populate the picker would evict
//! other models on hosts with a small slot count.

use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::future::try_join_all;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::{
    ModelRecord,
    model_catalog::{RemoteModelCatalogCache, parse_typed_provider_catalog},
};

pub(crate) const ID: &str = "llama.cpp";
pub(crate) const DEFAULT_SERVER: &str = "http://127.0.0.1:9931";
/// Deployment override for the router URL used when nothing is stored or passed.
const DEFAULT_SERVER_ENV: &str = "LLAMA_BASE_URL";

/// The llama.cpp router URL to suggest when none is stored or passed.
///
/// `LLAMA_BASE_URL` is the established deployment setting for the router, so
/// it also supplies the suggested default server and port.
pub(crate) fn default_server() -> String {
    default_server_from(|key| std::env::var(key).ok())
}

fn default_server_from(lookup: impl Fn(&str) -> Option<String>) -> String {
    lookup(DEFAULT_SERVER_ENV)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER.to_owned())
}

pub(crate) fn server_url(value: &str) -> Result<String> {
    let mut url = Url::parse(value.trim()).context("invalid llama.cpp server URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("llama.cpp requires an HTTP(S) server URL without credentials");
    }
    url.set_query(None);
    url.set_fragment(None);
    let root = url.as_str().trim_end_matches('/');
    Ok(root.strip_suffix("/v1").unwrap_or(root).to_owned())
}

#[derive(Deserialize)]
struct Catalog {
    data: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    id: String,
    status: Status,
    source: Option<String>,
    context_length: Option<u64>,
    meta: Option<Meta>,
    architecture: Option<Architecture>,
}

#[derive(Deserialize)]
struct Status {
    value: String,
    failed: Option<bool>,
    args: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Meta {
    n_ctx: Option<u64>,
    n_ctx_train: Option<u64>,
}

#[derive(Deserialize)]
struct Architecture {
    input_modalities: Option<Vec<String>>,
    output_modalities: Option<Vec<String>>,
}

impl Entry {
    fn loaded(&self) -> bool {
        matches!(self.status.value.as_str(), "loaded" | "sleeping")
    }

    fn args(&self) -> impl Iterator<Item = (&str, &str)> {
        self.status
            .args
            .as_deref()
            .unwrap_or_default()
            .windows(2)
            .map(|pair| (pair[0].as_str(), pair[1].as_str()))
    }

    fn context(&self, cached: Option<u64>) -> u64 {
        let runtime = self.meta.as_ref().and_then(|meta| meta.n_ctx);
        let configured = self.args().find_map(|(flag, value)| {
            if matches!(flag, "--ctx-size" | "-ctx" | "-c") {
                value.parse::<u64>().ok().filter(|size| *size > 0)
            } else {
                None
            }
        });
        let trained = self.meta.as_ref().and_then(|meta| meta.n_ctx_train);
        [runtime, configured, cached, trained, self.context_length]
            .into_iter()
            .flatten()
            .find(|size| *size > 0)
            .unwrap_or(128_000)
    }

    fn output(&self, modality: &str) -> bool {
        self.architecture
            .as_ref()
            .and_then(|a| a.output_modalities.as_ref())
            .is_some_and(|items| items.iter().any(|v| v == modality))
    }

    fn images(&self) -> bool {
        self.architecture
            .as_ref()
            .and_then(|a| a.input_modalities.as_ref())
            .is_some_and(|items| items.iter().any(|v| v == "image"))
    }
}

#[derive(Default)]
struct Presets<'a> {
    main: Vec<(String, &'a str)>,
    draft: Vec<(String, &'a str)>,
}

impl<'a> Presets<'a> {
    fn from_catalog(catalog: &'a [Entry]) -> Self {
        let mut presets = Self::default();
        for model in catalog
            .iter()
            .filter(|m| m.source.as_deref() == Some("preset"))
        {
            for (flag, repo) in model.args() {
                let entries = match flag {
                    "--hf-repo" => &mut presets.main,
                    "--hf-repo-draft" => &mut presets.draft,
                    _ => continue,
                };
                entries.push((repo.to_ascii_lowercase(), &model.id));
            }
        }
        presets
    }

    fn presentation(&self, model: &Entry) -> (i64, Option<String>) {
        match model.source.as_deref() {
            Some("preset") => (0, Some("preset".into())),
            Some("models_dir") => (0, Some("models-dir".into())),
            Some("cache") => {
                let id = model.id.to_ascii_lowercase();
                // Without an explicit quantization every cached tag is a candidate.
                let matches = |(repo, _): &&(String, &str)| {
                    if repo.contains(':') {
                        id == *repo
                    } else {
                        id.split_once(':').is_some_and(|(prefix, _)| prefix == repo)
                    }
                };
                if let Some((_, preset)) = self.main.iter().find(matches) {
                    (2, Some(format!("hf cache · same repo as {preset}")))
                } else if let Some((_, preset)) = self.draft.iter().find(matches) {
                    (3, Some(format!("hf cache · draft for {preset}")))
                } else {
                    (1, Some("hf cache".into()))
                }
            }
            _ => (0, None),
        }
    }
}

fn apply_thinking(model: &mut Value, props: &Value) {
    let levels = props["chat_template_caps"]["reasoning_effort_levels"].as_array();
    let supports = |level: &str| levels.is_some_and(|levels| levels.iter().any(|v| v == level));
    let efforts = ["minimal", "low", "medium", "high", "xhigh", "max"];
    if efforts.iter().any(|level| supports(level)) {
        model["reasoning"] = json!(true);
        let mut map = json!({});
        if supports("none") {
            map["off"] = json!("none");
        }
        for level in efforts {
            map[level] = json!(supports(level).then_some(level));
        }
        model["thinkingLevelMap"] = map;
        model["compat"]["thinkingFormat"] = json!("chat-template");
        model["compat"]["chatTemplateKwargs"] = json!({
            "enable_thinking": {"$var": "thinking.enabled"},
            "reasoning_effort": {"$var": "thinking.effort"}
        });
    } else if props["chat_template"]
        .as_str()
        .is_some_and(|value| value.contains("enable_thinking"))
    {
        model["reasoning"] = json!(true);
        model["thinkingLevelMap"] = json!({
            "off": "off", "minimal": null, "low": null, "medium": "medium",
            "high": null, "xhigh": null, "max": null
        });
        model["compat"]["thinkingFormat"] = json!("qwen-chat-template");
    }
}

fn restore_thinking(model: &mut Value, cached: &ModelRecord) {
    model["reasoning"] = json!(cached.capabilities.reasoning);
    if let Some(levels) = &cached.thinking_level_map {
        model["thinkingLevelMap"] = json!(levels);
    }
    if let Some(compat) = &cached.compat {
        for key in ["thinkingFormat", "chatTemplateKwargs"] {
            if let Some(value) = compat.get(key) {
                model["compat"][key] = value.clone();
            }
        }
    }
}

pub(crate) struct Router<'a> {
    client: Client,
    server: String,
    key: Option<&'a str>,
}

impl<'a> Router<'a> {
    pub(crate) fn new(url: &str, key: Option<&'a str>) -> Result<Self> {
        Ok(Self {
            client: super::http_client::shared_provider_client()?,
            server: server_url(url)?,
            key: key.filter(|key| !key.is_empty() && *key != "local"),
        })
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        model: Option<&str>,
    ) -> Result<T> {
        let mut request = self
            .client
            .get(format!("{}{path}", self.server))
            .timeout(Duration::from_secs(15));
        if let Some(key) = self.key {
            request = request.bearer_auth(key);
        }
        if let Some(id) = model {
            request = request.query(&[("model", id), ("autoload", "false")]);
        }
        request
            .send()
            .await?
            .error_for_status()?
            .json::<T>()
            .await
            .with_context(|| format!("invalid llama.cpp {path} response, expected router mode"))
    }

    pub(crate) async fn validate(&self) -> Result<()> {
        self.get::<Catalog>("/models", None).await?;
        Ok(())
    }

    pub(crate) async fn discover(
        &self,
        stored: Option<&RemoteModelCatalogCache>,
    ) -> Result<RemoteModelCatalogCache> {
        let Catalog { data } = self.get("/models", None).await?;
        let autoload = data.iter().any(|m| m.status.value == "unloaded")
            && self
                .get::<Value>("/props", None)
                .await
                .is_ok_and(|props| props["models_autoload"] == true);
        let presets = Presets::from_catalog(&data);
        let inference_url = format!("{}/v1", self.server);
        let cached: HashMap<_, _> = stored
            .into_iter()
            .flat_map(|catalog| &catalog.models)
            .filter(|model| model.base_url.as_deref() == Some(inference_url.as_str()))
            .map(|model| (model.id.as_str(), model))
            .collect();
        let mut models = Vec::new();
        let mut props = Vec::new();
        for entry in &data {
            let can_load =
                autoload && entry.status.value == "unloaded" && entry.status.failed != Some(true);
            if !entry.loaded() && !can_load {
                continue;
            }
            let cached = cached.get(entry.id.as_str());
            let context = entry.context(cached.map(|m| m.context_window));
            let decision = entry.output("decisions");
            let (rank, label) = presets.presentation(entry);
            let mut common = json!({
                "id": entry.id, "name": entry.id, "provider": ID, "rank": rank,
                "contextWindow": context, "baseUrl": inference_url,
                "input": if entry.images() { vec!["text", "image"] } else { vec!["text"] },
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
            });
            if let Some(label) = label {
                common["label"] = json!(label);
            }
            let mut classifier = common.clone();
            classifier["type"] = json!("classifier");
            if decision {
                classifier["api"] = json!("typesafe-system-one");
                if entry.images() {
                    classifier["compat"] =
                        json!({"imageInput": "images", "sendImageOptInHeader": false});
                }
            } else {
                classifier["api"] = json!("llama-cpp-classify");
                classifier["input"] = json!(["text"]);
                classifier["baseUrl"] = json!(self.server);
            }
            models.push(classifier);
            if decision && !entry.output("text") {
                continue;
            }
            let mut model = common;
            model["api"] = json!("openai-completions");
            model["maxTokens"] = json!(context);
            model["reasoning"] = json!(false);
            model["compat"] = json!({
                "supportsStore": false, "supportsUsageInStreaming": true,
                "supportsStrictMode": false, "maxTokensField": "max_tokens",
                "supportsReasoningEffort": false
            });
            if entry.loaded() {
                props.push((models.len(), entry.id.as_str()));
            } else if let Some(previous) = cached {
                restore_thinking(&mut model, previous);
            }
            models.push(model);
        }
        // A large router catalog should not launch one HTTP connection per model.
        for batch in props.chunks(8) {
            let mut requests = Vec::with_capacity(batch.len());
            for &(_, id) in batch {
                requests.push(self.get::<Value>("/props", Some(id)));
            }
            let results = try_join_all(requests).await?;
            for (&(index, _), props) in batch.iter().zip(results) {
                apply_thinking(&mut models[index], &props);
            }
        }
        let catalog = parse_typed_provider_catalog(ID, Value::Array(models))?;
        Ok(RemoteModelCatalogCache {
            models: catalog.models,
            classifiers: catalog.classifiers,
            raw_typed_models: catalog.raw_typed_models,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SERVER, default_server_from};

    /// `LLAMA_BASE_URL` also supplies the server a deployment suggests when
    /// the user has not configured one, and the loopback URL remains the
    /// default when the variable is absent or empty.
    #[test]
    fn default_server_follows_the_environment_and_keeps_the_loopback_default() {
        assert_eq!(default_server_from(|_: &str| None), DEFAULT_SERVER);
        assert_eq!(
            default_server_from(|_: &str| Some("http://localhost:8080".to_owned())),
            "http://localhost:8080"
        );
        assert_eq!(
            default_server_from(|_: &str| Some("   ".to_owned())),
            DEFAULT_SERVER
        );
    }
}
