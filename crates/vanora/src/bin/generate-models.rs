//! Generate a Pi-shaped chat model catalog from models.dev.
//!
//! Pi builds its catalog with `packages/ai/catalog/generate.ts`, which maps
//! models.dev entries through per-provider rules. Vanora's checked-in catalog
//! is Pi's published snapshot, so this tool is the local equivalent: it maps
//! the same models.dev source onto Vanora's provider registry and can merge
//! the result over an existing Pi catalog to retain compatibility data.
//!
//! Usage:
//!   cargo run -p vanora --bin generate-models -- \
//!     [--input <path-or-url>] [--output <file>] [--merge <catalog.json>] [--strict]

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use vanora::runtime::{
    ProviderApi, ProviderSpec, all_providers, classifier_models, static_image_models, static_models,
};

const DEFAULT_INPUT: &str = "https://models.dev/api.json";
const DEFAULT_OUTPUT: &str = "target/models-dev.generated.json";
const MINIMUM_GENERATED_MODELS: usize = 100;

struct Args {
    input: String,
    output: PathBuf,
    merge: Option<PathBuf>,
    merge_bundled: bool,
    bundle: Option<PathBuf>,
    strict: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        input: DEFAULT_INPUT.to_owned(),
        output: PathBuf::from(DEFAULT_OUTPUT),
        merge: None,
        merge_bundled: false,
        bundle: None,
        strict: false,
    };
    let mut values = env::args().skip(1);
    while let Some(argument) = values.next() {
        match argument.as_str() {
            "--input" => {
                args.input = values.next().context("--input requires a path or URL")?;
            }
            "--output" => {
                args.output = PathBuf::from(values.next().context("--output requires a path")?);
            }
            "--merge" => {
                args.merge = Some(PathBuf::from(
                    values.next().context("--merge requires a catalog path")?,
                ));
            }
            "--merge-bundled" => args.merge_bundled = true,
            "--bundle" => {
                args.bundle = Some(PathBuf::from(
                    values.next().context("--bundle requires a directory")?,
                ));
            }
            "--strict" => args.strict = true,
            "--help" | "-h" => {
                println!(
                    "Usage: generate-models [--input <path-or-url>] [--output <file>] \
                     [--merge <catalog.json>] [--merge-bundled] [--bundle <dir>] [--strict]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}; use --help"),
        }
    }
    if args.merge.is_some() && args.merge_bundled {
        bail!("--merge and --merge-bundled cannot be combined");
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let bytes = read_input(&args.input).await?;
    let models_dev: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse models.dev catalog from {}", args.input))?;
    let merged = match (&args.merge, args.merge_bundled) {
        (Some(path), _) => {
            let contents =
                fs::read(path).with_context(|| format!("read merge catalog {}", path.display()))?;
            Some(
                serde_json::from_slice::<Value>(&contents)
                    .with_context(|| format!("parse merge catalog {}", path.display()))?,
            )
        }
        (None, true) => Some(bundled_catalog()),
        (None, false) => None,
    };
    let (generated, summary) = generate(&models_dev, merged.as_ref(), args.strict)?;
    if let Some(parent) = args
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }
    let serialized =
        serde_json::to_vec_pretty(&generated).context("serialize generated model catalog")?;
    fs::write(&args.output, &serialized)
        .with_context(|| format!("write generated catalog to {}", args.output.display()))?;
    println!(
        "wrote {} · {} providers · {} models",
        args.output.display(),
        summary.providers,
        summary.models
    );
    if !summary.skipped_providers.is_empty() {
        println!(
            "providers without models.dev chat data or a usable endpoint: {}",
            summary.skipped_providers.join(", ")
        );
    }
    if summary.skipped_models > 0 {
        println!(
            "skipped model entries (no tool support or no endpoint): {}",
            summary.skipped_models
        );
    }
    if let Some(directory) = args.bundle.as_ref() {
        write_bundle(directory, &generated)?;
    }
    Ok(())
}

async fn read_input(input: &str) -> Result<Vec<u8>> {
    if input.starts_with("http://") || input.starts_with("https://") {
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .context("create models.dev HTTP client")?
            .get(input)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("fetch {input}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("fetch {input} failed with HTTP {status}");
        }
        return response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .with_context(|| format!("read response body from {input}"));
    }
    fs::read(Path::new(input)).with_context(|| format!("read {input}"))
}

fn bundled_catalog() -> Value {
    let mut providers = BTreeMap::<String, Vec<Value>>::new();
    for model in static_models() {
        providers.entry(model.provider.clone()).or_default().push(
            model.to_pi_model_value().unwrap_or_else(|_| {
                json!({
                    "id": model.id,
                    "provider": model.provider,
                    "api": model.api,
                })
            }),
        );
    }
    Value::Object(
        providers
            .into_iter()
            .map(|(provider, models)| (provider, Value::Array(models)))
            .collect(),
    )
}

fn write_bundle(directory: &Path, generated: &Value) -> Result<()> {
    let mut all = generated.as_object().cloned().unwrap_or_default();
    for model in static_image_models() {
        if let Some(entry) = model.original_pi_catalog_entry() {
            push_provider_entry(&mut all, &model.provider, entry);
        }
    }
    for model in classifier_models(None) {
        if let Some(entry) = model.original_pi_catalog_entry() {
            push_provider_entry(&mut all, &model.provider, entry);
        }
    }
    let catalog = Value::Object(all);
    let bytes = serde_json::to_vec(&catalog).context("serialize bundled model catalog")?;
    let digest = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let revision = format!("sha256-{digest}");
    fs::create_dir_all(directory)
        .with_context(|| format!("create bundle directory {}", directory.display()))?;
    let file_name = format!("pi-catalog-{revision}.json");
    let catalog_path = directory.join(&file_name);
    fs::write(&catalog_path, &bytes)
        .with_context(|| format!("write bundled catalog to {}", catalog_path.display()))?;

    let counts = catalog_counts(&catalog);
    let manifest = json!({
        "source": format!("{DEFAULT_INPUT} (generated; image and classifier entries from the previous bundled catalog)"),
        "revision": revision,
        "sha256": digest,
        "lastModified": bundled_last_modified(),
        "retrievedOn": today_utc(),
        "payloadBytes": bytes.len(),
        "providerCount": counts.providers,
        "totalModelCount": counts.total,
        "modelCounts": counts.model_counts,
        "apiCounts": counts.api_counts,
        "providerModelCounts": counts.provider_counts,
    });
    let manifest_path = directory.join("pi-catalog-manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).context("serialize catalog manifest")?,
    )
    .with_context(|| format!("write catalog manifest to {}", manifest_path.display()))?;
    println!(
        "wrote bundle {} · {} · update include_str! in runtime/model_catalog/mod.rs to {file_name}",
        catalog_path.display(),
        manifest_path.display()
    );
    Ok(())
}

struct CatalogCounts {
    providers: usize,
    total: usize,
    model_counts: Value,
    api_counts: Value,
    provider_counts: Value,
}

fn push_provider_entry(all: &mut Map<String, Value>, provider: &str, entry: &Value) {
    let list = all
        .entry(provider.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = list.as_array_mut() {
        list.push(entry.clone());
    }
}

fn catalog_counts(catalog: &Value) -> CatalogCounts {
    let mut model_counts = Map::new();
    let mut api_counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut provider_counts = Map::new();
    let mut total = 0;
    let Some(providers) = catalog.as_object() else {
        return CatalogCounts {
            providers: 0,
            total: 0,
            model_counts: Value::Object(model_counts),
            api_counts: Value::Object(Map::new()),
            provider_counts: Value::Object(provider_counts),
        };
    };
    for (provider, models) in providers {
        let Some(models) = models.as_array() else {
            continue;
        };
        let mut per_provider = Map::new();
        for model in models {
            let model_type = model.get("type").and_then(Value::as_str).unwrap_or("chat");
            let api = model
                .get("api")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            total += 1;
            let next = model_counts
                .get(model_type)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            model_counts.insert(model_type.to_owned(), json!(next + 1));
            api_counts
                .entry(model_type.to_owned())
                .or_default()
                .entry(api.to_owned())
                .and_modify(|count| *count += 1)
                .or_insert(1);
            let provider_count = per_provider
                .get(model_type)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            per_provider.insert(model_type.to_owned(), json!(provider_count + 1));
        }
        provider_counts.insert(provider.clone(), Value::Object(per_provider));
    }
    CatalogCounts {
        providers: providers.len(),
        total,
        model_counts: Value::Object(model_counts),
        api_counts: Value::Object(
            api_counts
                .into_iter()
                .map(|(model_type, apis)| {
                    (
                        model_type,
                        Value::Object(
                            apis.into_iter()
                                .map(|(api, count)| (api, json!(count)))
                                .collect(),
                        ),
                    )
                })
                .collect(),
        ),
        provider_counts: Value::Object(provider_counts),
    }
}

fn bundled_last_modified() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/runtime/model_catalog/pi-catalog-manifest.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        .and_then(|manifest| manifest.get("lastModified").cloned())
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "Thu, 01 Jan 1970 00:00:00 GMT".to_owned())
}

fn today_utc() -> String {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[derive(Debug, Default)]
struct Summary {
    providers: usize,
    models: usize,
    skipped_providers: Vec<String>,
    skipped_models: usize,
}

fn generate(models_dev: &Value, merge: Option<&Value>, strict: bool) -> Result<(Value, Summary)> {
    let existing = existing_catalog(merge);
    let mut output = BTreeMap::<String, Vec<Value>>::new();
    let mut summary = Summary::default();

    for spec in all_providers() {
        if spec.chat_apis.is_empty() {
            continue;
        }
        let source_models = models_dev
            .get(spec.id)
            .and_then(|provider| provider.get("models"))
            .and_then(Value::as_object);
        let existing_models = existing.get(spec.id);
        if source_models.is_none() && existing_models.is_none() {
            summary.skipped_providers.push(spec.id.to_owned());
            if strict {
                bail!("models.dev has no models for provider {:?}", spec.id);
            }
            continue;
        }

        let mut provider_models = BTreeMap::<String, Value>::new();
        if let Some(models) = existing_models {
            for model in models {
                if let Some(id) = model.get("id").and_then(Value::as_str) {
                    provider_models.insert(id.to_owned(), model.clone());
                }
            }
        }
        if let Some(models) = source_models {
            for (id, source) in models {
                if !tool_capable(source) {
                    summary.skipped_models += 1;
                    continue;
                }
                match provider_models.get_mut(id) {
                    Some(existing_model) => {
                        merge_model(existing_model, source);
                    }
                    None => {
                        let Some(model) = new_model(spec, id, source) else {
                            summary.skipped_models += 1;
                            continue;
                        };
                        provider_models.insert(id.clone(), model);
                    }
                }
            }
        }
        if provider_models.is_empty() {
            summary.skipped_providers.push(spec.id.to_owned());
            if strict {
                bail!("no models could be generated for provider {:?}", spec.id);
            }
            continue;
        }
        summary.providers += 1;
        summary.models += provider_models.len();
        output.insert(
            spec.id.to_owned(),
            provider_models.into_values().collect::<Vec<_>>(),
        );
    }

    if strict && summary.models < MINIMUM_GENERATED_MODELS {
        bail!(
            "refusing to write {} models; expected at least {MINIMUM_GENERATED_MODELS}",
            summary.models
        );
    }
    Ok((
        Value::Object(
            output
                .into_iter()
                .map(|(provider, models)| (provider, Value::Array(models)))
                .collect(),
        ),
        summary,
    ))
}

fn existing_catalog(value: Option<&Value>) -> BTreeMap<String, Vec<Value>> {
    let mut catalog = BTreeMap::<String, Vec<Value>>::new();
    let Some(value) = value else {
        return catalog;
    };
    if let Some(object) = value.as_object() {
        for (provider, models) in object {
            let Some(models) = models.as_array() else {
                continue;
            };
            catalog
                .entry(provider.clone())
                .or_default()
                .extend(models.iter().cloned());
        }
    }
    catalog
}

fn tool_capable(source: &Value) -> bool {
    if source
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "chat")
    {
        return false;
    }
    source
        .get("tool_call")
        .and_then(Value::as_bool)
        .or_else(|| {
            source
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("tools"))
                .and_then(|tools| tools.get("supported"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(true)
}

fn new_model(spec: &ProviderSpec, id: &str, source: &Value) -> Option<Value> {
    let base_url = spec.base_url?;
    let api = preferred_api(spec)?;
    let mut model = Map::new();
    model.insert("id".to_owned(), Value::String(id.to_owned()));
    model.insert(
        "name".to_owned(),
        Value::String(
            source
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_owned(),
        ),
    );
    model.insert("api".to_owned(), Value::String(api.as_str().to_owned()));
    model.insert("provider".to_owned(), Value::String(spec.id.to_owned()));
    model.insert("baseUrl".to_owned(), Value::String(base_url.to_owned()));
    insert_upstream_fields(&mut model, source);
    model.insert("type".to_owned(), Value::String("chat".to_owned()));
    Some(Value::Object(model))
}

fn merge_model(existing: &mut Value, source: &Value) {
    let Some(model) = existing.as_object_mut() else {
        return;
    };
    if let Some(name) = source
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        model.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    insert_upstream_fields(model, source);
    model.insert("type".to_owned(), Value::String("chat".to_owned()));
}

fn insert_upstream_fields(model: &mut Map<String, Value>, source: &Value) {
    let reasoning = source
        .get("reasoning")
        .and_then(Value::as_bool)
        .or_else(|| {
            source
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("reasoning"))
                .and_then(|reasoning| reasoning.get("supported"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    model.insert("reasoning".to_owned(), Value::Bool(reasoning));

    let input = source
        .get("modalities")
        .and_then(|modalities| modalities.get("input"))
        .and_then(Value::as_array);
    let image = input.is_some_and(|inputs| {
        inputs.iter().any(|input| {
            input
                .as_str()
                .is_some_and(|modality| modality == "image" || modality.starts_with("image/"))
        })
    });
    model.insert(
        "input".to_owned(),
        if image {
            json!(["text", "image"])
        } else {
            json!(["text"])
        },
    );

    if let Some(cost) = source.get("cost").and_then(Value::as_object) {
        let mut value = Map::new();
        for (target, source_key) in [
            ("input", "input"),
            ("output", "output"),
            ("cacheRead", "cache_read"),
            ("cacheWrite", "cache_write"),
        ] {
            let price = cost.get(source_key).and_then(Value::as_f64).unwrap_or(0.0);
            value.insert(target.to_owned(), json!(price));
        }
        if let Some(tiers) = model
            .get("cost")
            .and_then(|cost| cost.get("tiers"))
            .cloned()
        {
            value.insert("tiers".to_owned(), tiers);
        }
        model.insert("cost".to_owned(), Value::Object(value));
    }

    let limit = source.get("limit").and_then(Value::as_object);
    if let Some(context) = limit
        .and_then(|limit| limit.get("context"))
        .and_then(Value::as_u64)
    {
        model.insert("contextWindow".to_owned(), json!(context));
    }
    if let Some(output) = limit
        .and_then(|limit| limit.get("output"))
        .and_then(Value::as_u64)
    {
        model.insert("maxTokens".to_owned(), json!(output));
    }
}

fn preferred_api(spec: &ProviderSpec) -> Option<ProviderApi> {
    if spec.chat_apis.len() == 1 {
        return spec.chat_apis.first().copied();
    }
    spec.chat_apis
        .iter()
        .copied()
        .find(|api| *api == ProviderApi::OpenAiCompletions)
        .or_else(|| spec.chat_apis.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        json!({
            "anthropic": {
                "models": {
                    "claude-test": {
                        "id": "claude-test",
                        "name": "Claude Test",
                        "reasoning": true,
                        "tool_call": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "limit": {"context": 200000, "output": 64000},
                        "cost": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75}
                    },
                    "claude-no-tools": {
                        "id": "claude-no-tools",
                        "name": "Claude No Tools",
                        "tool_call": false
                    }
                }
            },
            "openai": {
                "models": {
                    "gpt-test": {
                        "id": "gpt-test",
                        "name": "GPT Test",
                        "reasoning": false,
                        "tool_call": true,
                        "modalities": {"input": ["text"], "output": ["text"]},
                        "limit": {"context": 128000, "output": 16384},
                        "cost": {"input": 1.25, "output": 10.0}
                    }
                }
            }
        })
    }

    #[test]
    fn maps_tool_capable_models_dev_entries_to_pi_shape() {
        let (catalog, summary) = generate(&fixture(), None, false).expect("generate");
        assert_eq!(summary.models, 2);
        let claude = &catalog["anthropic"][0];
        assert_eq!(claude["id"], "claude-test");
        assert_eq!(claude["api"], "anthropic-messages");
        assert_eq!(claude["provider"], "anthropic");
        assert_eq!(claude["baseUrl"], "https://api.anthropic.com");
        assert_eq!(claude["reasoning"], Value::Bool(true));
        assert_eq!(claude["input"], json!(["text", "image"]));
        assert_eq!(claude["contextWindow"], 200000);
        assert_eq!(claude["maxTokens"], 64000);
        assert_eq!(claude["cost"]["cacheRead"], 0.3);
        assert_eq!(claude["type"], "chat");

        let gpt = &catalog["openai"][0];
        assert_eq!(gpt["id"], "gpt-test");
        assert_eq!(gpt["api"], "openai-responses");
        assert_eq!(gpt["input"], json!(["text"]));
    }

    #[test]
    fn merge_preserves_pi_only_fields_and_updates_upstream_values() {
        let existing = json!({
            "anthropic": [{
                "id": "claude-test",
                "name": "Old Name",
                "api": "anthropic-messages",
                "provider": "anthropic",
                "baseUrl": "https://proxy.example.com",
                "reasoning": false,
                "input": ["text"],
                "contextWindow": 1000,
                "maxTokens": 100,
                "cost": {"input": 1.0, "output": 1.0, "cacheRead": 0.0, "cacheWrite": 0.0},
                "compat": {"supportsStrictTools": true},
                "thinkingLevelMap": {"off": null},
                "type": "chat"
            }]
        });
        let (catalog, _) = generate(&fixture(), Some(&existing), false).expect("generate");
        let claude = &catalog["anthropic"][0];
        assert_eq!(claude["name"], "Claude Test");
        assert_eq!(claude["baseUrl"], "https://proxy.example.com");
        assert_eq!(claude["contextWindow"], 200000);
        assert_eq!(claude["compat"]["supportsStrictTools"], Value::Bool(true));
        assert_eq!(claude["thinkingLevelMap"]["off"], Value::Null);
        assert_eq!(claude["reasoning"], Value::Bool(true));
        assert_eq!(claude["input"], json!(["text", "image"]));
    }

    #[test]
    fn strict_mode_rejects_providers_missing_from_models_dev() {
        let error = generate(&json!({"openai": {"models": {}}}), None, true)
            .expect_err("strict mode rejects missing providers");
        assert!(error.to_string().contains("models.dev has no models"));
    }

    #[test]
    fn civil_dates_and_counts_match_the_catalog_shape() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
        let catalog = json!({
            "a": [
                {"type": "chat", "api": "openai-responses"},
                {"type": "image", "api": "openrouter-images"}
            ],
            "b": [{"api": "openai-completions"}]
        });
        let counts = catalog_counts(&catalog);
        assert_eq!(counts.providers, 2);
        assert_eq!(counts.total, 3);
        assert_eq!(counts.model_counts["chat"], 2);
        assert_eq!(counts.model_counts["image"], 1);
        assert_eq!(counts.api_counts["chat"]["openai-responses"], 1);
        assert_eq!(counts.provider_counts["a"]["image"], 1);
    }

    #[test]
    fn merge_catalog_tolerates_non_provider_entries() {
        let existing = json!({"$schema": "ignored", "anthropic": [{"id": "claude-test"}]});
        let catalog = existing_catalog(Some(&existing));
        assert!(catalog.contains_key("anthropic"));
        assert!(!catalog.contains_key("$schema"));
    }
}
