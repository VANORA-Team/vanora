//! Read-only projections of a persisted or in-memory session.

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::runtime::agent;
use crate::runtime::codemode;
use crate::runtime::export_html;
use crate::runtime::model;
use crate::runtime::model_selection::{
    model_info_value, model_record_for_identity, persisted_session_settings,
    persisted_thinking_selection,
};
use crate::runtime::session_history;
use crate::runtime::{
    BRANCH_SUMMARY_ENTRY_KIND, BranchSummaryData, COMPACTION_ENTRY_KIND, EntryId, GoalState,
    PlanState, SessionEntryLabel, SessionId, SessionStore, ThinkingSelection, TodoState,
    persisted_model_selection, pi_iso_timestamp,
};

/// A cloneable reader for a session's latest saved or in-memory state.
///
/// It can be used while another task mutably owns the corresponding
/// [`crate::runtime::AgentSession`], which lets RPC frontends answer read-only history queries
/// during a model run without borrowing the agent or blocking its command loop.
#[derive(Clone)]
pub struct SessionReadHandle {
    pub(crate) interrupted_goal_entry: Arc<Mutex<Option<EntryId>>>,
    pub(crate) selection: Option<super::session_model::LiveSelection>,
    pub(crate) source: SessionReadSource,
    pub(crate) working_directory: PathBuf,
    pub(crate) compaction_active: Arc<AtomicBool>,
    pub(crate) image_auto_resize: ImageAutoResizeHandle,
    pub(crate) sandbox_capabilities: Arc<RwLock<Option<Value>>>,
}

/// Shared control of image resizing for one session's provider requests.
#[derive(Clone)]
pub struct ImageAutoResizeHandle {
    pub(crate) enabled: Arc<AtomicBool>,
    settings_path: Option<PathBuf>,
}

impl ImageAutoResizeHandle {
    pub(crate) fn new(enabled: bool, settings_path: Option<PathBuf>) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            settings_path,
        }
    }

    /// Read the setting used by the current session.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Apply a session change and optionally save the Core user's default.
    /// A failed save leaves the session value intact.
    pub fn set(&self, enabled: bool, save_default: bool) -> Result<bool> {
        if save_default {
            let path = self
                .settings_path
                .as_deref()
                .context("could not locate the Core user settings file")?;
            crate::runtime::settings::set_image_auto_resize_default_at(path, enabled)?;
        }
        Ok(self.set_enabled(enabled))
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> bool {
        self.enabled.swap(enabled, Ordering::Relaxed) != enabled
    }
}

pub(crate) struct CompactionActivityGuard<'a> {
    active: &'a AtomicBool,
    previous: bool,
}

impl<'a> CompactionActivityGuard<'a> {
    pub(crate) fn enter(active: &'a AtomicBool) -> Self {
        let previous = active.swap(true, Ordering::AcqRel);
        Self { active, previous }
    }
}

impl Drop for CompactionActivityGuard<'_> {
    fn drop(&mut self) {
        self.active.store(self.previous, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) enum SessionReadSource {
    Persistent {
        store: SessionStore,
        id: SessionId,
    },
    Memory {
        snapshot: Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
        /// The id the session will be stored under, absent when no session file will exist.
        id: Option<SessionId>,
        saved: Option<Arc<AtomicBool>>,
        store: Option<SessionStore>,
    },
}

/// Cloneable control for reading and changing one session's display name.
#[derive(Clone)]
pub struct SessionNameHandle {
    pub(crate) state: Arc<Mutex<SessionNameState>>,
    pub(crate) read_snapshot: Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
}

#[derive(Default)]
pub(crate) struct SessionNameState {
    pub(crate) name: Option<String>,
    pub(crate) persistence: Option<(SessionStore, SessionId)>,
}

impl SessionNameHandle {
    /// Identify the current conversation, including an in-memory conversation without a file.
    pub fn session_id(&self) -> SessionId {
        self.read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
    }

    /// Return the current display name, if one is set.
    pub fn get(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone()
    }

    /// Set the display name. Empty or whitespace-only names are rejected,
    /// matching Pi's RPC behavior.
    pub fn set(&self, name: &str) -> Result<()> {
        self.update(name, None).map(|_| ())
    }

    pub(crate) fn set_if_unnamed(&self, session_id: SessionId, name: &str) -> Result<bool> {
        self.update(name, Some(session_id))
    }

    fn update(&self, name: &str, unnamed_session: Option<SessionId>) -> Result<bool> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("Session name cannot be empty");
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep the name update and first draft write ordered by the snapshot lock.
        let mut snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(expected) = unnamed_session
            && (snapshot.id != expected || state.name.is_some())
        {
            return Ok(false);
        }
        let mut existing = None;
        if let Some((store, id)) = &state.persistence
            && store.session_path(*id).try_exists()?
        {
            if unnamed_session.is_some() {
                existing = store.set_display_name_if_unnamed(*id, name)?;
            } else {
                store.set_display_name(*id, name)?;
            }
        }
        let changed = existing.is_none();
        let name = existing.unwrap_or_else(|| name.to_owned());
        if let Some(metadata) = snapshot.metadata.0.as_object_mut() {
            metadata.insert("name".to_owned(), Value::String(name.clone()));
        }
        state.name = Some(name);
        Ok(changed)
    }
}

/// A consistent view of the active conversation and its recorded entries.
#[derive(Clone, Debug)]
pub struct SessionReadSnapshot {
    pub session_id: Option<SessionId>,
    pub session_name: Option<String>,
    pub message_count: usize,
    pub stats: SessionStatsSnapshot,
    /// Pi-shaped model information selected on the active branch.
    pub model: Option<Value>,
    /// The live thinking selection, or the branch choice for a detached reader.
    pub thinking_selection: ThinkingSelection,
    /// Whether automatic context compaction is enabled on the active branch.
    pub auto_compaction_enabled: bool,
    /// Whether automatic transient-error retries are enabled on the active branch.
    pub auto_retry_enabled: bool,
    /// Whether Ultracode multi-agent orchestration mode is enabled on the active branch.
    pub ultracode_enabled: bool,
    pub goal: Value,
    pub todos: Value,
    pub plan: Value,
    pub messages: Vec<Value>,
    pub fork_messages: Vec<Value>,
    pub entries: Vec<Value>,
    /// Current labels by target entry ID, matching Pi's `labelsById` map.
    pub labels: HashMap<String, SessionEntryLabel>,
    pub active_leaf: Option<String>,
    pub last_assistant_text: Option<String>,
}

/// Ordering of siblings in the nested history projection. Roots retain append order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionTreeOrder {
    Append,
    Timestamp,
}

/// Statistics that can be verified from message entries across the
/// session tree. Local and Codex compaction usage is counted from persisted
/// checkpoint records when the provider reports it. `session_file` is `None`
/// because Vanora stores sessions in its own managed store. `context_usage` is
/// filled by [`crate::runtime::AgentSession::session_stats`]; a snapshot read without the live
/// agent leaves it `None`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsSnapshot {
    pub session_file: Option<String>,
    pub session_id: Option<String>,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub tokens: SessionStatsTokens,
    pub cost: f64,
    /// Cost grouped by the `provider/model` label in effect when each usage was
    /// recorded. Usage with no identifiable label is grouped under `unknown`.
    #[serde(default)]
    pub cost_by_model: BTreeMap<String, f64>,
    /// Extra dollars paid to re-bill prompt tokens a cache hit would have served.
    /// Persisted usage carries no such field, so this stays 0 and the session
    /// info omits the row.
    #[serde(default)]
    pub cache_rebilled: f64,
    /// Prompt cache usage grouped by the `provider/model` label in effect when
    /// each usage was recorded, with the labels of [`Self::cost_by_model`].
    #[serde(default)]
    pub cache_by_model: BTreeMap<String, SessionCacheUsage>,
    #[serde(default)]
    pub cache_by_source: BTreeMap<String, SessionCacheUsage>,
    pub context_usage: Option<Value>,
    /// The share of the last response's prompt read from the cache, 0 to 100, from the last
    /// response that reported its usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cache_hit_rate: Option<f64>,
    /// How fast the session's responses were written.
    #[serde(default)]
    pub token_speed: SessionTokenSpeed,
}

/// How fast a session's responses were written, from the timing saved with each of them: the
/// output tokens over the time from the first token to the end of the response. A response saved
/// before its first token's time was recorded counts its whole duration, latency included.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTokenSpeed {
    /// The last timed response's speed, in output tokens per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<f64>,
    /// The last response's time to first token, in milliseconds after the request started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_first_token_ms: Option<u64>,
    /// The output tokens of every timed response.
    pub tokens: u64,
    /// The writing time of every timed response, in seconds.
    pub seconds: f64,
    /// How many responses were timed.
    pub responses: usize,
}

/// A response that was written in less than this is too short to time.
pub const MIN_TIMED_RESPONSE_MS: u64 = 200;

/// A response that streamed fewer tokens than this after its initial arrival burst is too short
/// to separate generation speed from packet jitter.
pub const MIN_TIMED_TOKENS: u64 = 10;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SavedResponseTiming {
    pub output_tokens: u64,
    pub duration_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub writing_ms: Option<u64>,
    pub writing_tokens: Option<u64>,
}

impl SessionTokenSpeed {
    /// Adds one completed response's saved timing. Responses persisted with an explicit active
    /// writing window (`writing_ms` and `writing_tokens`) use that measurement directly so
    /// unstreamed reasoning, initial packet bursts, inter-block pauses, and post-stream server
    /// work do not distort the rate; older entries fall back to `duration_ms - first_token_ms`.
    pub(crate) fn add(&mut self, timing: SavedResponseTiming) {
        if let Some(ms) = timing.first_token_ms {
            self.last_first_token_ms = Some(ms);
        }
        let (tokens, writing_ms) = match (timing.writing_tokens, timing.writing_ms) {
            (Some(tokens), Some(ms)) => (tokens, ms),
            (_, Some(ms)) => (timing.output_tokens, ms),
            _ => {
                let Some(duration_ms) = timing.duration_ms else {
                    return;
                };
                (
                    timing.output_tokens,
                    duration_ms.saturating_sub(timing.first_token_ms.unwrap_or(0)),
                )
            }
        };
        if tokens < MIN_TIMED_TOKENS || writing_ms < MIN_TIMED_RESPONSE_MS {
            return;
        }
        let seconds = writing_ms as f64 / 1_000.0;
        self.last = Some(tokens as f64 / seconds);
        self.tokens = self.tokens.saturating_add(tokens);
        self.seconds += seconds;
        self.responses += 1;
    }
}

pub use crate::protocol::SessionCacheUsage;

impl SessionStatsSnapshot {
    pub fn cache_read_known(&self) -> bool {
        self.tokens.cache_read > 0 || self.cache_by_model.values().any(|usage| usage.known_read)
    }

    pub fn cache_write_known(&self) -> bool {
        self.tokens.cache_write > 0 || self.cache_by_model.values().any(|usage| usage.known_write)
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let prompt = self.tokens.prompt();
        (self.cache_read_known() && prompt > 0)
            .then_some(self.tokens.cache_read as f64 / prompt as f64 * 100.0)
    }
}

/// Token totals included in [`SessionStatsSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
}

impl SessionStatsTokens {
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
}

impl SessionCacheUsage {
    pub(crate) fn add(&mut self, prompt: u64, read: Option<u64>, write: Option<u64>) {
        self.prompt = self.prompt.saturating_add(prompt);
        if let Some(read) = read {
            self.reported_prompt = self.reported_prompt.saturating_add(prompt);
            self.read = self.read.saturating_add(read);
            self.known_read = true;
        }
        if let Some(write) = write {
            self.write = self.write.saturating_add(write);
            self.known_write = true;
        }
    }

    pub fn hit_rate(&self) -> Option<f64> {
        (self.known_read && self.prompt > 0)
            .then_some(self.read as f64 / self.prompt as f64 * 100.0)
    }
}

pub(crate) const MODEL_USAGE_ENTRY_KIND: &str = "model_usage";

pub(crate) fn compute_session_stats(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
    session_id: Option<SessionId>,
) -> SessionStatsSnapshot {
    let mut stats = SessionStatsSnapshot {
        session_id: session_id.map(|id| id.to_string()),
        ..SessionStatsSnapshot::default()
    };
    // Every entry inherits its parent's model, including entries appended
    // after switching back to an ancestor. Intern model labels per change.
    let mut model_labels = vec![header_model_label(&snapshot.metadata.0)];
    let mut entry_models = HashMap::with_capacity(snapshot.entries.len());
    for entry in &snapshot.entries {
        let model_index = if entry.kind == "model_change"
            && let Some(label) = model_change_label(&entry.data)
        {
            model_labels.push(Some(label));
            model_labels.len() - 1
        } else {
            entry
                .parent_id
                .and_then(|parent| entry_models.get(&parent).copied())
                .unwrap_or(0)
        };
        entry_models.insert(entry.id, model_index);
        let model_label = &model_labels[model_index];
        if entry.kind == MODEL_USAGE_ENTRY_KIND {
            if let Some(usage) = entry.data.get("usage").filter(|usage| usage.is_object()) {
                let explicit_label = model_change_label(&entry.data);
                add_session_usage(
                    &mut stats,
                    usage,
                    explicit_label.as_deref().or(model_label.as_deref()),
                    entry.data["reason"].as_str().unwrap_or("auxiliary"),
                );
            }
            continue;
        }
        if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
            if let Some(summary) = BranchSummaryData::from_entry(entry)
                && let Some(usage) = summary.usage.as_ref()
            {
                add_session_usage(&mut stats, usage, model_label.as_deref(), "branch_summary");
            }
            continue;
        }
        if entry.kind == COMPACTION_ENTRY_KIND {
            // The summary request was billed, but a compaction record is not a
            // conversation message. Read usage only from the Pi-shaped field so
            // the copy embedded in `details` cannot be counted twice.
            if let Some(usage) = entry.data.get("usage").filter(|usage| usage.is_object()) {
                add_session_usage(&mut stats, usage, model_label.as_deref(), "compaction");
            }
            continue;
        }
        if entry.kind != "message" {
            continue;
        }
        let payload = entry.data.get("payload");
        let message_type = entry.data.get("type").and_then(Value::as_str);
        if let Some(user) = model::user_entry_content(&entry.data) {
            stats.total_messages = stats.total_messages.saturating_add(1);
            // Pi records RPC bash output as a bashExecution message rather than
            // user input, so it contributes to the total but not user_messages.
            if !user.rpc_bash {
                stats.user_messages = stats.user_messages.saturating_add(1);
            }
            continue;
        }
        if message_type == Some("assistant") && is_compaction_checkpoint_payload(payload) {
            // Checkpoint envelopes are internal storage records, not assistant
            // responses, but their summary request usage was still billed.
            if let Some(payload) = payload {
                let usage = payload
                    .get("usage")
                    .filter(|usage| usage.is_object())
                    .cloned()
                    .or_else(|| compaction_checkpoint_usage(Some(payload)));
                if let Some(usage) = usage {
                    add_session_usage(&mut stats, &usage, model_label.as_deref(), "compaction");
                }
            }
            continue;
        }
        stats.total_messages = stats.total_messages.saturating_add(1);
        match message_type {
            Some("assistant") => {
                stats.assistant_messages = stats.assistant_messages.saturating_add(1);
                let tool_call_count = payload
                    .and_then(|payload| payload.get("replay"))
                    .and_then(|replay| replay.get("content"))
                    .and_then(Value::as_array)
                    .map(|content| {
                        content
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("toolCall")
                            })
                            .count()
                    })
                    .or_else(|| {
                        payload
                            .and_then(|payload| payload.get("tool_calls"))
                            .and_then(Value::as_array)
                            .map(Vec::len)
                    })
                    .unwrap_or_default();
                stats.tool_calls = stats.tool_calls.saturating_add(tool_call_count);
                let usage = payload
                    .and_then(|payload| payload.get("usage"))
                    .filter(|usage| usage.is_object())
                    .or_else(|| {
                        payload
                            .and_then(|payload| payload.get("replay"))
                            .and_then(|replay| replay.get("usage"))
                    });
                if let Some(usage) = usage {
                    let replay_label =
                        payload
                            .and_then(|payload| payload.get("replay"))
                            .and_then(|replay| {
                                let provider = replay.get("provider")?.as_str()?;
                                let model = replay.get("model")?.as_str()?;
                                (!provider.is_empty() && !model.is_empty())
                                    .then(|| format!("{provider}/{model}"))
                            });
                    add_session_usage(
                        &mut stats,
                        usage,
                        replay_label.as_deref().or(model_label.as_deref()),
                        "assistant",
                    );
                    // The last response that reported its usage sets the cache rate and speed a
                    // resumed session opens with. Failed, aborted, and steered turns are skipped.
                    let output_tokens =
                        usage_count(usage, "output_tokens", "output").unwrap_or_default();
                    let replay = payload.and_then(|payload| payload.get("replay"));
                    let stop_reason = payload
                        .and_then(|payload| payload.get("stop_reason"))
                        .and_then(Value::as_str)
                        .or_else(|| {
                            replay
                                .and_then(|replay| replay.get("stopReason"))
                                .and_then(Value::as_str)
                        });
                    if !matches!(stop_reason, Some("error" | "aborted" | "steered")) {
                        let timing = |key: &str| {
                            replay
                                .and_then(|replay| replay.get(key))
                                .and_then(Value::as_u64)
                        };
                        let duration_ms = timing("durationMs");
                        let first_token_ms = timing("firstTokenMs");
                        let writing_ms = timing("writingMs");
                        let writing_tokens = timing("writingTokens");
                        if duration_ms.is_some() || writing_ms.is_some() || first_token_ms.is_some()
                        {
                            stats.token_speed.add(SavedResponseTiming {
                                output_tokens,
                                duration_ms,
                                first_token_ms,
                                writing_ms,
                                writing_tokens,
                            });
                        }
                    }
                }
            }
            Some("tool_result") => {
                stats.tool_results = stats.tool_results.saturating_add(1);
                if let Some(usage) = payload
                    .and_then(|payload| payload.get("replay"))
                    .and_then(|replay| replay.get("usage"))
                {
                    let tool = payload
                        .and_then(|p| p.pointer("/replay/toolName"))
                        .and_then(Value::as_str);
                    let source = if matches!(tool, Some("agent" | "workflow")) {
                        "subagent"
                    } else {
                        "tool"
                    };
                    add_session_usage(&mut stats, usage, model_label.as_deref(), source);
                }
            }
            _ => {}
        }
    }
    stats
}

/// The `provider/model` label recorded in a session header, when both parts exist.
fn header_model_label(metadata: &Value) -> Option<String> {
    let provider = metadata.get("provider").and_then(Value::as_str)?;
    let model = metadata.get("model").and_then(Value::as_str)?;
    Some(format!("{provider}/{model}"))
}

/// The `provider/model` label a `model_change` entry switches to.
fn model_change_label(data: &Value) -> Option<String> {
    let provider = data.get("provider").and_then(Value::as_str)?;
    let model = data.get("modelId").and_then(Value::as_str)?;
    Some(format!("{provider}/{model}"))
}

fn is_compaction_checkpoint_payload(payload: Option<&Value>) -> bool {
    payload
        .and_then(|payload| payload.get("stop_reason"))
        .and_then(Value::as_str)
        .is_some_and(|stop_reason| {
            stop_reason == crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON
                || stop_reason == crate::runtime::model::SERVER_COMPACTION_STOP_REASON
        })
}

fn compaction_checkpoint_usage(payload: Option<&Value>) -> Option<Value> {
    let payload = payload?;
    let stop_reason = payload.get("stop_reason").and_then(Value::as_str)?;
    if stop_reason != crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON
        && stop_reason != crate::runtime::model::SERVER_COMPACTION_STOP_REASON
    {
        return None;
    }

    let response_id = payload.get("response_id").and_then(Value::as_str)?;
    serde_json::from_str::<Value>(response_id)
        .ok()?
        .get("usage")
        .filter(|usage| usage.is_object())
        .cloned()
}

/// Label for usage no header or `model_change` entry attributes to a model.
const UNKNOWN_MODEL_LABEL: &str = "unknown";

/// Reads one token count of a usage record, which a response keeps either in Vanora's snake_case
/// keys or in Pi's camelCase ones.
///
/// `None` means the usage did not report that count, which is not the same as reporting zero: a
/// provider that looked and found no cache tokens reports zero, while a response from a provider
/// that does not count the cache leaves the field out.
fn usage_count(usage: &Value, snake_case: &str, camel_case: &str) -> Option<u64> {
    usage
        .get(snake_case)
        .or_else(|| usage.get(camel_case))
        .and_then(Value::as_u64)
}

fn add_session_usage(
    stats: &mut SessionStatsSnapshot,
    usage: &Value,
    model_label: Option<&str>,
    source: &str,
) {
    let input = usage_count(usage, "input_tokens", "input").unwrap_or_default();
    let output = usage_count(usage, "output_tokens", "output").unwrap_or_default();
    let read = usage_count(usage, "cache_read_tokens", "cacheRead").filter(|count| {
        *count > 0
            || (usage["cache_read_unreported"] != true && usage["cacheReadUnreported"] != true)
    });
    let write = usage_count(usage, "cache_write_tokens", "cacheWrite").filter(|count| {
        *count > 0
            || (usage["cache_write_unreported"] != true && usage["cacheWriteUnreported"] != true)
    });
    let prompt = input
        .saturating_add(read.unwrap_or_default())
        .saturating_add(write.unwrap_or_default());
    let tokens = &mut stats.tokens;
    tokens.input = tokens.input.saturating_add(input);
    tokens.output = tokens.output.saturating_add(output);
    tokens.cache_read = tokens.cache_read.saturating_add(read.unwrap_or_default());
    tokens.cache_write = tokens.cache_write.saturating_add(write.unwrap_or_default());
    tokens.total = tokens.prompt().saturating_add(tokens.output);
    if source == "assistant"
        && prompt > 0
        && let Some(count) = read
    {
        stats.last_cache_hit_rate = Some(count as f64 / prompt as f64 * 100.0);
    }
    let label = model_label.unwrap_or(UNKNOWN_MODEL_LABEL);
    if prompt > 0 {
        stats
            .cache_by_model
            .entry(label.to_owned())
            .or_default()
            .add(prompt, read, write);
        stats
            .cache_by_source
            .entry(source.to_owned())
            .or_default()
            .add(prompt, read, write);
    }
    if let Some(cost) = usage
        .get("cost")
        .and_then(|cost| cost.get("total"))
        .and_then(Value::as_f64)
    {
        stats.cost += cost;
        let bucket = stats.cost_by_model.entry(label.to_owned()).or_insert(0.0);
        *bucket += cost;
    }
}

impl SessionReadSnapshot {
    /// Project flat entries into a nested tree for callers that need it.
    /// The depth budget includes the outer tree array and all encoded values.
    ///
    /// Each entry adds two levels, so a linear session nests as deep as it is
    /// long, and dropping, cloning, or serializing a `Value` recurses once per
    /// level. Keep the budget small enough for the caller's stack, as the RPC
    /// `get_tree` limit does; a tree view can be built from `entries` instead.
    pub fn nested_tree(
        &self,
        order: SessionTreeOrder,
        max_json_depth: usize,
        encode_entry: impl FnMut(&Value) -> Value,
    ) -> Result<Vec<Value>> {
        let mut tree = build_session_tree(&self.entries, order, max_json_depth, encode_entry)?;
        attach_session_tree_labels(&mut tree, &self.labels);
        Ok(tree)
    }

    /// Return every session entry after `since`, in append order. The cursor
    /// must identify an entry in this session; omitting it returns all entries.
    pub fn entries_since(&self, since: Option<&str>) -> Result<Vec<Value>> {
        let start = self.entries_start(since)?;
        Ok(self.entries[start..].to_vec())
    }

    /// The fields Pi's session-entry shape adds for one of
    /// [`SessionReadSnapshot::entries`], with the Pi entry type.
    ///
    /// These fields come back in Pi's field order, with usage in Pi's token
    /// names. Other kinds, and entries missing a field Pi requires, return
    /// `None` so frontends keep them in the stored Vanora shape. The server and
    /// the stdio runtime build their different entry envelopes around these
    /// same fields.
    pub fn pi_entry_fields(entry: &Value) -> Option<(&'static str, Vec<(&'static str, Value)>)> {
        let data = entry.get("data")?;
        let pi_usage = |usage: &Value| {
            crate::runtime::ProviderUsage::deserialize(usage)
                .map(|usage| crate::runtime::pi_events::pi_usage(&usage))
                .unwrap_or_else(|_| usage.clone())
        };
        let mut fields = Vec::new();
        let entry_type = match entry.get("kind").and_then(Value::as_str)? {
            "custom_message" => {
                fields.push(("customType", data.get("customType").cloned()?));
                fields.push(("content", data.get("content").cloned()?));
                fields.push(("display", data.get("display").cloned()?));
                "custom_message"
            }
            "label" => {
                let target_id = data.get("targetId").and_then(Value::as_str)?;
                fields.push(("targetId", Value::String(target_id.to_owned())));
                if let Some(label) = data.get("label").and_then(Value::as_str) {
                    fields.push(("label", Value::String(label.to_owned())));
                }
                "label"
            }
            BRANCH_SUMMARY_ENTRY_KIND => {
                let from_id = data.get("fromId").and_then(Value::as_str)?;
                let summary = data.get("summary").and_then(Value::as_str)?;
                fields.push(("fromId", Value::String(from_id.to_owned())));
                fields.push(("summary", Value::String(summary.to_owned())));
                "branch_summary"
            }
            COMPACTION_ENTRY_KIND => {
                let summary = data.get("summary").and_then(Value::as_str)?;
                let tokens_before = data.get("tokensBefore").and_then(Value::as_u64)?;
                fields.push(("summary", Value::String(summary.to_owned())));
                fields.push((
                    "firstKeptEntryId",
                    data.get("firstKeptEntryId")
                        .or_else(|| entry.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null),
                ));
                fields.push(("tokensBefore", Value::from(tokens_before)));
                "compaction"
            }
            _ => return None,
        };
        if entry_type != "label" {
            if let Some(details) = data.get("details") {
                fields.push(("details", details.clone()));
            }
            if let Some(usage) = data.get("usage") {
                fields.push(("usage", pi_usage(usage)));
            }
            if let Some(from_hook) = data.get("fromHook") {
                fields.push(("fromHook", from_hook.clone()));
            }
        }
        Some((entry_type, fields))
    }

    /// Like [`SessionReadSnapshot::entries_since`], but moves the entries out of
    /// the snapshot instead of cloning them.
    pub fn into_entries_since(self, since: Option<&str>) -> Result<Vec<Value>> {
        let start = self.entries_start(since)?;
        let mut entries = self.entries;
        Ok(entries.split_off(start))
    }

    fn entries_start(&self, since: Option<&str>) -> Result<usize> {
        let Some(raw_id) = since else {
            return Ok(0);
        };
        let id = raw_id
            .parse::<crate::runtime::storage::transcript::EntryId>()
            .with_context(|| format!("invalid session entry cursor {raw_id:?}"))?;
        let id = id.to_string();
        let position = self
            .entries
            .iter()
            .position(|entry| entry.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .ok_or_else(|| anyhow::anyhow!("session entry cursor {raw_id:?} was not found"))?;
        Ok(position + 1)
    }
}

/// Which optional parts of a [`SessionReadSnapshot`] a read fills in. The
/// session state fields are always filled.
#[derive(Clone, Copy)]
struct Projection {
    /// Decoded messages, fork messages, labels, statistics, and the last
    /// assistant text.
    history: bool,
    /// Every entry in append order, or the page of a recent read.
    entries: bool,
}

impl Projection {
    const FULL: Self = Self {
        history: true,
        entries: true,
    };
    const STATE: Self = Self {
        history: false,
        entries: false,
    };
    const STATE_WITH_ENTRIES: Self = Self {
        history: false,
        entries: true,
    };
}

impl SessionReadHandle {
    /// Read the active account's current capabilities without loading the transcript.
    pub fn active_model_selection(&self) -> Result<Option<(Value, ThinkingSelection)>> {
        self.selection
            .as_ref()
            .map(|selection| selection.read())
            .transpose()
    }

    /// The Core workspace captured by this session, including unsaved drafts.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Save a draft before creating an external record that refers to its ID.
    pub fn persist_draft(&self) -> Result<()> {
        if let SessionReadSource::Memory {
            snapshot,
            saved: Some(saved),
            store: Some(store),
            ..
        } = &self.source
        {
            crate::runtime::persistence::persist_pending_snapshot(store, saved, snapshot)?;
        }
        Ok(())
    }

    /// Inspect the Core host's sandbox readiness for this session's workspace.
    pub async fn sandbox_host_status(&self) -> Result<crate::protocol::SandboxHostStatus> {
        let admin = crate::runtime::sandbox_admin::SandboxAdmin::from_environment()?;
        let status = admin.status(self.working_directory()).await;
        Ok(status.session_report(self.sandbox_capabilities().as_ref()))
    }

    /// A saved transcript cannot establish what the live executor permits.
    /// Read the shared snapshot even while the session worker owns the agent.
    pub fn sandbox_capabilities(&self) -> Option<Value> {
        self.sandbox_capabilities
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return shared access to the resizing option, including during a model turn.
    pub fn image_auto_resize(&self) -> &ImageAutoResizeHandle {
        &self.image_auto_resize
    }

    /// Complete a path relative to this session's actual working directory.
    pub async fn complete_workspace_paths(
        &self,
        prefix: &str,
    ) -> Result<Vec<crate::protocol::WorkspacePathCompletion>> {
        crate::runtime::complete_workspace_paths(&self.working_directory, prefix).await
    }

    /// Read the latest HTML for a preview in the selected branch.
    pub fn html_preview(&self, id: &str) -> Result<Option<String>> {
        if let Some((store, session_id)) = self.saved_session() {
            return crate::runtime::html_preview::session_html_preview_indexed(
                store, session_id, id,
            );
        }
        self.read_session(|snapshot| {
            Ok(crate::runtime::session_html_preview(snapshot, id)?.map(str::to_owned))
        })
    }

    /// Read the side questions recorded on the selected branch, oldest first.
    pub fn side_question_history(&self) -> Result<Vec<crate::runtime::SideQuestionRecord>> {
        if let Some((store, session_id)) = self.saved_session() {
            return Ok(
                crate::runtime::side_question::side_question_history_indexed(store, session_id),
            );
        }
        self.read_session(|snapshot| {
            Ok(crate::runtime::side_question::side_question_history(
                snapshot,
            ))
        })
    }

    /// Whether the agent is currently running manual or automatic compaction.
    pub fn is_compacting(&self) -> bool {
        self.compaction_active.load(Ordering::Acquire)
    }

    /// Read the session. A persistent session goes through the store's
    /// parsed-snapshot cache, so a reader that repeats its queries during a run
    /// parses only what was appended since its previous read.
    fn load_session_snapshot(
        &self,
    ) -> Result<Arc<crate::runtime::storage::transcript::SessionSnapshot>> {
        if let Some((store, id)) = self.saved_session() {
            return Ok(store.load_shared(id)?);
        }
        let SessionReadSource::Memory { snapshot, .. } = &self.source else {
            unreachable!("persistent readers always have a saved session identity");
        };
        Ok(Arc::new(
            snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        ))
    }

    /// Read the current session for an explicitly requested share.
    pub fn share_snapshot(
        &self,
    ) -> Result<Arc<crate::runtime::storage::transcript::SessionSnapshot>> {
        self.load_session_snapshot()
    }

    /// The conversation as the agent holds it now, including a turn still in progress: the
    /// messages of the active branch and the indices a retry excluded from requests.
    pub(crate) fn conversation_messages(
        &self,
    ) -> Result<(Vec<model::Message>, std::collections::HashSet<usize>)> {
        if let Some((store, id)) = self.saved_session() {
            let (_, (messages, excluded, ..)) =
                crate::runtime::persistence::decode_persisted_session_indexed(store, id)?;
            return Ok((messages, excluded));
        }
        self.read_session(|snapshot| {
            let (messages, excluded, ..) =
                crate::runtime::persistence::decode_persisted_session(snapshot)?;
            Ok((messages, excluded))
        })
    }

    /// Run a short read against the latest draft or saved session.
    fn read_session<T>(
        &self,
        read: impl FnOnce(&crate::runtime::storage::transcript::SessionSnapshot) -> Result<T>,
    ) -> Result<T> {
        if let Some((store, id)) = self.saved_session() {
            return read(&*store.load_shared(id)?);
        }
        let SessionReadSource::Memory { snapshot, .. } = &self.source else {
            unreachable!("persistent readers always have a saved session identity");
        };
        let snapshot = snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read(&snapshot)
    }

    fn session_id(&self) -> Option<SessionId> {
        match &self.source {
            SessionReadSource::Persistent { id, .. } => Some(*id),
            SessionReadSource::Memory { id, .. } => *id,
        }
    }

    fn saved_session(&self) -> Option<(&SessionStore, SessionId)> {
        match &self.source {
            SessionReadSource::Persistent { store, id } => Some((store, *id)),
            SessionReadSource::Memory {
                store: Some(store),
                id: Some(id),
                saved: Some(saved),
                ..
            } if saved.load(Ordering::Acquire) => Some((store, *id)),
            SessionReadSource::Memory { .. } => None,
        }
    }

    /// Absolute JSONL path for a saved session, including one first saved
    /// after this reader was created.
    pub fn session_file(&self) -> Option<PathBuf> {
        let (store, id) = self.saved_session()?;
        // Keep Windows paths in their usual C:\ form for display and comparison.
        let sessions_dir = dunce::canonicalize(store.sessions_dir())
            .unwrap_or_else(|_| store.sessions_dir().to_path_buf());
        Some(sessions_dir.join(format!("{id}.jsonl")))
    }

    /// Write the complete session tree as a standalone HTML file.
    /// A relative output path is resolved from the session working directory.
    pub fn export_html(&self, output_path: Option<&str>) -> Result<PathBuf> {
        let snapshot = self.load_session_snapshot()?;
        let store = match &self.source {
            SessionReadSource::Persistent { store, .. } => Some(store),
            SessionReadSource::Memory { store, .. } => store.as_ref(),
        };
        export_html::export_session_html(
            &snapshot,
            &self.working_directory,
            output_path.map(Path::new),
            store,
        )
    }

    /// Write the session's raw JSONL records to a file.
    /// A relative output path is resolved from the session working directory.
    /// Only a persistent session has a JSONL file to export.
    pub fn export_jsonl(&self, output_path: Option<&str>) -> Result<PathBuf> {
        let (store, id) = self
            .saved_session()
            .context("JSONL export is unavailable for an in-memory session")?;
        let path = export_html::resolve_session_export_path(
            &self.working_directory,
            id,
            output_path.map(Path::new),
            export_html::SessionExportFormat::Jsonl,
        )?;
        export_html::check_export_destination(&path, store, "JSONL")?;

        let context = || format!("write JSONL session export at {}", path.display());
        let directory = path
            .parent()
            .context("JSONL export path has no parent directory")?;
        let mut file = tempfile::NamedTempFile::new_in(directory).with_context(context)?;
        store
            .export_jsonl(id, file.as_file_mut())
            .with_context(context)?;
        crate::file_replace::persist(file, &path).with_context(context)?;
        Ok(path)
    }

    /// Load a consistent snapshot with entries in append order and their parent IDs.
    /// Use [`SessionReadSnapshot::nested_tree`] with a depth budget when a
    /// caller needs the nested projection.
    pub fn load_flat(&self) -> Result<SessionReadSnapshot> {
        self.load_projected(Projection::FULL, None)
            .map(|(snapshot, _)| snapshot)
    }

    /// Load only the session state of a [`SessionReadSnapshot`]: its identity,
    /// name, message count, model, thinking selection, settings, goal, TODOs,
    /// plan, and active leaf.
    ///
    /// Messages are counted without being decoded, and `stats`, `messages`,
    /// `fork_messages`, `entries`, `labels`, and `last_assistant_text` are left
    /// empty. Clients repeat state queries after every run, so this read skips
    /// everything they do not need.
    pub fn load_state(&self) -> Result<SessionReadSnapshot> {
        self.load_projected(Projection::STATE, None)
            .map(|(snapshot, _)| snapshot)
    }

    /// Load the session state of [`SessionReadHandle::load_state`] together with
    /// every entry in append order.
    pub fn load_state_with_entries(&self) -> Result<SessionReadSnapshot> {
        self.load_projected(Projection::STATE_WITH_ENTRIES, None)
            .map(|(snapshot, _)| snapshot)
    }

    /// Statistics over the whole session tree, without projecting the rest of
    /// the session. Matches `stats` of [`SessionReadHandle::load_flat`].
    pub fn load_stats(&self) -> Result<SessionStatsSnapshot> {
        let session_id = self.session_id();
        if let Some((store, id)) = self.saved_session() {
            let mut stats = store.load_index(id)?.stats.clone();
            stats.session_id = session_id.map(|id| id.to_string());
            return Ok(stats);
        }
        self.read_session(|snapshot| Ok(compute_session_stats(snapshot, session_id)))
    }

    /// User messages that can be selected as fork points, without projecting
    /// the rest of the session. Matches `fork_messages` of
    /// [`SessionReadHandle::load_flat`].
    pub fn load_fork_messages(&self) -> Result<Vec<Value>> {
        if let Some((store, id)) = self.saved_session() {
            use crate::runtime::storage::transcript::index::{
                IndexedEntryDigest, IndexedMessageRole, msg_flags, read_entries_at_offsets,
            };
            return Ok(store.with_indexed_session(id, |index, file, path| {
                let indices: Vec<u32> = index
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, entry)| match entry.digest {
                        IndexedEntryDigest::Message(msg)
                            if msg.role == IndexedMessageRole::User
                                && msg.has(msg_flags::HAS_USER_FORK_CONTENT) =>
                        {
                            Some(i as u32)
                        }
                        _ => None,
                    })
                    .collect();
                let entries = read_entries_at_offsets(file, path, index, &indices)?;
                Ok(session_fork_messages(&entries))
            })?);
        }
        self.read_session(|snapshot| Ok(session_fork_messages(&snapshot.entries)))
    }

    /// Read fork choices on the active branch or across all stored entries.
    pub fn load_fork_message_choices(
        &self,
        active_branch_only: bool,
        include_images: bool,
    ) -> Result<Vec<crate::protocol::ForkMessage>> {
        if let Some((store, id)) = self.saved_session() {
            use crate::runtime::storage::transcript::index::{
                IndexedEntryDigest, IndexedMessageRole, msg_flags, read_entries_at_offsets,
            };
            return Ok(store.with_indexed_session(id, |index, file, path| {
                let is_fork = |idx: u32| match index.entries[idx as usize].digest {
                    IndexedEntryDigest::Message(msg) => {
                        msg.role == IndexedMessageRole::User
                            && msg.has(msg_flags::HAS_USER_FORK_CONTENT)
                    }
                    _ => false,
                };
                let indices: Vec<u32> = if active_branch_only {
                    index
                        .active_branch_indices()?
                        .into_iter()
                        .filter(|&idx| is_fork(idx))
                        .collect()
                } else {
                    (0..index.entries.len() as u32)
                        .filter(|&idx| is_fork(idx))
                        .collect()
                };
                let entries = read_entries_at_offsets(file, path, index, &indices)?;
                Ok(typed_fork_messages(&entries, include_images))
            })?);
        }
        self.read_session(|snapshot| {
            Ok(if active_branch_only {
                typed_fork_messages(snapshot.active_branch()?, include_images)
            } else {
                typed_fork_messages(&snapshot.entries, include_images)
            })
        })
    }

    /// The most recent assistant text on the active branch, decoding only the
    /// assistant messages. Matches `last_assistant_text` of
    /// [`SessionReadHandle::load_flat`].
    pub fn load_last_assistant_text(&self) -> Result<Option<String>> {
        if let Some((store, id)) = self.saved_session() {
            use crate::runtime::storage::transcript::index::{
                IndexedEntryDigest, IndexedMessageRole, msg_flags, read_entries_at_offsets,
            };
            let mut result: Option<Result<Option<String>>> = None;
            store.with_indexed_session(id, |index, file, path| {
                let work = (|| -> Result<Option<String>> {
                    let branch = index.active_branch_indices()?;
                    let edit_indices: Vec<u32> = branch
                        .iter()
                        .copied()
                        .filter(|&idx| {
                            matches!(
                                index.entries[idx as usize].digest,
                                IndexedEntryDigest::ContextEdit
                            )
                        })
                        .collect();
                    let edits = read_entries_at_offsets(file, path, index, &edit_indices)?;
                    let mut excluded_entry_ids = std::collections::HashSet::new();
                    for entry in &edits {
                        add_context_exclusions(entry, &mut excluded_entry_ids)?;
                    }
                    for idx in branch.into_iter().rev() {
                        let meta = &index.entries[idx as usize];
                        if excluded_entry_ids.contains(&meta.id) {
                            continue;
                        }
                        if let IndexedEntryDigest::Message(msg) = meta.digest
                            && msg.role == IndexedMessageRole::Assistant
                            && (msg.has(msg_flags::STOP_IS_STOP) || msg.has(msg_flags::HAS_TEXT))
                        {
                            if !msg.has(msg_flags::HAS_TEXT) {
                                return Ok(None);
                            }
                            let entries = read_entries_at_offsets(file, path, index, &[idx])?;
                            let entry = entries.first().expect("indexed assistant entry");
                            let message = decode_message_entry(entry)?;
                            if let Some((_, text)) = assistant_text_candidate(entry.id, &message) {
                                return Ok(text);
                            }
                        }
                    }
                    Ok(None)
                })();
                result = Some(work);
                Ok(())
            })?;
            return result.expect("indexed assistant read ran");
        }
        self.read_session(|snapshot| {
            let mut candidates = Vec::new();
            let mut excluded_entry_ids = std::collections::HashSet::new();
            for entry in snapshot.active_branch()? {
                match entry.kind.as_str() {
                    "message"
                        if entry.data.get("type").and_then(Value::as_str) == Some("assistant") =>
                    {
                        let message = decode_message_entry(entry)?;
                        candidates.extend(assistant_text_candidate(entry.id, &message));
                    }
                    "context_edit" => add_context_exclusions(entry, &mut excluded_entry_ids)?,
                    _ => {}
                }
            }
            Ok(newest_assistant_text(candidates, &excluded_entry_ids))
        })
    }

    /// Load the latest entries of the selected branch in ancestor-to-leaf order.
    ///
    /// The snapshot's entries, messages, fork messages and last assistant text
    /// cover just the page. Session state and the message count describe the
    /// full active branch, and statistics describe the whole session tree.
    /// When older ancestors exist, the second return value identifies the
    /// first entry as an exclusive anchor for [`crate::runtime::session_history_page`].
    /// The byte target measures compact JSON entries and admits one whole
    /// entry even when it exceeds that target.
    pub fn load_recent_active(
        &self,
        max_entries: NonZeroUsize,
        max_entry_bytes: usize,
    ) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
        self.load_projected(Projection::FULL, Some((max_entries, max_entry_bytes)))
    }

    fn load_projected(
        &self,
        projection: Projection,
        recent: Option<(NonZeroUsize, usize)>,
    ) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
        let session_id = self.session_id();
        let selection = self.selection.as_ref();
        let interrupted_goal_entry = *self
            .interrupted_goal_entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((store, id)) = self.saved_session()
            && (!projection.entries || recent.is_some())
        {
            return project_indexed_session(
                store,
                id,
                session_id,
                projection,
                recent,
                selection,
                interrupted_goal_entry,
            );
        }
        if projection.history {
            // Decoding every message takes long enough that an in-memory
            // session is copied first rather than read under its lock.
            let snapshot = self.load_session_snapshot()?;
            return project_session(
                &snapshot,
                session_id,
                projection,
                recent,
                selection,
                interrupted_goal_entry,
            );
        }
        self.read_session(|snapshot| {
            project_session(
                snapshot,
                session_id,
                projection,
                recent,
                selection,
                interrupted_goal_entry,
            )
        })
    }
}

fn project_indexed_session(
    store: &SessionStore,
    id: SessionId,
    session_id: Option<SessionId>,
    projection: Projection,
    recent: Option<(NonZeroUsize, usize)>,
    selection: Option<&super::session_model::LiveSelection>,
    interrupted_goal_entry: Option<EntryId>,
) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
    use crate::runtime::storage::transcript::index::{
        IndexedEntryDigest, read_entries_at_offsets, read_history_page_entries_before,
    };

    let mut result: Option<Result<(SessionReadSnapshot, Option<EntryId>)>> = None;
    store.with_indexed_session(id, |index, file, path| {
        let work = (|| -> Result<(SessionReadSnapshot, Option<EntryId>)> {
            let mut stats = if projection.history {
                index.stats.clone()
            } else {
                SessionStatsSnapshot::default()
            };
            if projection.history {
                stats.session_id = session_id.map(|id| id.to_string());
            }

            let branch = index.active_branch_indices()?;
            let mut message_count = 0usize;
            let mut last_agent_settings: Option<u32> = None;
            let mut last_model_change: Option<u32> = None;
            let mut last_thinking_change: Option<u32> = None;
            let mut last_goal: Option<u32> = None;
            let mut last_todo: Option<u32> = None;
            let mut last_plan: Option<u32> = None;
            let mut permission_after_plan: Vec<u32> = Vec::new();
            let mut context_edits: Vec<u32> = Vec::new();
            let mut codemode_stores: Vec<u32> = Vec::new();

            for &idx in &branch {
                match index.entries[idx as usize].digest {
                    IndexedEntryDigest::Message(_)
                    | IndexedEntryDigest::Compaction { .. }
                    | IndexedEntryDigest::BranchSummary { .. }
                    | IndexedEntryDigest::CustomMessage {
                        is_runtime_notification: true,
                        ..
                    } => {
                        message_count += 1;
                    }
                    IndexedEntryDigest::AgentSettingsChange => last_agent_settings = Some(idx),
                    IndexedEntryDigest::ModelChange => last_model_change = Some(idx),
                    IndexedEntryDigest::ThinkingLevelChange => last_thinking_change = Some(idx),
                    IndexedEntryDigest::GoalState => last_goal = Some(idx),
                    IndexedEntryDigest::TodoState => last_todo = Some(idx),
                    IndexedEntryDigest::PlanState => {
                        last_plan = Some(idx);
                        permission_after_plan.clear();
                    }
                    IndexedEntryDigest::PermissionState if last_plan.is_some() => {
                        permission_after_plan.push(idx);
                    }
                    IndexedEntryDigest::ContextEdit if projection.history => {
                        context_edits.push(idx);
                    }
                    IndexedEntryDigest::CodeModeStore if projection.history => {
                        codemode_stores.push(idx);
                    }
                    _ => {}
                }
            }

            let read_one = |file: &mut std::fs::File,
                            idx: Option<u32>|
             -> Result<
                Option<crate::runtime::storage::transcript::SessionEntry>,
            > {
                match idx {
                    Some(idx) => Ok(read_entries_at_offsets(file, path, index, &[idx])?.pop()),
                    None => Ok(None),
                }
            };

            let agent_settings_entry = read_one(file, last_agent_settings)?;
            let agent_settings =
                crate::runtime::model_selection::decode_session_settings_from_parts(
                    &index.metadata.0,
                    agent_settings_entry.as_ref(),
                )?;

            let (model, thinking_selection) = if let Some(selected) = selection {
                let (model, thinking) = selected.read()?;
                (Some(model), thinking)
            } else {
                let model_entry = read_one(file, last_model_change)?;
                let model = crate::runtime::model_selection::persisted_model_selection_from_parts(
                    model_entry.as_ref(),
                    &index.metadata.0,
                )?
                .as_ref()
                .map(|selection| {
                    model_info_value(
                        model_record_for_identity(&selection.provider, &selection.model_id)?
                            .as_ref(),
                        &selection.provider,
                        &selection.model_id,
                        selection.api.as_deref(),
                        None,
                    )
                })
                .transpose()?;
                let thinking_entry = read_one(file, last_thinking_change)?;
                let thinking = crate::runtime::model_selection::decode_thinking_level_entry(
                    thinking_entry.as_ref(),
                )?;
                (model, thinking)
            };

            let mut goal = GoalState::default();
            if let Some(entry) = read_one(file, last_goal)? {
                goal = GoalState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted goal state entry {}", entry.id))?;
                if Some(entry.id) == interrupted_goal_entry {
                    goal.note_failed_pass(true, false);
                }
            }

            let mut todos = TodoState::default();
            if let Some(entry) = read_one(file, last_todo)? {
                todos = TodoState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted TODO state entry {}", entry.id))?;
            }

            let mut plan = PlanState::default();
            if let Some(entry) = read_one(file, last_plan)? {
                plan = PlanState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted plan state entry {}", entry.id))?;
                if plan.is_active() && !permission_after_plan.is_empty() {
                    let perms = read_entries_at_offsets(file, path, index, &permission_after_plan)?;
                    for entry in &perms {
                        let axes =
                            crate::runtime::permissions::PermissionAxes::deserialize(&entry.data)
                                .with_context(|| {
                                format!("decode persisted permission state entry {}", entry.id)
                            })?;
                        plan.permission_changed(axes.for_host().sandbox_mode);
                    }
                }
            }

            let mut messages = Vec::new();
            let mut assistant_candidates = Vec::new();
            let mut excluded_entry_ids = std::collections::HashSet::new();
            let mut entries_values = Vec::new();
            let mut fork_messages = Vec::new();
            let mut older_before = None;
            let mut labels = HashMap::new();

            if projection.history {
                if !context_edits.is_empty() {
                    let edits = read_entries_at_offsets(file, path, index, &context_edits)?;
                    for entry in &edits {
                        add_context_exclusions(entry, &mut excluded_entry_ids)?;
                    }
                }
                if !codemode_stores.is_empty() {
                    let stores = read_entries_at_offsets(file, path, index, &codemode_stores)?;
                    for entry in &stores {
                        let _: codemode::StoreWrites =
                            codemode::StoreWrites::deserialize(&entry.data).with_context(|| {
                                format!("decode persisted CodeMode store entry {}", entry.id)
                            })?;
                    }
                }
                if let Some((max_entries, max_entry_bytes)) = recent {
                    let (page_entries, cursor) = read_history_page_entries_before(
                        file,
                        path,
                        index,
                        None,
                        max_entries,
                        max_entry_bytes,
                    )?;
                    older_before = cursor;
                    for entry in &page_entries {
                        match entry.kind.as_str() {
                            "branch_summary" => {
                                let summary =
                                    BranchSummaryData::from_entry(entry).with_context(|| {
                                        format!(
                                            "decode persisted branch summary entry {}",
                                            entry.id
                                        )
                                    })?;
                                if !summary.summary.trim().is_empty() {
                                    messages.push(serde_json::json!({
                                        "type": "branch_summary",
                                        "payload": serde_json::to_value(summary)?,
                                    }));
                                }
                            }
                            COMPACTION_ENTRY_KIND => {
                                let message = agent::compaction_entry_message(&entry.data)
                                    .with_context(|| {
                                        format!("decode persisted compaction entry {}", entry.id)
                                    })?;
                                messages.push(serde_json::to_value(message)?);
                            }
                            "message" => {
                                let message = decode_message_entry(entry)?;
                                assistant_candidates
                                    .extend(assistant_text_candidate(entry.id, &message));
                                messages.push(serde_json::to_value(message)?);
                            }
                            "custom_message"
                                if entry.data["customType"]
                                    == crate::runtime::RUNTIME_NOTIFICATION_TYPE =>
                            {
                                let message =
                                    crate::runtime::persistence::decode_runtime_notification(
                                        entry,
                                    )?;
                                messages.push(serde_json::to_value(message)?);
                            }
                            _ => {}
                        }
                    }
                    fork_messages = session_fork_messages(&page_entries);
                    if projection.entries {
                        entries_values = page_entries
                            .iter()
                            .map(serde_json::to_value)
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                    }
                }
                let label_indices: Vec<u32> = index
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| {
                        matches!(e.digest, IndexedEntryDigest::Label).then_some(i as u32)
                    })
                    .collect();
                if !label_indices.is_empty() {
                    let label_entries = read_entries_at_offsets(file, path, index, &label_indices)?;
                    labels =
                        crate::runtime::storage::transcript::resolve_session_labels(&label_entries)
                            .into_iter()
                            .map(|(target, label)| (target.to_string(), label))
                            .collect();
                }
            }

            let last_assistant_text =
                newest_assistant_text(assistant_candidates, &excluded_entry_ids);
            let view = SessionReadSnapshot {
                session_id,
                session_name: index.display_name().map(str::to_owned),
                message_count,
                stats,
                model,
                thinking_selection,
                auto_compaction_enabled: agent_settings.auto_compaction_enabled,
                auto_retry_enabled: agent_settings.auto_retry_enabled,
                ultracode_enabled: agent_settings.ultracode_enabled,
                goal: serde_json::to_value(goal)?,
                todos: serde_json::to_value(todos)?,
                plan: serde_json::to_value(plan)?,
                messages,
                fork_messages,
                entries: entries_values,
                labels,
                active_leaf: index.active_leaf.map(|leaf| leaf.to_string()),
                last_assistant_text,
            };
            Ok((view, older_before))
        })();
        result = Some(work);
        Ok(())
    })?;
    result.expect("indexed projection ran")
}

fn project_session(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
    session_id: Option<SessionId>,
    projection: Projection,
    recent: Option<(NonZeroUsize, usize)>,
    selection: Option<&super::session_model::LiveSelection>,
    interrupted_goal_entry: Option<EntryId>,
) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
    let stats = if projection.history {
        compute_session_stats(snapshot, session_id)
    } else {
        SessionStatsSnapshot::default()
    };
    let agent_settings = persisted_session_settings(snapshot)?;
    let (model, thinking_selection) = if let Some(selected) = selection {
        let (model, thinking) = selected.read()?;
        (Some(model), thinking)
    } else {
        let model = persisted_model_selection(snapshot)?
            .as_ref()
            .map(|selection| {
                model_info_value(
                    model_record_for_identity(&selection.provider, &selection.model_id)?.as_ref(),
                    &selection.provider,
                    &selection.model_id,
                    selection.api.as_deref(),
                    None,
                )
            })
            .transpose()?;
        (model, persisted_thinking_selection(snapshot)?)
    };
    let branch = snapshot.active_branch()?;
    let page = recent
        .map(|(max_entries, max_entry_bytes)| {
            session_history::project_history_page(&branch, max_entries, max_entry_bytes)
        })
        .transpose()?;
    let projected_start = page
        .as_ref()
        .map_or(0, |page| branch.len() - page.entries.len());
    let mut message_count = 0;
    let mut messages = Vec::new();
    let mut goal = GoalState::default();
    let mut todos = TodoState::default();
    let mut plan = PlanState::default();
    let mut assistant_candidates = Vec::new();
    let mut excluded_entry_ids = std::collections::HashSet::new();

    for (index, entry) in branch.iter().enumerate() {
        // Entries before a recent page, and every message when only the
        // state is read, are counted without being decoded.
        let project = projection.history && index >= projected_start;
        match entry.kind.as_str() {
            "branch_summary" => {
                message_count += 1;
                if !project {
                    continue;
                }
                let summary = BranchSummaryData::from_entry(entry).with_context(|| {
                    format!("decode persisted branch summary entry {}", entry.id)
                })?;
                if summary.summary.trim().is_empty() {
                    continue;
                }
                messages.push(serde_json::json!({
                    "type": "branch_summary",
                    "payload": serde_json::to_value(summary)?,
                }));
            }
            COMPACTION_ENTRY_KIND => {
                message_count += 1;
                if !project {
                    continue;
                }
                let message = agent::compaction_entry_message(&entry.data)
                    .with_context(|| format!("decode persisted compaction entry {}", entry.id))?;
                messages.push(serde_json::to_value(message)?);
            }
            "message" => {
                message_count += 1;
                if !project {
                    continue;
                }
                let message = decode_message_entry(entry)?;
                assistant_candidates.extend(assistant_text_candidate(entry.id, &message));
                messages.push(serde_json::to_value(message)?);
            }
            "custom_message"
                if entry.data["customType"] == crate::runtime::RUNTIME_NOTIFICATION_TYPE =>
            {
                message_count += 1;
                if project {
                    let message = crate::runtime::persistence::decode_runtime_notification(entry)?;
                    messages.push(serde_json::to_value(message)?);
                }
            }
            "context_edit" => {
                if projection.history {
                    add_context_exclusions(entry, &mut excluded_entry_ids)?;
                }
            }
            "goal_state" => {
                goal = GoalState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted goal state entry {}", entry.id))?;
                if Some(entry.id) == interrupted_goal_entry {
                    goal.note_failed_pass(true, false);
                }
            }
            "todo_state" => {
                todos = TodoState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted TODO state entry {}", entry.id))?;
            }
            "plan_state" => {
                plan = PlanState::deserialize(&entry.data)
                    .with_context(|| format!("decode persisted plan state entry {}", entry.id))?;
            }
            "permission_state" if plan.is_active() => {
                let axes = crate::runtime::permissions::PermissionAxes::deserialize(&entry.data)
                    .with_context(|| {
                        format!("decode persisted permission state entry {}", entry.id)
                    })?;
                plan.permission_changed(axes.for_host().sandbox_mode);
            }
            "codemode_store" => {
                if projection.history {
                    let _: codemode::StoreWrites = codemode::StoreWrites::deserialize(&entry.data)
                        .with_context(|| {
                            format!("decode persisted CodeMode store entry {}", entry.id)
                        })?;
                }
            }
            "thinking_level_change" | "model_change" | "agent_settings_change" | "label" => {}
            // Unknown entry kinds are retained on disk but ignored when
            // projecting a transcript, matching Pi's replay behavior.
            _ => {}
        }
    }
    let last_assistant_text = newest_assistant_text(assistant_candidates, &excluded_entry_ids);
    let entry_values = |entries: &[crate::runtime::storage::transcript::SessionEntry]| {
        entries
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
    };
    let (entries, fork_messages, older_before) = match page {
        Some(page) => (
            if projection.entries {
                page.entries
            } else {
                Vec::new()
            },
            if projection.history {
                session_fork_messages(branch[projected_start..].iter().copied())
            } else {
                Vec::new()
            },
            page.older_before,
        ),
        None => (
            if projection.entries {
                entry_values(&snapshot.entries)?
            } else {
                Vec::new()
            },
            if projection.history {
                session_fork_messages(&snapshot.entries)
            } else {
                Vec::new()
            },
            None,
        ),
    };
    let labels = if projection.history {
        snapshot
            .labels()
            .into_iter()
            .map(|(target, label)| (target.to_string(), label))
            .collect()
    } else {
        HashMap::new()
    };
    let view = SessionReadSnapshot {
        session_id,
        session_name: snapshot.display_name().map(str::to_owned),
        message_count,
        stats,
        model,
        thinking_selection,
        auto_compaction_enabled: agent_settings.auto_compaction_enabled,
        auto_retry_enabled: agent_settings.auto_retry_enabled,
        ultracode_enabled: agent_settings.ultracode_enabled,
        goal: serde_json::to_value(goal)?,
        todos: serde_json::to_value(todos)?,
        plan: serde_json::to_value(plan)?,
        messages,
        fork_messages,
        entries,
        labels,
        active_leaf: snapshot.active_leaf.map(|leaf| leaf.to_string()),
        last_assistant_text,
    };
    Ok((view, older_before))
}

/// Decode one `message` entry. Deserializing from the stored value directly
/// avoids cloning the payload first.
fn decode_message_entry(
    entry: &crate::runtime::storage::transcript::SessionEntry,
) -> Result<model::Message> {
    model::Message::deserialize(&entry.data)
        .with_context(|| format!("decode persisted conversation entry {}", entry.id))
}

/// Project a stored conversation message into the same shape as live events.
pub fn session_message_event_value(
    entry: &crate::runtime::storage::transcript::SessionEntry,
) -> Result<Value> {
    let message = decode_message_entry(entry)?;
    match &message {
        model::Message::Assistant {
            text,
            tool_calls,
            replay: None,
            ..
        } => {
            let mut content = vec![serde_json::json!({"type": "text", "text": text})];
            content.extend(tool_calls.iter().map(|call| {
                serde_json::json!({
                    "type": "toolCall", "id": call.id, "name": call.name, "arguments": call.input
                })
            }));
            Ok(serde_json::json!({"role": "assistant", "content": content}))
        }
        model::Message::ToolResult {
            id,
            content,
            is_error,
            replay: None,
        } => Ok(serde_json::json!({
            "role": "toolResult", "toolCallId": id, "content": content, "isError": is_error
        })),
        _ => message.pi_event_value(entry.created_at_ms),
    }
}

/// The text an assistant message offers as the last assistant text. A
/// completed message counts even without text, which then reads as no text.
fn assistant_text_candidate(
    entry_id: EntryId,
    message: &model::Message,
) -> Option<(EntryId, Option<String>)> {
    let model::Message::Assistant {
        text, stop_reason, ..
    } = message
    else {
        return None;
    };
    let trimmed = text.trim();
    (stop_reason.as_deref() == Some("stop") || !trimmed.is_empty())
        .then(|| (entry_id, (!trimmed.is_empty()).then(|| trimmed.to_owned())))
}

/// Record the entries a `context_edit` entry removes from the context.
fn add_context_exclusions(
    entry: &crate::runtime::storage::transcript::SessionEntry,
    excluded_entry_ids: &mut std::collections::HashSet<EntryId>,
) -> Result<()> {
    let Some(entry_ids) = entry.data.get("excludeEntryIds").and_then(Value::as_array) else {
        return Ok(());
    };
    for value in entry_ids {
        let value = value.as_str().with_context(|| {
            format!("context edit entry {} has a non-string target ID", entry.id)
        })?;
        excluded_entry_ids.insert(value.parse::<EntryId>().with_context(|| {
            format!("context edit entry {} has an invalid target ID", entry.id)
        })?);
    }
    Ok(())
}

/// The newest candidate that no context edit removed.
fn newest_assistant_text(
    candidates: Vec<(EntryId, Option<String>)>,
    excluded_entry_ids: &std::collections::HashSet<EntryId>,
) -> Option<String> {
    candidates
        .into_iter()
        .rev()
        .find(|(entry_id, _)| !excluded_entry_ids.contains(entry_id))
        .and_then(|(_, text)| text)
}

pub(crate) fn session_fork_messages<'a>(
    entries: impl IntoIterator<Item = &'a crate::runtime::storage::transcript::SessionEntry>,
) -> Vec<Value> {
    fork_message_inputs(entries)
        .map(|(id, text, images)| {
            serde_json::json!({
                "entryId": id.to_string(),
                "text": text,
                "images": images,
            })
        })
        .collect()
}

fn typed_fork_messages<'a>(
    entries: impl IntoIterator<Item = &'a crate::runtime::storage::transcript::SessionEntry>,
    include_images: bool,
) -> Vec<crate::protocol::ForkMessage> {
    fork_message_inputs(entries)
        .map(|(id, text, images)| crate::protocol::ForkMessage {
            entry_id: id.to_string(),
            text: text.to_owned(),
            images: if include_images {
                images.to_vec()
            } else {
                Vec::new()
            },
        })
        .collect()
}

fn fork_message_inputs<'a>(
    entries: impl IntoIterator<Item = &'a crate::runtime::storage::transcript::SessionEntry>,
) -> impl Iterator<Item = (EntryId, &'a str, &'a [Value])> {
    entries.into_iter().filter_map(|entry| {
        if entry.kind != "message" {
            return None;
        }
        let user = model::user_entry_content(&entry.data)?;
        let text = user.text.unwrap_or_default();
        if user.rpc_bash || (text.is_empty() && user.images.is_empty()) {
            return None;
        }
        Some((entry.id, text, user.images))
    })
}

pub(crate) fn build_session_tree(
    entries: &[Value],
    order: SessionTreeOrder,
    max_json_depth: usize,
    mut encode_entry: impl FnMut(&Value) -> Value,
) -> Result<Vec<Value>> {
    let mut entry_indices = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            entry_indices.insert(id, index);
        }
    }
    let mut parents = Vec::with_capacity(entries.len());
    let mut depths = Vec::with_capacity(entries.len());
    let mut encoded = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let parent_id = entry.get("parent_id").and_then(Value::as_str);
        let entry_id = entry.get("id").and_then(Value::as_str);
        let parent = parent_id
            .filter(|parent| Some(*parent) != entry_id)
            .and_then(|parent| entry_indices.get(parent).copied())
            .filter(|parent| *parent < index);
        // Each node contributes an object and a children array. A root node
        // already sits inside the outer tree array.
        let depth = parent.map_or(2, |parent| depths[parent] + 2);
        let entry = encode_entry(entry);
        if max_json_depth != usize::MAX
            && (depth >= max_json_depth || !json_fits_depth(&entry, max_json_depth - depth))
        {
            anyhow::bail!(
                "session tree exceeds the nested JSON depth limit. Use get_entries for flat history."
            );
        }
        parents.push(parent);
        depths.push(depth);
        encoded.push(entry);
    }

    // Move each already-built subtree into its parent in one pass. Recursive
    // construction would reserialize the child at every ancestor.
    let mut children = vec![Vec::<(usize, Value)>::new(); entries.len()];
    let mut roots = Vec::new();
    for (index, entry) in encoded.into_iter().enumerate().rev() {
        let mut branch = std::mem::take(&mut children[index]);
        branch.reverse();
        if order == SessionTreeOrder::Timestamp {
            branch.sort_by_key(|(index, _)| {
                entries[*index]["created_at_ms"]
                    .as_u64()
                    .unwrap_or_default()
            });
        }
        let node = Value::Object(serde_json::Map::from_iter([
            ("entry".to_owned(), entry),
            (
                "children".to_owned(),
                Value::Array(branch.into_iter().map(|(_, node)| node).collect()),
            ),
        ]));
        match parents[index] {
            Some(parent) => children[parent].push((index, node)),
            None => roots.push(node),
        }
    }
    roots.reverse();
    Ok(roots)
}

fn attach_session_tree_labels(nodes: &mut [Value], labels: &HashMap<String, SessionEntryLabel>) {
    if labels.is_empty() {
        return;
    }
    let mut stack = nodes.iter_mut().collect::<Vec<_>>();
    while let Some(node) = stack.pop() {
        let label = node
            .get("entry")
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_str)
            .and_then(|id| labels.get(id))
            .cloned();
        if let Some(label) = label
            && let Some(object) = node.as_object_mut()
        {
            object.insert("label".to_owned(), Value::String(label.label));
            if let Some(timestamp) = pi_iso_timestamp(label.timestamp_ms) {
                object.insert("labelTimestamp".to_owned(), Value::String(timestamp));
            }
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            stack.extend(children.iter_mut());
        }
    }
}

fn json_fits_depth(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(values) => remaining
            .checked_sub(1)
            .is_some_and(|remaining| values.iter().all(|value| json_fits_depth(value, remaining))),
        Value::Object(object) => remaining.checked_sub(1).is_some_and(|remaining| {
            object
                .values()
                .all(|value| json_fits_depth(value, remaining))
        }),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SessionMetadata;

    #[test]
    fn html_export_protects_session_storage_for_saved_and_lazy_readers() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let session_path = store.session_path(session.id);
        let original = std::fs::read(&session_path).unwrap();
        let sources = [
            SessionReadSource::Persistent {
                store: store.clone(),
                id: session.id,
            },
            SessionReadSource::Memory {
                snapshot: Arc::new(Mutex::new(session)),
                id: Some(SessionId::new()),
                saved: None,
                store: Some(store.clone()),
            },
        ];
        for source in sources {
            let reader = SessionReadHandle {
                interrupted_goal_entry: Default::default(),
                source,
                working_directory: directory.path().to_path_buf(),
                compaction_active: Arc::new(AtomicBool::new(false)),
                image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
                selection: None,
                sandbox_capabilities: Default::default(),
            };
            for path in [&session_path, &session_path.with_extension("lock")] {
                let error = reader.export_html(path.to_str()).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("would overwrite session storage")
                );
            }
            assert_eq!(std::fs::read(&session_path).unwrap(), original);
            let export = reader.export_html(Some("session.html")).unwrap();
            assert!(
                std::fs::read_to_string(export)
                    .unwrap()
                    .starts_with("<!doctype html>")
            );
        }
    }

    #[test]
    fn export_jsonl_writes_a_resumable_file_relative_to_the_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let metadata = SessionMetadata::new(serde_json::json!({"cwd": directory.path()}));
        let created = store.create(metadata).unwrap();
        store
            .append(
                created.id,
                "message",
                serde_json::json!({"role": "user", "content": "hi"}),
            )
            .unwrap();
        let reader = SessionReadHandle {
            interrupted_goal_entry: Default::default(),
            source: SessionReadSource::Persistent {
                store: store.clone(),
                id: created.id,
            },
            working_directory: directory.path().to_path_buf(),
            compaction_active: Arc::new(AtomicBool::new(false)),
            image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
            selection: None,
            sandbox_capabilities: Default::default(),
        };

        let path = reader.export_jsonl(Some("export.jsonl")).unwrap();
        assert_eq!(path.file_name().unwrap(), "export.jsonl");
        assert_eq!(
            path.parent().unwrap(),
            directory.path().canonicalize().unwrap()
        );

        let target_directory = tempfile::tempdir().unwrap();
        let target = SessionStore::from_data_dir(target_directory.path());
        let imported = target
            .import_jsonl(std::fs::File::open(&path).unwrap())
            .unwrap();
        assert_eq!(imported.id, created.id);
        assert_eq!(imported.entries.len(), 1);

        let default_path = reader.export_jsonl(None).unwrap();
        assert_eq!(
            default_path.file_name().unwrap().to_str().unwrap(),
            format!("vanora-session-{}.jsonl", created.id)
        );
    }

    #[test]
    fn export_jsonl_rejects_in_memory_sessions() {
        let reader = SessionReadHandle {
            interrupted_goal_entry: Default::default(),
            source: SessionReadSource::Memory {
                snapshot: Arc::new(Mutex::new(
                    crate::runtime::storage::transcript::SessionSnapshot {
                        id: SessionId::new(),
                        created_at_ms: 0,
                        metadata: SessionMetadata::empty(),
                        entries: Vec::new(),
                        active_leaf: None,
                    },
                )),
                id: None,
                saved: None,
                store: None,
            },
            working_directory: PathBuf::from("."),
            compaction_active: Arc::new(AtomicBool::new(false)),
            image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
            selection: None,
            sandbox_capabilities: Default::default(),
        };

        let error = reader.export_jsonl(Some("export.jsonl")).unwrap_err();
        assert!(error.to_string().contains("in-memory"));
    }

    #[test]
    fn targeted_reads_match_the_full_projection() {
        let entry = |parent_id: Option<EntryId>, kind: &str, data: Value| {
            crate::runtime::storage::transcript::SessionEntry {
                id: EntryId::new(),
                parent_id,
                created_at_ms: 0,
                kind: kind.to_owned(),
                data,
            }
        };
        let user = entry(
            None,
            "message",
            serde_json::json!({"type": "user", "payload": "question"}),
        );
        let answer = entry(
            Some(user.id),
            "message",
            serde_json::json!({"type": "assistant", "payload": {
                "text": " first answer ",
                "tool_calls": [],
                "stop_reason": "stop",
            }}),
        );
        let excluded = entry(
            Some(answer.id),
            "message",
            serde_json::json!({"type": "assistant", "payload": {
                "text": "excluded answer",
                "tool_calls": [],
            }}),
        );
        let edit = entry(
            Some(excluded.id),
            "context_edit",
            serde_json::json!({"excludeEntryIds": [excluded.id.to_string()]}),
        );
        let todos = entry(
            Some(edit.id),
            "todo_state",
            serde_json::json!({"nextId": 2, "items": [
                {"id": 1, "title": "Check reads", "status": "pending"}
            ]}),
        );
        let leaf = todos.id;
        let reader = SessionReadHandle {
            interrupted_goal_entry: Default::default(),
            source: SessionReadSource::Memory {
                snapshot: Arc::new(Mutex::new(
                    crate::runtime::storage::transcript::SessionSnapshot {
                        id: SessionId::new(),
                        created_at_ms: 0,
                        metadata: SessionMetadata::new(serde_json::json!({"name": "Targeted"})),
                        entries: vec![user, answer, excluded, edit, todos],
                        active_leaf: Some(leaf),
                    },
                )),
                id: None,
                saved: None,
                store: None,
            },
            working_directory: PathBuf::from("."),
            compaction_active: Arc::new(AtomicBool::new(false)),
            image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(true, None),
            selection: None,
            sandbox_capabilities: Default::default(),
        };

        let full = reader.load_flat().unwrap();
        assert_eq!(full.last_assistant_text.as_deref(), Some("first answer"));
        let state = reader.load_state().unwrap();
        assert_eq!(state.session_name, full.session_name);
        assert_eq!(state.message_count, full.message_count);
        assert_eq!(state.model, full.model);
        assert_eq!(state.thinking_selection, full.thinking_selection);
        assert_eq!(state.goal, full.goal);
        assert_eq!(state.todos, full.todos);
        assert_eq!(state.plan, full.plan);
        assert_eq!(state.active_leaf, full.active_leaf);
        assert!(state.messages.is_empty());
        assert!(state.entries.is_empty());
        assert_eq!(
            reader.load_state_with_entries().unwrap().entries,
            full.entries
        );
        assert_eq!(reader.load_stats().unwrap(), full.stats);
        assert_eq!(reader.load_fork_messages().unwrap(), full.fork_messages);
        assert_eq!(
            reader.load_last_assistant_text().unwrap(),
            full.last_assistant_text
        );
        let since = full.entries[2]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            full.clone().into_entries_since(Some(&since)).unwrap(),
            full.entries_since(Some(&since)).unwrap()
        );
    }
}
