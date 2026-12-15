//! Optional, content-free diagnostics for changes in the submitted prompt prefix.

use std::{
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    sync::{LazyLock, Mutex},
};

use super::{ProviderCallContext, ProviderRequestOptions};
use serde_json::Value;

// Per-process random keys prevent matching prompt fragments against a dictionary of
// known strings. No input digest, credential or cache key is written to the log.
static HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
static PREVIOUS: Mutex<VecDeque<(u64, Prefix)>> = Mutex::new(VecDeque::new());
const MAX_ITEMS: usize = 4096;

struct Prefix {
    route: u64,
    settings: u64,
    system: u64,
    tools: u64,
    input: Vec<u64>,
    len: usize,
}

pub(super) fn enabled() -> bool {
    std::env::var_os("VANORA_CACHE_TRACE").is_some_and(|value| value == "1")
}

pub(super) fn request(
    options: &ProviderRequestOptions,
    context: &ProviderCallContext,
    body: &Value,
) {
    if !enabled() {
        return;
    }
    let Some(session) = options.session_id.as_deref() else {
        return;
    };
    let id = HASH.hash_one(session);
    let input = ["input", "messages", "inputs"]
        .into_iter()
        .find_map(|key| body[key].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let prefix = Prefix {
        route: HASH.hash_one((
            &context.provider,
            &context.api,
            &context.model,
            &body["prompt_cache_key"],
        )),
        settings: HASH.hash_one((
            &body["reasoning"],
            &body["service_tier"],
            &body["tool_choice"],
            &body["prompt_cache_retention"],
            &body["prompt_cache_options"],
        )),
        system: HASH.hash_one((
            &body["system"],
            &body["instructions"],
            input
                .first()
                .filter(|first| matches!(first["role"].as_str(), Some("developer" | "system"))),
        )),
        tools: HASH.hash_one(&body["tools"]),
        input: input
            .iter()
            .take(MAX_ITEMS)
            .map(|item| HASH.hash_one(item))
            .collect(),
        len: input.len(),
    };
    let mut history = PREVIOUS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (change, common) = if let Some((_, prior)) = history
        .iter()
        .position(|(key, _)| *key == id)
        .and_then(|index| history.remove(index))
    {
        let common = prior
            .input
            .iter()
            .zip(&prefix.input)
            .take_while(|(a, b)| a == b)
            .count();
        let change = if prior.route != prefix.route {
            "route"
        } else if prior.settings != prefix.settings {
            "settings"
        } else if prior.system != prefix.system {
            "system"
        } else if prior.tools != prefix.tools {
            "tools"
        } else if common == prior.len {
            "prefix-preserved"
        } else if common == MAX_ITEMS {
            "comparison-limit"
        } else {
            "history"
        };
        (change, common)
    } else {
        ("first", 0)
    };
    if history.len() >= 64 {
        history.pop_front();
    }
    history.push_back((id, prefix));
    drop(history);
    log::info!(
        "vanora cache request session={id:016x} api={} change={change} common_items={common} items={} keyed={}",
        context.api,
        input.len(),
        body["prompt_cache_key"].is_string()
    );
}

pub(super) fn usage(options: &ProviderRequestOptions, usage: &crate::runtime::ProviderUsage) {
    if !enabled() {
        return;
    }
    if let Some(session) = options.session_id.as_deref() {
        log::info!(
            "vanora cache usage session={:016x} input={} read={:?} write={:?}",
            HASH.hash_one(session),
            usage.input_tokens,
            (!usage.cache_read_unreported).then_some(usage.cache_read_tokens),
            (!usage.cache_write_unreported).then_some(usage.cache_write_tokens)
        );
    }
}
