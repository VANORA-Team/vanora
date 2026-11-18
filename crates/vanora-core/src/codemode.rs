//! Fixed built-in JavaScript tool orchestration.
//!
//! The QuickJS context is created without a module loader or host libraries.
//! Scripts can reach Rust only through tool calls sent back to `tools::execute`,
//! so every nested call uses the normal permission and cancellation path.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::Write,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use rquickjs::function::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::Builder as TempFileBuilder;
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant as TokioInstant, sleep, sleep_until},
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    AgentEvent, CancellationToken, ClassifierContext, ClassifierOptions, GoalState,
    InteractionClient, InteractionKind, InteractionResponse, ModelConfig, PermissionDecision,
    PermissionMode, ProviderKind, ProviderRequestOptions, ProviderUsage, ProviderUsageCost,
    SubagentConfig, TodoState, ToolCommandExecutor, ToolWorkspace,
    classifier::ClassifierSignal,
    classify,
    codemode_declarations::{
        describe_output, render_tool_sample, render_tool_section, to_codemode_identifier,
    },
    images::{ImagesContext, ImagesOptions},
    mcp::McpClientManager,
    model::{PiImageContent, PiInputContent, PiTextContent, ToolCall, ToolSpec},
    model_catalog::{classifier_models, image_models},
    permissions::{
        Boundary, PermissionCall, PermissionContext, RuleAction, SessionPermissions, decide,
    },
    provider::{
        all_providers, configured_chat_models_with_config, provider_spec, resolve_provider_auth,
    },
    subagent_runtime::BackgroundSubagentManager,
    tools::{self, ToolOutputEventEmitter, ToolResult},
};

const MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
const MAX_TOOL_QUEUE: usize = 8;
const MAX_STORE_VALUE_CHARS: usize = 256 * 1024;
const MAX_STORE_TOTAL_CHARS: usize = 1024 * 1024;
const MAX_OUTPUT_CHARS: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_ITEMS: usize = 100_000;
const CODEMODE_STORE_PERMISSION_KEY: &str = "codemode_store";
const STALLED_CHECK_INTERVAL: Duration = Duration::from_millis(25);
const STALLED_IDLE_GRACE: Duration = Duration::from_millis(500);
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
const CHARS_PER_TOKEN: usize = 4;
const DEFAULT_MAX_CODEMODE_WORKERS: usize = 2;
const MAX_CODEMODE_WORKERS: usize = 16;
const CODEMODE_WORKER_WAIT: Duration = Duration::from_secs(60);
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
const DEFAULT_INLINE_BUDGET: usize = 3_000;
const MAX_YIELD_MS: u64 = 120_000;
const DEFAULT_CODEMODE_WAIT_MS: u64 = 10_000;
const MAX_CELLS: usize = 64;
const PRELUDE_SOURCE: &str = include_str!("codemode_prelude.js");
static CODEMODE_WORKER_LIMIT: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct WorkerPool {
    active: usize,
    waiters: VecDeque<(u64, oneshot::Sender<()>)>,
}

static WORKER_POOL: OnceLock<Mutex<WorkerPool>> = OnceLock::new();
static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

struct WorkerSlot;

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        release_worker();
    }
}

struct WaiterGuard {
    id: u64,
    granted: bool,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.granted {
            remove_waiter(self.id);
        }
    }
}

fn remove_waiter(id: u64) {
    let Some(pool) = WORKER_POOL.get() else {
        return;
    };
    let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    pool.waiters.retain(|(waiter_id, _)| *waiter_id != id);
}

pub(crate) fn normalize_codemode_workers(workers: u64) -> usize {
    workers.clamp(1, MAX_CODEMODE_WORKERS as u64) as usize
}

fn parse_codemode_workers(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(normalize_codemode_workers)
}

/// Apply the process-wide CodeMode worker limit from settings.
pub(crate) fn set_codemode_worker_limit(workers: usize) {
    CODEMODE_WORKER_LIMIT.store(workers.clamp(1, MAX_CODEMODE_WORKERS), Ordering::Release);
}

fn max_codemode_workers() -> usize {
    let configured = CODEMODE_WORKER_LIMIT.load(Ordering::Acquire);
    if configured != 0 {
        return configured;
    }
    std::env::var("VANORA_CODEMODE_WORKERS")
        .ok()
        .as_deref()
        .and_then(parse_codemode_workers)
        .unwrap_or(DEFAULT_MAX_CODEMODE_WORKERS)
}

enum WorkerAdmissionError {
    Aborted,
    TimedOut,
}

async fn acquire_worker_slot(
    deadline: Option<TokioInstant>,
    cancellation: &CancellationToken,
) -> std::result::Result<WorkerSlot, WorkerAdmissionError> {
    let pool = WORKER_POOL.get_or_init(|| Mutex::new(WorkerPool::default()));
    let (sender, receiver) = oneshot::channel();
    let waiter_id = NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if pool.active < max_codemode_workers() {
            pool.active += 1;
            return Ok(WorkerSlot);
        }
        pool.waiters.push_back((waiter_id, sender));
    }
    let mut waiter = WaiterGuard {
        id: waiter_id,
        granted: false,
    };

    let wait_deadline = deadline.map_or_else(
        || TokioInstant::now() + CODEMODE_WORKER_WAIT,
        |deadline| deadline.min(TokioInstant::now() + CODEMODE_WORKER_WAIT),
    );
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(WorkerAdmissionError::Aborted),
        _ = sleep_until(wait_deadline) => Err(WorkerAdmissionError::TimedOut),
        result = receiver => match result {
            Ok(()) => {
                waiter.granted = true;
                Ok(WorkerSlot)
            }
            Err(_) => Err(WorkerAdmissionError::TimedOut),
        },
    }
}

fn release_worker() {
    let Some(pool) = WORKER_POOL.get() else {
        return;
    };
    let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    pool.active = pool.active.saturating_sub(1);
    while pool.active < max_codemode_workers() {
        let Some((_, waiter)) = pool.waiters.pop_front() else {
            break;
        };
        pool.active += 1;
        if waiter.send(()).is_err() {
            pool.active -= 1;
        }
    }
}

pub(crate) type CodeModeStore = BTreeMap<String, Value>;

/// Branch-local changes written by one successful CodeMode script.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoreWrites {
    #[serde(default)]
    pub set: CodeModeStore,
    #[serde(default, rename = "delete")]
    pub deleted: Vec<String>,
}

impl StoreWrites {
    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.deleted.is_empty()
    }
}

pub(crate) fn apply_store_writes(store: &mut CodeModeStore, writes: &StoreWrites) {
    for key in &writes.deleted {
        store.remove(key);
    }
    store.extend(writes.set.clone());
}

#[derive(Clone)]
struct CellOutcome {
    result: ToolResult,
    store_writes: StoreWrites,
    goal: GoalState,
    todos: TodoState,
    session_allowed_tools: HashSet<String>,
    permissions: SessionPermissions,
    cancellation: CancellationToken,
    events: Vec<AgentEvent>,
}

#[derive(Default)]
struct CellShared {
    partial_output: String,
    outcome: Option<Arc<CellOutcome>>,
    effects_applied: bool,
}

struct CellRecord {
    id: String,
    cancellation: CancellationToken,
    abort: tokio::task::AbortHandle,
    shared: Arc<Mutex<CellShared>>,
    notify: Arc<tokio::sync::Notify>,
    started_at: StdInstant,
}

#[derive(Default)]
struct CellRegistry {
    next_id: u64,
    cells: HashMap<String, Arc<CellRecord>>,
}

static CELL_REGISTRY: OnceLock<Mutex<CellRegistry>> = OnceLock::new();

fn cell_registry() -> &'static Mutex<CellRegistry> {
    CELL_REGISTRY.get_or_init(|| Mutex::new(CellRegistry::default()))
}

fn register_cell(
    cancellation: CancellationToken,
    abort: tokio::task::AbortHandle,
    shared: Arc<Mutex<CellShared>>,
    notify: Arc<tokio::sync::Notify>,
    started_at: StdInstant,
) -> Arc<CellRecord> {
    let mut registry = cell_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    prune_finished_cells(&mut registry);
    registry.next_id = registry.next_id.saturating_add(1);
    let id = format!("cell-{}", registry.next_id);
    let record = Arc::new(CellRecord {
        id: id.clone(),
        cancellation,
        abort,
        shared,
        notify,
        started_at,
    });
    registry.cells.insert(id, Arc::clone(&record));
    record
}

fn prune_finished_cells(registry: &mut CellRegistry) {
    while registry.cells.len() >= MAX_CELLS {
        let finished = registry
            .cells
            .iter()
            .find(|(_, record)| {
                record
                    .shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .outcome
                    .is_some()
            })
            .map(|(id, _)| id.clone());
        let Some(id) = finished else {
            break;
        };
        registry.cells.remove(&id);
    }
}

fn lookup_cell(id: &str) -> Option<Arc<CellRecord>> {
    cell_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cells
        .get(id)
        .cloned()
}

fn remove_cell(id: &str) -> Option<Arc<CellRecord>> {
    cell_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cells
        .remove(id)
}

fn claim_cell_outcome(record: &CellRecord) -> Option<(CellOutcome, bool)> {
    let mut shared = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let outcome = shared.outcome.as_ref()?.as_ref().clone();
    let apply_effects = !shared.effects_applied;
    shared.effects_applied = true;
    Some((outcome, apply_effects))
}

async fn wait_for_cell(record: &CellRecord, timeout: Duration) -> Option<(CellOutcome, bool)> {
    let deadline = TokioInstant::now() + timeout;
    loop {
        if let Some(outcome) = claim_cell_outcome(record) {
            return Some(outcome);
        }
        if timeout.is_zero() {
            return None;
        }
        let notified = record.notify.notified();
        if let Some(outcome) = claim_cell_outcome(record) {
            return Some(outcome);
        }
        tokio::select! {
            _ = notified => {}
            _ = sleep_until(deadline) => return claim_cell_outcome(record),
        }
    }
}

fn validate_store(store: &CodeModeStore) -> Result<()> {
    let mut total = 0usize;
    for (key, value) in store {
        let serialized = serde_json::to_string(value)?;
        let value_chars = serialized.encode_utf16().count();
        if value_chars > MAX_STORE_VALUE_CHARS {
            bail!(
                "store({key:?}) value has {value_chars} characters of JSON, more than the limit of {MAX_STORE_VALUE_CHARS}"
            );
        }
        total = total
            .saturating_add(key.encode_utf16().count())
            .saturating_add(value_chars);
    }
    if total > MAX_STORE_TOTAL_CHARS {
        bail!(
            "store is full: stored values would exceed {MAX_STORE_TOTAL_CHARS} characters of JSON"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn authorize_action(
    permission_key: &str,
    tool_name: &str,
    input: Value,
    permissions: &SessionPermissions,
    boundary: Boundary,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let permission_call = PermissionCall::new(tool_name, &input);
    let decision = decide(
        &permission_call,
        &PermissionContext::new(permissions.policy, boundary, &permissions.rules)
            .with_plan_active(permissions.plan.is_active()),
    );
    match decision.action {
        RuleAction::Allow => return Ok(()),
        RuleAction::Deny => bail!("{}", decision.reason),
        RuleAction::Ask => {}
    }
    if permissions.rules.ask_match(&permission_call).is_none()
        && session_allowed_tools.contains(permission_key)
    {
        return Ok(());
    }
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "{tool_name} requires permission ({}), but no interaction frontend is connected",
            decision.reason
        )
    })?;
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        response = interaction.request(InteractionKind::Permission {
            tool_name: tool_name.to_owned(),
            input,
        }) => response,
    }
    .context("permission request failed; refusing to run the action")?;
    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(permission_key.to_owned());
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied permission to run {tool_name}")
        }
        InteractionResponse::Answer(_) => {
            bail!("{tool_name} permission request received an answer")
        }
        InteractionResponse::Plan(_) => {
            bail!("{tool_name} permission request received a plan decision")
        }
    }
}

async fn authorize_model_call(
    operation: &str,
    arguments: &Value,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let model = arguments
        .as_array()
        .and_then(|arguments| arguments.first())
        .and_then(|model| {
            let provider = model.get("provider").and_then(Value::as_str)?;
            let id = model.get("id").and_then(Value::as_str)?;
            Some(format!("{provider}/{id}"))
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let input = serde_json::json!({
        "operation": operation,
        "model": model,
    });
    authorize_action(
        &format!("models.{operation}"),
        &format!("models.{operation}"),
        input,
        permissions,
        Boundary::OutsideSandbox,
        interaction,
        session_allowed_tools,
        cancellation,
    )
    .await
}

async fn authorize_store_writes(
    writes: &StoreWrites,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let input = serde_json::json!({
        "action": "update_session_store",
        "set_keys": writes.set.keys().collect::<Vec<_>>(),
        "delete_keys": writes.deleted,
    });
    authorize_action(
        CODEMODE_STORE_PERMISSION_KEY,
        "CodeMode store",
        input,
        permissions,
        Boundary::InsideSandbox,
        interaction,
        session_allowed_tools,
        cancellation,
    )
    .await
}

#[derive(Clone, Serialize)]
struct ToolManifestEntry {
    name: String,
    js_name: String,
    #[serde(skip_serializing)]
    description: String,
    sample: String,
    #[serde(skip_serializing)]
    input_schema: Value,
    #[serde(skip_serializing)]
    namespace: Option<String>,
    #[serde(skip_serializing)]
    namespace_description: Option<String>,
    #[serde(skip_serializing)]
    namespace_instructions: Option<String>,
}

impl ToolManifestEntry {
    fn from_spec(tool: &ToolSpec) -> Self {
        Self::from_spec_with_namespace(tool, None, None)
    }

    fn from_spec_with_namespace(
        tool: &ToolSpec,
        namespace_description: Option<String>,
        namespace_instructions: Option<String>,
    ) -> Self {
        let output_schema = tool_output_schema(&tool.name);
        let sample = render_tool_sample(
            &tool.name,
            &tool.description,
            &tool.input_schema,
            &output_schema,
        );
        Self {
            name: tool.name.clone(),
            js_name: to_codemode_identifier(&tool.name),
            description: tool.description.clone(),
            sample,
            input_schema: tool.input_schema.clone(),
            namespace: mcp_namespace(&tool.name).map(str::to_owned),
            namespace_description,
            namespace_instructions,
        }
    }
}

struct ToolSearchEntry {
    name: String,
    js_name: String,
    sample: String,
    search_text: String,
    namespace: Option<String>,
    namespace_description: Option<String>,
    namespace_instructions: Option<String>,
    namespace_text: String,
}

impl From<&ToolManifestEntry> for ToolSearchEntry {
    fn from(tool: &ToolManifestEntry) -> Self {
        let mut parts = vec![tool.description.clone()];
        let mut seen_refs = HashSet::new();
        append_schema_search_text(
            &tool.input_schema,
            &tool.input_schema,
            &mut parts,
            &mut seen_refs,
        );
        let namespace_text = [
            tool.namespace.clone().unwrap_or_default(),
            tool.namespace_description.clone().unwrap_or_default(),
            tool.namespace_instructions.clone().unwrap_or_default(),
        ]
        .join(" ");
        Self {
            name: tool.name.clone(),
            js_name: tool.js_name.clone(),
            sample: tool.sample.clone(),
            search_text: parts
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            namespace: tool.namespace.clone(),
            namespace_description: tool.namespace_description.clone(),
            namespace_instructions: tool.namespace_instructions.clone(),
            namespace_text,
        }
    }
}

/// Rank model-deferred tool definitions with the same BM25 document used by
/// CodeMode's `searchTools()`. This keeps direct model activation and script
/// discovery consistent.
pub(crate) fn search_tool_specs(query: &str, limit: usize, tools: &[ToolSpec]) -> Vec<usize> {
    let entries = tools
        .iter()
        .map(|tool| ToolSearchEntry::from(&ToolManifestEntry::from_spec(tool)))
        .collect::<Vec<_>>();
    rank_tools(query, None, limit, &entries)
}

struct IndexedTool<'a> {
    entry_index: usize,
    entry: &'a ToolSearchEntry,
    name_terms: HashSet<String>,
    local_name_terms: Vec<String>,
    text_counts: HashMap<String, usize>,
    text_length: usize,
    namespace_terms: HashSet<String>,
}

struct ScoredTool {
    index: usize,
    exact: bool,
    covered: usize,
    score: f64,
}

struct NestedToolCall {
    id: String,
    name: String,
    input: Value,
    reply: oneshot::Sender<BridgeReply>,
}

struct ModelCall {
    operation: String,
    arguments: Value,
    reply: oneshot::Sender<BridgeReply>,
}

type NestedCallFuture<'a> =
    BoxFuture<'a, (usize, oneshot::Sender<BridgeReply>, ToolResult, StdInstant)>;
type SubagentCallFuture<'a> = BoxFuture<
    'a,
    (
        usize,
        oneshot::Sender<BridgeReply>,
        ToolResult,
        StdInstant,
        HashSet<String>,
    ),
>;
type ModelCallFuture<'a> = BoxFuture<
    'a,
    (
        Option<usize>,
        oneshot::Sender<BridgeReply>,
        ModelCallOutcome,
    ),
>;

#[derive(Serialize)]
struct BridgeReply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodeModeNestedCall {
    id: String,
    name: String,
    args: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
    #[serde(skip)]
    started_at: StdInstant,
}

enum CodeModeOutputItem {
    Text { text: String, console: bool },
    Image(PiImageContent),
}

struct PendingCallGuard(Arc<AtomicUsize>);

impl PendingCallGuard {
    fn new(pending_calls: Arc<AtomicUsize>) -> Self {
        pending_calls.fetch_add(1, Ordering::AcqRel);
        Self(pending_calls)
    }
}

impl Drop for PendingCallGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ParsedSource {
    code: String,
    timeout: Option<Duration>,
    max_output_tokens: usize,
}

enum ScriptFailure {
    Script(String),
    Timeout,
    Aborted,
    Sandbox(String),
}

const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

struct CodeModeModelRuntime {
    config: ModelConfig,
    cancellation: CancellationToken,
    semaphore: Arc<Semaphore>,
    active_kind: ProviderKind,
    active_provider: String,
    active_api_key: Option<String>,
    active_base_url: Option<String>,
    request_options: ProviderRequestOptions,
    provider_overrides: HashMap<String, (Option<String>, Option<String>)>,
}

struct ModelCallOutcome {
    reply: BridgeReply,
    status: &'static str,
    error: Option<String>,
    cost: Option<f64>,
    usage: Option<ProviderUsage>,
}

impl ModelCallOutcome {
    fn ok(value: Value) -> Self {
        Self {
            reply: BridgeReply {
                ok: true,
                value: Some(value),
                error: None,
            },
            status: "ok",
            error: None,
            cost: None,
            usage: None,
        }
    }

    fn error(message: String) -> Self {
        Self {
            reply: BridgeReply {
                ok: false,
                value: None,
                error: Some(message.clone()),
            },
            status: "error",
            error: Some(message),
            cost: None,
            usage: None,
        }
    }

    fn model_result(value: Value) -> Self {
        let status = match value
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("error")
        {
            "stop" => "ok",
            "aborted" => "cancelled",
            _ => "error",
        };
        let error = value
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cost = value.pointer("/usage/cost/total").and_then(Value::as_f64);
        let usage = provider_usage_from_value(&value);
        Self {
            reply: BridgeReply {
                ok: true,
                value: Some(value),
                error: None,
            },
            status,
            error,
            cost,
            usage,
        }
    }
}

fn usage_u64(value: Option<&Value>) -> u64 {
    value
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_f64().map(|number| number.max(0.0).round() as u64))
        })
        .unwrap_or_default()
}

fn usage_optional_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_f64().map(|number| number.max(0.0).round() as u64))
    })
}

fn provider_usage_from_value(value: &Value) -> Option<ProviderUsage> {
    let usage = value.get("usage")?;
    let cost = usage.get("cost");
    Some(ProviderUsage {
        input_tokens: usage_u64(usage.get("input")),
        output_tokens: usage_u64(usage.get("output")),
        cache_read_tokens: usage_u64(usage.get("cacheRead")),
        cache_write_tokens: usage_u64(usage.get("cacheWrite")),
        cost: cost.map(|cost| ProviderUsageCost {
            input: cost
                .get("input")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            output: cost
                .get("output")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            cache_read: cost
                .get("cacheRead")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            cache_write: cost
                .get("cacheWrite")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            total: cost
                .get("total")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            total_from_provider: cost.get("totalFromProvider").and_then(Value::as_bool),
        }),
        cache_write_1h_tokens: usage_optional_u64(usage.get("cacheWrite1h")),
        reasoning_tokens: usage_optional_u64(usage.get("reasoning")),
        total_tokens: usage_u64(usage.get("totalTokens")),
    })
}

fn merge_provider_usage(current: Option<ProviderUsage>, next: ProviderUsage) -> ProviderUsage {
    let mut current = current.unwrap_or_default();
    current.input_tokens = current.input_tokens.saturating_add(next.input_tokens);
    current.output_tokens = current.output_tokens.saturating_add(next.output_tokens);
    current.cache_read_tokens = current
        .cache_read_tokens
        .saturating_add(next.cache_read_tokens);
    current.cache_write_tokens = current
        .cache_write_tokens
        .saturating_add(next.cache_write_tokens);
    current.total_tokens = current.total_tokens.saturating_add(next.total_tokens);
    current.cache_write_1h_tokens =
        add_optional_u64(current.cache_write_1h_tokens, next.cache_write_1h_tokens);
    current.reasoning_tokens = add_optional_u64(current.reasoning_tokens, next.reasoning_tokens);
    current.cost = match (current.cost, next.cost) {
        (None, None) => None,
        (Some(mut current), Some(next)) => {
            current.input += next.input;
            current.output += next.output;
            current.cache_read += next.cache_read;
            current.cache_write += next.cache_write;
            current.total += next.total;
            current.total_from_provider = current.total_from_provider.or(next.total_from_provider);
            Some(current)
        }
        (Some(current), None) => Some(current),
        (None, Some(next)) => Some(next),
    };
    current
}

fn add_optional_u64(current: Option<u64>, next: Option<u64>) -> Option<u64> {
    match (current, next) {
        (Some(current), Some(next)) => Some(current.saturating_add(next)),
        (current, None) => current,
        (None, next) => next,
    }
}

impl CodeModeModelRuntime {
    fn new(cancellation: &CancellationToken, subagent_config: &SubagentConfig) -> Self {
        let active_api_key = subagent_config.api_key_override.clone().or_else(|| {
            (!subagent_config.api_key.is_empty()).then(|| subagent_config.api_key.clone())
        });
        let active_base_url = subagent_config
            .base_url_override
            .clone()
            .or_else(|| subagent_config.base_url.clone());
        Self {
            config: ModelConfig::load_default().unwrap_or_default(),
            cancellation: cancellation.clone(),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_MODEL_CALLS)),
            active_kind: subagent_config.provider.clone(),
            active_provider: subagent_config.provider.id().to_owned(),
            active_api_key,
            active_base_url,
            request_options: subagent_config.request_options.clone(),
            provider_overrides: subagent_config.provider_overrides_map(),
        }
    }

    async fn resolve_auth(
        &self,
        provider: &str,
        kind: ProviderKind,
    ) -> Result<crate::provider::ResolvedProviderAuth, String> {
        let active = provider == self.active_provider;
        let provider_override = self.provider_overrides.get(provider);
        let explicit_key = if active {
            self.active_api_key.clone()
        } else {
            provider_override.and_then(|(api_key, _)| api_key.clone())
        };
        let base_url = if active {
            self.active_base_url.as_deref()
        } else {
            provider_override.and_then(|(_, base_url)| base_url.as_deref())
        };
        let allow_generic_api_key = active || provider_override.is_some();
        let mut auth = resolve_provider_auth(kind, explicit_key, base_url, allow_generic_api_key)
            .await
            .map_err(|error| format!("{error:#}"))?;
        if let Some(env) = &self.request_options.env {
            let target = auth.request_options.env.get_or_insert_with(BTreeMap::new);
            for (key, value) in env {
                target.insert(key.clone(), value.clone());
            }
        }
        if let Some(headers) = &self.request_options.headers {
            let target = auth
                .request_options
                .headers
                .get_or_insert_with(BTreeMap::new);
            for (key, value) in headers {
                target.insert(key.clone(), value.clone());
            }
        }
        if self.request_options.timeout_ms.is_some() {
            auth.request_options.timeout_ms = self.request_options.timeout_ms;
        }
        if self.request_options.max_retries.is_some() {
            auth.request_options.max_retries = self.request_options.max_retries;
        }
        if self.request_options.max_retry_delay_ms.is_some() {
            auth.request_options.max_retry_delay_ms = self.request_options.max_retry_delay_ms;
        }
        if self.request_options.temperature.is_some() {
            auth.request_options.temperature = self.request_options.temperature;
        }
        Ok(auth)
    }

    fn provider_ids(&self) -> Vec<String> {
        let mut ids = all_providers()
            .iter()
            .map(|provider| provider.id.to_owned())
            .collect::<Vec<_>>();
        for id in self.config.provider_ids() {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        }
        ids
    }

    fn model_type(value: Option<&Value>) -> Result<&'static str, String> {
        match value.and_then(Value::as_str) {
            Some("chat") => Ok("chat"),
            Some("image") => Ok("image"),
            Some("classifier") => Ok("classifier"),
            Some(other) => Err(format!(
                "Unknown model type {other:?}. Use \"chat\", \"image\", or \"classifier\"."
            )),
            None => Err("model type must be a string".to_owned()),
        }
    }

    fn optional_provider(value: Option<&Value>) -> Result<Option<&str>, String> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(provider)) => Ok(Some(provider)),
            Some(_) => Err("provider must be a string".to_owned()),
        }
    }

    fn model_json(value: Value, model_type: &str) -> Value {
        let mut object = value.as_object().cloned().unwrap_or_default();
        object.remove("headers");
        object.insert("type".to_owned(), Value::String(model_type.to_owned()));
        Value::Object(object)
    }

    fn models_of_type(&self, model_type: &str, provider: Option<&str>) -> Result<Value, String> {
        let models = match model_type {
            "chat" => {
                let providers = provider
                    .map_or_else(|| self.provider_ids(), |provider| vec![provider.to_owned()]);
                let mut models = Vec::new();
                for provider in providers {
                    for model in self
                        .config
                        .chat_models(&provider)
                        .map_err(|error| format!("{error:#}"))?
                    {
                        models.push(Self::model_json(
                            model
                                .to_pi_model_value()
                                .map_err(|error| error.to_string())?,
                            "chat",
                        ));
                    }
                }
                models
            }
            "classifier" => classifier_models(provider)
                .into_iter()
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "classifier"))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            "image" => image_models(provider)
                .into_iter()
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "image"))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => unreachable!(),
        };
        Ok(Value::Array(models))
    }

    fn model_of_type(
        &self,
        model_type: &str,
        provider: &str,
        id: &str,
    ) -> Result<Option<Value>, String> {
        let model = match model_type {
            "chat" => self
                .config
                .chat_models(provider)
                .map_err(|error| format!("{error:#}"))?
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    model
                        .to_pi_model_value()
                        .map(|value| Self::model_json(value, "chat"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            "classifier" => classifier_models(Some(provider))
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "classifier"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            "image" => image_models(Some(provider))
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "image"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            _ => unreachable!(),
        };
        Ok(model)
    }

    async fn available_of_type(
        &self,
        model_type: &str,
        provider: Option<&str>,
    ) -> Result<Value, String> {
        match model_type {
            "chat" => {
                let filter = match provider {
                    Some(provider) => match self
                        .config
                        .provider_kind(provider)
                        .map_err(|error| format!("{error:#}"))?
                    {
                        Some(provider) => Some(provider),
                        None => return Ok(Value::Array(Vec::new())),
                    },
                    None => None,
                };
                let active = provider == Some(self.active_provider.as_str());
                let explicit_key = active.then(|| self.active_api_key.clone()).flatten();
                let base_url = active.then_some(self.active_base_url.as_deref()).flatten();
                let mut configured = configured_chat_models_with_config(
                    filter,
                    None,
                    explicit_key,
                    base_url,
                    Some(&self.config),
                )
                .await
                .map_err(|error| format!("{error:#}"))?;
                if provider.is_none()
                    && (self.active_api_key.is_some() || self.active_base_url.is_some())
                    && let Ok(extra) = configured_chat_models_with_config(
                        Some(self.active_kind.clone()),
                        None,
                        self.active_api_key.clone(),
                        self.active_base_url.as_deref(),
                        Some(&self.config),
                    )
                    .await
                    && let Some(entry) = extra
                        .into_iter()
                        .find(|entry| entry.provider.id() == self.active_provider)
                {
                    if let Some(existing) = configured
                        .iter_mut()
                        .find(|existing| existing.provider.id() == self.active_provider)
                    {
                        *existing = entry;
                    } else {
                        configured.push(entry);
                    }
                }
                let models = configured
                    .into_iter()
                    .flat_map(|provider| provider.models)
                    .map(|model| {
                        model
                            .to_pi_model_value()
                            .map(|value| Self::model_json(value, "chat"))
                            .map_err(|error| error.to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Value::Array(models))
            }
            "classifier" | "image" => {
                let providers = provider
                    .map_or_else(|| self.provider_ids(), |provider| vec![provider.to_owned()]);
                let mut models = Vec::new();
                for provider in providers {
                    let Some(spec) = provider_spec(&provider) else {
                        continue;
                    };
                    let apis = if model_type == "classifier" {
                        spec.classifier_apis
                    } else {
                        spec.image_apis
                    };
                    if apis.is_empty() {
                        continue;
                    }
                    let Some(kind) = self
                        .config
                        .provider_kind(&provider)
                        .map_err(|error| format!("{error:#}"))?
                    else {
                        continue;
                    };
                    let auth = self.resolve_auth(&provider, kind).await?;
                    if !auth.configured {
                        continue;
                    }
                    if model_type == "classifier" {
                        for model in classifier_models(Some(&provider)) {
                            if apis.contains(&model.api.as_str()) {
                                models.push(Self::model_json(
                                    serde_json::to_value(model)
                                        .map_err(|error| error.to_string())?,
                                    "classifier",
                                ));
                            }
                        }
                    } else {
                        for model in image_models(Some(&provider)) {
                            if apis.contains(&model.api.as_str()) {
                                models.push(Self::model_json(
                                    serde_json::to_value(model)
                                        .map_err(|error| error.to_string())?,
                                    "image",
                                ));
                            }
                        }
                    }
                }
                Ok(Value::Array(models))
            }
            _ => unreachable!(),
        }
    }

    fn validate_classifier_context(value: &Value) -> Result<(), String> {
        let context = value.as_object().ok_or_else(|| {
            "models.classify() expects a context object as its second argument".to_owned()
        })?;
        let state = context
            .get("state")
            .ok_or_else(|| "models.classify() context.state must be an object".to_owned())?;
        if !state.is_object() {
            return Err("models.classify() context.state must be an object".to_owned());
        }
        if let Some(images) = context.get("images") {
            let images = images
                .as_array()
                .ok_or_else(|| "models.classify() context.images must be an array".to_owned())?;
            for (index, image) in images.iter().enumerate() {
                let valid = image
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind == "image")
                    && image.get("data").and_then(Value::as_str).is_some()
                    && image.get("mimeType").and_then(Value::as_str).is_some();
                if !valid {
                    return Err(format!(
                        "models.classify() context.images[{index}] must be an image block {{ type: \"image\", data, mimeType }}"
                    ));
                }
            }
        }
        let questions = context
            .get("questions")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                "models.classify() context.questions must map question IDs to questions".to_owned()
            })?;
        if questions.is_empty() {
            return Err(
                "models.classify() context.questions must map question IDs to questions".to_owned(),
            );
        }
        for (id, question) in questions {
            let at = format!("context.questions.{id}");
            let question = question
                .as_object()
                .ok_or_else(|| format!("models.classify() {at} must be a question object"))?;
            if !question.get("instructions").is_some_and(Value::is_string) {
                return Err(format!(
                    "models.classify() {at}.instructions must be a string"
                ));
            }
            match question.get("type").and_then(Value::as_str) {
                Some("choice") => {
                    let Some(criteria) = question.get("criteria").and_then(Value::as_object) else {
                        return Err(format!(
                            "models.classify() {at} is a \"choice\" question, so criteria must map each label to its meaning"
                        ));
                    };
                    if !criteria.values().all(Value::is_string) {
                        return Err(format!(
                            "models.classify() {at} is a \"choice\" question, so criteria must map each label to its meaning"
                        ));
                    }
                }
                Some("score") => {
                    let Some(criteria) = question.get("criteria").and_then(Value::as_array) else {
                        return Err(format!(
                            "models.classify() {at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                        ));
                    };
                    if criteria.is_empty() || !criteria.iter().all(Value::is_string) {
                        return Err(format!(
                            "models.classify() {at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                        ));
                    }
                }
                Some("bool") => {
                    let valid = question.get("criteria").is_some_and(|criteria| {
                        criteria.get("true").is_some_and(Value::is_string)
                            && criteria.get("false").is_some_and(Value::is_string)
                    });
                    if !valid {
                        return Err(format!(
                            "models.classify() {at} is a \"bool\" question, so criteria must be {{ true: string, false: string }}"
                        ));
                    }
                }
                Some(other) => {
                    return Err(format!(
                        "models.classify() {at}.type must be \"choice\", \"score\", or \"bool\", got {other:?}"
                    ));
                }
                None => {
                    return Err(format!(
                        "models.classify() {at}.type must be \"choice\", \"score\", or \"bool\""
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_images_context(value: &Value) -> Result<(), String> {
        let context = value.as_object().ok_or_else(|| {
            "models.generateImages() expects a context object as its second argument".to_owned()
        })?;
        let input = context
            .get("input")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                "models.generateImages() context.input must be a non-empty array of blocks"
                    .to_owned()
            })?;
        if input.is_empty() {
            return Err(
                "models.generateImages() context.input must be a non-empty array of blocks"
                    .to_owned(),
            );
        }
        for (index, block) in input.iter().enumerate() {
            let valid = match block.get("type").and_then(Value::as_str) {
                Some("text") => block.get("text").is_some_and(Value::is_string),
                Some("image") => {
                    block.get("data").is_some_and(Value::is_string)
                        && block.get("mimeType").is_some_and(Value::is_string)
                }
                _ => false,
            };
            if !valid {
                return Err(format!(
                    "models.generateImages() context.input[{index}] must be a text or image block"
                ));
            }
        }
        Ok(())
    }

    fn model_ref(value: &Value) -> Result<(&str, &str), String> {
        let object = value
            .as_object()
            .ok_or_else(|| "model must be an object with provider and id".to_owned())?;
        let provider = object
            .get("provider")
            .and_then(Value::as_str)
            .ok_or_else(|| "model.provider must be a string".to_owned())?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "model.id must be a string".to_owned())?;
        Ok((provider, id))
    }

    async fn classify_model(&self, model: &Value, context: &Value) -> Result<Value, String> {
        let (provider, id) = Self::model_ref(model)?;
        let model = classifier_models(Some(provider))
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| {
                let actual = if self
                    .config
                    .chat_models(provider)
                    .ok()
                    .is_some_and(|models| models.iter().any(|model| model.id == id))
                {
                    Some("chat")
                } else if image_models(Some(provider))
                    .into_iter()
                    .any(|model| model.id == id)
                {
                    Some("image")
                } else {
                    None
                };
                match actual {
                    Some(actual) => {
                        format!("\"{provider}/{id}\" is a {actual} model, not a classifier model.")
                    }
                    None => format!("Unknown classifier model \"{provider}/{id}\"."),
                }
            })?;
        let spec =
            provider_spec(provider).ok_or_else(|| format!("Unknown provider: {provider}"))?;
        if !spec.classifier_apis.contains(&model.api.as_str()) {
            return Err(format!(
                "Provider {provider} does not support classifier model {id}"
            ));
        }
        let kind = self
            .config
            .provider_kind(provider)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("Unknown provider: {provider}"))?;
        let auth = self.resolve_auth(provider, kind).await?;
        if !auth.configured {
            return Err(format!("Provider is not configured: {provider}"));
        }
        Self::validate_classifier_context(context)?;
        let context: ClassifierContext = serde_json::from_value(context.clone())
            .map_err(|error| format!("models.classify() invalid context: {error}"))?;
        let signal = ClassifierSignal::new();
        let options = ClassifierOptions {
            api_key: Some(auth.api_key),
            env: auth.request_options.env.unwrap_or_default(),
            headers: auth.request_options.headers.unwrap_or_default(),
            timeout: auth.request_options.timeout_ms.map(Duration::from_millis),
            max_retries: auth.request_options.max_retries,
            max_retry_delay: auth
                .request_options
                .max_retry_delay_ms
                .map(Duration::from_millis),
            temperature: auth.request_options.temperature,
            signal: Some(signal.clone()),
            ..ClassifierOptions::default()
        };
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let classify = classify(&model, &context, &options);
        tokio::pin!(classify);
        let result = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => {
                signal.abort();
                classify.await
            }
            result = &mut classify => result,
        };
        serde_json::to_value(result).map_err(|error| error.to_string())
    }

    async fn generate_images_model(&self, model: &Value, context: &Value) -> Result<Value, String> {
        let (provider, id) = Self::model_ref(model)?;
        let model = image_models(Some(provider))
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| {
                let actual = if self
                    .config
                    .chat_models(provider)
                    .ok()
                    .is_some_and(|models| models.iter().any(|model| model.id == id))
                {
                    Some("chat")
                } else if classifier_models(Some(provider))
                    .into_iter()
                    .any(|model| model.id == id)
                {
                    Some("classifier")
                } else {
                    None
                };
                match actual {
                    Some(actual) => {
                        format!("\"{provider}/{id}\" is a {actual} model, not an image model.")
                    }
                    None => format!("Unknown image model \"{provider}/{id}\"."),
                }
            })?;
        let spec =
            provider_spec(provider).ok_or_else(|| format!("Unknown provider: {provider}"))?;
        if !spec.image_apis.contains(&model.api.as_str()) {
            return Err(format!(
                "Provider {provider} does not support image model {id}"
            ));
        }
        let kind = self
            .config
            .provider_kind(provider)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("Unknown provider: {provider}"))?;
        let auth = self.resolve_auth(provider, kind).await?;
        if !auth.configured {
            return Err(format!("Provider is not configured: {provider}"));
        }
        Self::validate_images_context(context)?;
        let context: ImagesContext = serde_json::from_value(context.clone())
            .map_err(|error| format!("models.generateImages() invalid context: {error}"))?;
        let options = ImagesOptions {
            api_key: Some(auth.api_key),
            env: auth.request_options.env,
            headers: auth.request_options.headers.unwrap_or_default(),
            timeout: auth.request_options.timeout_ms.map(Duration::from_millis),
            max_retries: auth.request_options.max_retries,
            max_retry_delay: auth
                .request_options
                .max_retry_delay_ms
                .map(Duration::from_millis),
            cancellation: Some(self.cancellation.clone()),
            ..ImagesOptions::default()
        };
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let result =
            crate::images::generate_images_with_pi_credentials(&model, &context, &options).await;
        serde_json::to_value(result).map_err(|error| error.to_string())
    }

    async fn handle(&self, operation: &str, arguments: &Value) -> Result<ModelCallOutcome, String> {
        let arguments = arguments
            .as_array()
            .ok_or_else(|| "model arguments must be an array".to_owned())?;
        match operation {
            "getModelsOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = Self::optional_provider(arguments.get(1))?;
                Ok(ModelCallOutcome::ok(
                    self.models_of_type(model_type, provider)?,
                ))
            }
            "getAvailableOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = Self::optional_provider(arguments.get(1))?;
                Ok(ModelCallOutcome::ok(
                    self.available_of_type(model_type, provider).await?,
                ))
            }
            "getModelOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = arguments.get(1).and_then(Value::as_str).ok_or_else(|| {
                    "models.getModelOfType(type, provider, id) expects three strings".to_owned()
                })?;
                let id = arguments.get(2).and_then(Value::as_str).ok_or_else(|| {
                    "models.getModelOfType(type, provider, id) expects three strings".to_owned()
                })?;
                let value = self.model_of_type(model_type, provider, id)?;
                Ok(ModelCallOutcome {
                    reply: BridgeReply {
                        ok: true,
                        value,
                        error: None,
                    },
                    status: "ok",
                    error: None,
                    cost: None,
                    usage: None,
                })
            }
            "classify" => {
                let model = arguments
                    .first()
                    .ok_or_else(|| "models.classify() expects a model".to_owned())?;
                let context = arguments
                    .get(1)
                    .ok_or_else(|| "models.classify() expects a context".to_owned())?;
                Ok(ModelCallOutcome::model_result(
                    self.classify_model(model, context).await?,
                ))
            }
            "generateImages" => {
                let model = arguments
                    .first()
                    .ok_or_else(|| "models.generateImages() expects a model".to_owned())?;
                let context = arguments
                    .get(1)
                    .ok_or_else(|| "models.generateImages() expects a context".to_owned())?;
                Ok(ModelCallOutcome::model_result(
                    self.generate_images_model(model, context).await?,
                ))
            }
            _ => Err(format!("unknown model operation {operation:?}")),
        }
    }
}

/// Run a script while servicing each nested call through the built-in tool
/// executor. Without `yield_time_ms` the call waits for the script to finish;
/// with a yield value it runs in a background cell and returns either the
/// final result or a running result with a stable cell id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    call_id: &str,
    input: &Value,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    _persist_plan: &mut impl FnMut(&crate::permissions::PlanState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
) -> ToolResult {
    let Some(source) = input.get("code").and_then(Value::as_str) else {
        return error_result("codemode requires a string field `code`");
    };
    let yield_time = match parse_yield_time(input, "yield_time_ms", None) {
        Ok(yield_time) => yield_time,
        Err(error) => return error_result(format!("{error:#}")),
    };
    let parsed = match parse_source(source) {
        Ok(source) => source,
        Err(error) => return error_result(format!("{error:#}")),
    };

    let mut definitions = match tools::definitions_for(allowed_tools) {
        Ok(definitions) => definitions,
        Err(error) => return error_result(format!("codemode tool setup failed: {error:#}")),
    };
    definitions.extend(
        mcp.definitions()
            .iter()
            .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
            .cloned(),
    );
    let manifest = definitions
        .into_iter()
        // Avoid recursive runtimes. Goal and TODO state is persisted by the
        // cell consumer after execution, not from a background task.
        // `tool_search` changes the model's declared tool loadout; it is not a
        // script-callable operation, matching Pi's model-only tool.
        .filter(|tool| {
            !matches!(
                tool.name.as_str(),
                "codemode" | "codemode_wait" | "codemode_terminate" | "tool_search"
            )
        })
        .map(|tool| {
            let namespace = mcp_namespace(&tool.name);
            let description = namespace
                .and_then(|namespace| mcp.namespace_description(namespace))
                .map(str::to_owned);
            let instructions = namespace
                .and_then(|namespace| mcp.namespace_instructions(namespace))
                .map(str::to_owned);
            ToolManifestEntry::from_spec_with_namespace(&tool, description, instructions)
        })
        .collect::<Vec<_>>();
    let available = manifest
        .iter()
        .map(|tool| tool.name.to_owned())
        .collect::<HashSet<_>>();
    let codemode_store_json = match serde_json::to_string(codemode_store) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not encode CodeMode store: {error}")),
    };

    let started_at = StdInstant::now();
    let deadline = parsed.timeout.map(|timeout| TokioInstant::now() + timeout);
    let job = CellJob {
        call_id: call_id.to_owned(),
        parsed,
        manifest,
        available,
        root: root.to_path_buf(),
        workspace: workspace.clone(),
        command_executor: Arc::clone(command_executor),
        permissions: permissions.clone(),
        interaction: interaction.cloned(),
        session_allowed_tools: session_allowed_tools.clone(),
        mcp: mcp.clone(),
        goal: goal.clone(),
        todos: todos.clone(),
        codemode_store_json,
        subagent_config: subagent_config.clone(),
        background_subagents: background_subagents.cloned(),
        cancellation: cancellation.clone(),
        model_image_resize: model_image_resize.cloned(),
        started_at,
        deadline,
    };

    if let Some(yield_time) = yield_time {
        let record = start_cell(job);
        match wait_for_cell(&record, yield_time).await {
            Some((outcome, apply_effects)) => {
                consume_cell_outcome(
                    outcome,
                    apply_effects,
                    crate::tools::permission_mode_for_policy(permissions.policy),
                    interaction,
                    session_allowed_tools,
                    goal,
                    todos,
                    persist_goal,
                    persist_todos,
                    emit_event,
                    codemode_store,
                    persist_codemode_store,
                )
                .await
            }
            None => running_cell_result(&record),
        }
    } else {
        let shared = Arc::new(Mutex::new(CellShared::default()));
        let outcome = run_cell(job, shared, LiveCellEvents { sink: emit_event }).await;
        consume_cell_outcome(
            outcome,
            true,
            crate::tools::permission_mode_for_policy(permissions.policy),
            interaction,
            session_allowed_tools,
            goal,
            todos,
            persist_goal,
            persist_todos,
            emit_event,
            codemode_store,
            persist_codemode_store,
        )
        .await
    }
}

/// Wait for a background CodeMode cell to finish, up to `yield_time_ms`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_wait(
    input: &Value,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let Some(cell_id) = input.get("cell_id").and_then(Value::as_str) else {
        return error_result("codemode_wait requires a string field `cell_id`");
    };
    let yield_time = match parse_yield_time(
        input,
        "yield_time_ms",
        Some(Duration::from_millis(DEFAULT_CODEMODE_WAIT_MS)),
    ) {
        Ok(yield_time) => yield_time.unwrap_or_default(),
        Err(error) => return error_result(format!("{error:#}")),
    };
    let Some(record) = lookup_cell(cell_id) else {
        return unknown_cell_result(cell_id);
    };
    match wait_for_cell(&record, yield_time).await {
        Some((outcome, apply_effects)) => {
            consume_cell_outcome(
                outcome,
                apply_effects,
                permission_mode,
                interaction,
                session_allowed_tools,
                goal,
                todos,
                persist_goal,
                persist_todos,
                emit_event,
                codemode_store,
                persist_codemode_store,
            )
            .await
        }
        None => running_cell_result(&record),
    }
}

/// Cancel a background CodeMode cell and return its partial output.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_terminate(
    input: &Value,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let Some(cell_id) = input.get("cell_id").and_then(Value::as_str) else {
        return error_result("codemode_terminate requires a string field `cell_id`");
    };
    let Some(record) = lookup_cell(cell_id) else {
        return unknown_cell_result(cell_id);
    };
    if let Some((outcome, apply_effects)) = claim_cell_outcome(&record) {
        return consume_cell_outcome(
            outcome,
            apply_effects,
            permission_mode,
            interaction,
            session_allowed_tools,
            goal,
            todos,
            persist_goal,
            persist_todos,
            emit_event,
            codemode_store,
            persist_codemode_store,
        )
        .await;
    }
    record.cancellation.cancel();
    record.abort.abort();
    remove_cell(&record.id);
    terminated_cell_result(&record)
}

struct CellJob {
    call_id: String,
    parsed: ParsedSource,
    manifest: Vec<ToolManifestEntry>,
    available: HashSet<String>,
    root: std::path::PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permissions: SessionPermissions,
    interaction: Option<InteractionClient>,
    session_allowed_tools: HashSet<String>,
    mcp: McpClientManager,
    goal: GoalState,
    todos: TodoState,
    codemode_store_json: String,
    subagent_config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    cancellation: CancellationToken,
    model_image_resize: Option<crate::ModelImageResizeOptions>,
    started_at: StdInstant,
    deadline: Option<TokioInstant>,
}

impl CellJob {
    fn into_outcome(
        self,
        result: ToolResult,
        store_writes: StoreWrites,
        events: Vec<AgentEvent>,
    ) -> CellOutcome {
        CellOutcome {
            result,
            store_writes,
            goal: self.goal,
            todos: self.todos,
            session_allowed_tools: self.session_allowed_tools,
            permissions: self.permissions,
            cancellation: self.cancellation,
            events,
        }
    }
}

trait CellEventSink {
    fn emit(&mut self, event: AgentEvent) -> Result<()>;
    fn into_events(self) -> Vec<AgentEvent>;
}

#[derive(Default)]
struct BufferedCellEvents {
    events: Vec<AgentEvent>,
}

impl CellEventSink for BufferedCellEvents {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        self.events.push(event);
        Ok(())
    }

    fn into_events(self) -> Vec<AgentEvent> {
        self.events
    }
}

struct LiveCellEvents<'a, F: FnMut(AgentEvent) -> Result<()>> {
    sink: &'a mut F,
}

impl<F: FnMut(AgentEvent) -> Result<()>> CellEventSink for LiveCellEvents<'_, F> {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        (self.sink)(event)
    }

    fn into_events(self) -> Vec<AgentEvent> {
        Vec::new()
    }
}

fn start_cell(job: CellJob) -> Arc<CellRecord> {
    let started_at = job.started_at;
    let cancellation = job.cancellation.clone();
    let shared = Arc::new(Mutex::new(CellShared::default()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let task_shared = Arc::clone(&shared);
    let task_notify = Arc::clone(&notify);
    let handle = tokio::spawn(async move {
        let outcome = run_cell(job, Arc::clone(&task_shared), BufferedCellEvents::default()).await;
        let mut state = task_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.outcome = Some(Arc::new(outcome));
        drop(state);
        task_notify.notify_one();
    });
    register_cell(
        cancellation,
        handle.abort_handle(),
        shared,
        notify,
        started_at,
    )
}

fn parse_yield_time(
    input: &Value,
    field: &str,
    default: Option<Duration>,
) -> Result<Option<Duration>> {
    let Some(value) = input.get(field) else {
        return Ok(default);
    };
    let milliseconds = value.as_u64().with_context(|| {
        format!("codemode field `{field}` must be an integer from 0 to {MAX_YIELD_MS}")
    })?;
    if milliseconds > MAX_YIELD_MS {
        bail!("codemode field `{field}` must be an integer from 0 to {MAX_YIELD_MS}");
    }
    Ok(Some(Duration::from_millis(milliseconds)))
}

fn unknown_cell_result(cell_id: &str) -> ToolResult {
    error_result(format!(
        "tool error: unknown or expired CodeMode cell {cell_id:?}; it may have finished and been pruned, or it was terminated"
    ))
}

fn running_cell_result(record: &CellRecord) -> ToolResult {
    let output = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .partial_output
        .clone();
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    let mut output = output;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    ToolResult {
        content: format!(
            "Script running\nCell ID: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}The script is still running. Use codemode_wait with cell_id \"{id}\" to wait, or codemode_terminate to stop it.\n"
        ),
        is_error: false,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({
            "status": "running",
            "cell_id": id,
            "calls": [],
        })),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn terminated_cell_result(record: &CellRecord) -> ToolResult {
    let output = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .partial_output
        .clone();
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    let mut output = output;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    ToolResult {
        content: format!(
            "Script terminated\nCell ID: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({
            "status": "terminated",
            "cell_id": id,
            "calls": [],
        })),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn consume_cell_outcome(
    outcome: CellOutcome,
    apply_effects: bool,
    _permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let CellOutcome {
        result,
        store_writes,
        goal: next_goal,
        todos: next_todos,
        session_allowed_tools: grants,
        permissions,
        cancellation,
        events,
    } = outcome;
    if !apply_effects {
        return result;
    }

    for event in events {
        if let Err(error) = emit_event(event) {
            return error_result(format!("could not emit CodeMode output: {error:#}"));
        }
    }
    session_allowed_tools.extend(grants);

    let mut persisted_state_changed = false;
    if next_goal != *goal {
        if let Err(error) = persist_goal(&next_goal) {
            return error_result(format!(
                "tool error: could not persist goal state: {error:#}"
            ));
        }
        *goal = next_goal;
        persisted_state_changed = true;
    }
    if next_todos != *todos {
        if let Err(error) = persist_todos(&next_todos) {
            return error_result(format!(
                "tool error: could not persist TODO state: {error:#}"
            ));
        }
        *todos = next_todos;
        persisted_state_changed = true;
    }
    if persisted_state_changed
        && let Err(error) = emit_event(AgentEvent::GoalTodoStateChanged {
            goal: goal.clone(),
            todos: todos.clone(),
        })
    {
        return error_result(format!("could not emit goal/TODO state change: {error:#}"));
    }

    if !store_writes.is_empty() {
        let mut updated_store = codemode_store.clone();
        apply_store_writes(&mut updated_store, &store_writes);
        if let Err(error) = validate_store(&updated_store) {
            return error_result(format!("codemode store update was rejected: {error:#}"));
        }
        if let Err(error) = authorize_store_writes(
            &store_writes,
            &permissions,
            interaction,
            session_allowed_tools,
            &cancellation,
        )
        .await
        {
            return error_result(format!(
                "codemode store update was not authorized: {error:#}"
            ));
        }
        if let Err(error) = persist_codemode_store(&store_writes) {
            return error_result(format!("could not persist CodeMode store: {error:#}"));
        }
        *codemode_store = updated_store;
    }

    result
}

async fn run_cell<S: CellEventSink>(
    mut job: CellJob,
    shared: Arc<Mutex<CellShared>>,
    mut sink: S,
) -> CellOutcome {
    let started_at = job.started_at;
    let deadline = job.deadline;
    let worker = match acquire_worker_slot(deadline, &job.cancellation).await {
        Ok(worker) => worker,
        Err(WorkerAdmissionError::Aborted) => {
            return job.into_outcome(
                worker_admission_result(started_at, "Script aborted: Execution aborted".to_owned()),
                StoreWrites::default(),
                sink.into_events(),
            );
        }
        Err(WorkerAdmissionError::TimedOut) => {
            let message = match job.parsed.timeout {
                Some(timeout) if timeout <= CODEMODE_WORKER_WAIT => format!(
                    "Script timed out: Execution timed out after {} ms while waiting for a free codemode worker",
                    timeout.as_millis()
                ),
                _ => format!(
                    "No codemode worker became free within {} seconds. All {} workers, shared by every session in this process, are held by other scripts. Retry after they finish.",
                    CODEMODE_WORKER_WAIT.as_secs(),
                    max_codemode_workers()
                ),
            };
            return job.into_outcome(
                worker_admission_result(started_at, message),
                StoreWrites::default(),
                sink.into_events(),
            );
        }
    };

    let (sender, mut receiver) = mpsc::channel::<NestedToolCall>(MAX_TOOL_QUEUE);
    let (model_sender, mut model_receiver) = mpsc::channel::<ModelCall>(MAX_TOOL_QUEUE);
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel::<String>();
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let call_ids = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicBool::new(false));
    let last_activity = Arc::new(AtomicU64::new(0));
    let activity_epoch = StdInstant::now();
    let runtime_stopped = Arc::new(AtomicBool::new(false));
    let (stop_sender, stop_receiver) = oneshot::channel();
    let started_for_worker = Arc::clone(&started);
    let last_activity_for_worker = Arc::clone(&last_activity);
    let pending_calls_for_worker = Arc::clone(&pending_calls);
    let call_ids_for_worker = Arc::clone(&call_ids);
    let runtime_stopped_for_worker = Arc::clone(&runtime_stopped);
    let worker_cancellation = job.cancellation.clone();
    let code = job.parsed.code.clone();
    let manifest = std::mem::take(&mut job.manifest);
    let codemode_store_json = job.codemode_store_json.clone();
    let script = tokio::spawn(async move {
        let _worker = worker;
        run_script(
            code,
            manifest,
            codemode_store_json,
            sender,
            model_sender,
            output_sender,
            pending_calls_for_worker,
            call_ids_for_worker,
            started_for_worker,
            last_activity_for_worker,
            activity_epoch,
            worker_cancellation,
            deadline,
            runtime_stopped_for_worker,
            stop_receiver,
        )
        .await
    });
    tokio::pin!(script);
    let mut stop_sender = Some(stop_sender);
    let mut output_events = ToolOutputEventEmitter::new(&job.call_id);
    let mut output_receiver_open = true;
    let mut streamed_output = String::new();
    let mut calls: Vec<CodeModeNestedCall> = Vec::new();
    let mcp_snapshot = Arc::new(job.mcp.clone());
    let (nested_event_sender, mut nested_event_receiver) = mpsc::unbounded_channel::<AgentEvent>();
    let mut nested_event_receiver_open = true;
    let mut running: FuturesUnordered<NestedCallFuture<'_>> = FuturesUnordered::new();
    let mut subagent_running: FuturesUnordered<SubagentCallFuture<'_>> = FuturesUnordered::new();
    let model_runtime = Arc::new(CodeModeModelRuntime::new(
        &job.cancellation,
        &job.subagent_config,
    ));
    let mut model_running: FuturesUnordered<ModelCallFuture<'_>> = FuturesUnordered::new();
    let mut model_call_count = 0usize;
    let mut model_usage: Option<ProviderUsage> = None;

    let response = loop {
        tokio::select! {
            biased;
            output = output_receiver.recv(), if output_receiver_open => {
                match output {
                    Some(output) => {
                        streamed_output.push_str(&output);
                        shared
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .partial_output
                            .push_str(&output);
                        if let Err(error) =
                            output_events.push(&output, &mut |event| sink.emit(event))
                        {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => output_receiver_open = false,
                }
            }
            result = &mut script => {
                break match result {
                    Ok(result) => result,
                    Err(error) => Err(ScriptFailure::Sandbox(format!(
                        "isolated script task failed: {error}"
                    ))),
                };
            }
            event = nested_event_receiver.recv(), if nested_event_receiver_open => {
                match event {
                    Some(event) => {
                        if let Err(error) = sink.emit(event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => nested_event_receiver_open = false,
                }
            }
            completed = running.next(), if !running.is_empty() => {
                if let Some((record_index, reply_sender, result, nested_started_at)) = completed {
                    let reply = finish_nested_result(
                        &mut calls[record_index],
                        result,
                        nested_started_at,
                        job.cancellation.is_cancelled(),
                    );
                    let _ = reply_sender.send(reply);
                }
            }
            subagent_completed = subagent_running.next(), if !subagent_running.is_empty() => {
                if let Some((
                    record_index,
                    reply_sender,
                    result,
                    nested_started_at,
                    grants,
                )) = subagent_completed
                {
                    let reply = finish_nested_result(
                        &mut calls[record_index],
                        result,
                        nested_started_at,
                        job.cancellation.is_cancelled(),
                    );
                    for grant in grants {
                        job.session_allowed_tools.insert(grant);
                    }
                    let _ = reply_sender.send(reply);
                }
            }
            model = model_receiver.recv() => {
                let Some(model) = model else {
                    break Err(ScriptFailure::Sandbox(
                        "model bridge stopped before the script completed".to_owned(),
                    ));
                };
                let record_index = if matches!(model.operation.as_str(), "classify" | "generateImages") {
                    let name = format!("models.{}", model.operation);
                    let started_at = StdInstant::now();
                    let index = calls.len();
                    calls.push(CodeModeNestedCall {
                        id: format!("{}/{name}/{model_call_count}", job.call_id),
                        name,
                        args: model_args_preview(&model.arguments),
                        status: "running".to_owned(),
                        duration_ms: None,
                        error: None,
                        cost: None,
                        started_at,
                    });
                    model_call_count += 1;
                    if let Err(error) = authorize_model_call(
                        &model.operation,
                        &model.arguments,
                        &job.permissions,
                        job.interaction.as_ref(),
                        &mut job.session_allowed_tools,
                        &job.cancellation,
                    )
                    .await
                    {
                        let result = ToolResult::text(
                            format!("model permission error: {error:#}"),
                            true,
                        );
                        let reply = finish_nested_result(
                            &mut calls[index],
                            result,
                            started_at,
                            job.cancellation.is_cancelled(),
                        );
                        let _ = model.reply.send(reply);
                        continue;
                    }
                    Some(index)
                } else {
                    None
                };
                let runtime = Arc::clone(&model_runtime);
                model_running.push(Box::pin(async move {
                    let outcome = runtime
                        .handle(&model.operation, &model.arguments)
                        .await
                        .unwrap_or_else(ModelCallOutcome::error);
                    (record_index, model.reply, outcome)
                }));
            }
            model_completed = model_running.next(), if !model_running.is_empty() => {
                if let Some((record_index, reply_sender, outcome)) = model_completed {
                    if let Some(index) = record_index {
                        let record = &mut calls[index];
                        record.duration_ms = Some(
                            record
                                .started_at
                                .elapsed()
                                .as_millis()
                                .min(u128::from(u64::MAX)) as u64,
                        );
                        record.status = outcome.status.to_owned();
                        record.error = outcome.error.map(|error| truncate_chars(&error, 500));
                        record.cost = outcome.cost;
                    }
                    if let Some(usage) = outcome.usage {
                        model_usage = Some(merge_provider_usage(model_usage, usage));
                    }
                    let _ = reply_sender.send(outcome.reply);
                }
            }
            nested = receiver.recv() => {
                let Some(nested) = nested else {
                    break Err(ScriptFailure::Sandbox(
                        "JavaScript runtime stopped before the script completed".to_owned(),
                    ));
                };
                if !job.available.contains(&nested.name) {
                    let _ = nested.reply.send(BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(format!(
                            "tool {:?} is not available inside codemode",
                            nested.name
                        )),
                    });
                    continue;
                }

                let record_index = calls.len();
                let nested_started_at = StdInstant::now();
                calls.push(CodeModeNestedCall {
                    id: nested.id.clone(),
                    name: nested.name.clone(),
                    args: preview_json(&nested.input),
                    status: "running".to_owned(),
                    duration_ms: None,
                    error: None,
                    cost: None,
                    started_at: nested_started_at,
                });
                let nested_call = ToolCall {
                    id: nested.id,
                    name: nested.name,
                    input: nested.input,
                    arguments_error: None,
                };

                if tools::is_stateless_tool(&nested_call.name)
                    || nested_call.name == "subagent"
                {
                    let authorized = tokio::select! {
                        biased;
                        _ = job.cancellation.cancelled() => {
                            calls[record_index].status = "cancelled".to_owned();
                            calls[record_index].duration_ms = Some(
                                nested_started_at
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX)) as u64,
                            );
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Aborted);
                        }
                        _ = until_deadline(deadline) => {
                            calls[record_index].status = "cancelled".to_owned();
                            calls[record_index].duration_ms = Some(
                                nested_started_at
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX)) as u64,
                            );
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Timeout);
                        }
                        result = tools::authorize(
                            &nested_call,
                            &mut job.permissions,
                            job.interaction.as_ref(),
                            &mut job.session_allowed_tools,
                            &job.cancellation,
                        ) => result,
                    };
                    let authorized = match authorized {
                        Ok(authorized) => authorized,
                        Err(error) => {
                            let result = ToolResult::text(
                                format!("tool permission error: {error:#}"),
                                true,
                            );
                            let reply = finish_nested_result(
                                &mut calls[record_index],
                                result,
                                nested_started_at,
                                job.cancellation.is_cancelled(),
                            );
                            let _ = nested.reply.send(reply);
                            continue;
                        }
                    };
                    if nested_call.name == "subagent" {
                        drop(authorized);
                        let reply_sender = nested.reply;
                        let call = nested_call;
                        let root = job.root.clone();
                        let workspace = job.workspace.clone();
                        let command_executor = Arc::clone(&job.command_executor);
                        let interaction = job.interaction.clone();
                        let allowed_snapshot = job.session_allowed_tools.clone();
                        let config = job.subagent_config.clone();
                        let background = job.background_subagents.clone();
                        let cancellation = job.cancellation.clone();
                        let subagent_permission_mode =
                            crate::tools::permission_mode_for_policy(job.permissions.policy);
                        subagent_running.push(Box::pin(async move {
                            let (result, grants) = tools::execute_subagent_nested(
                                call,
                                root,
                                workspace,
                                command_executor,
                                subagent_permission_mode,
                                interaction,
                                allowed_snapshot,
                                config,
                                background,
                                cancellation,
                            )
                            .await;
                            (record_index, reply_sender, result, nested_started_at, grants)
                        }));
                        continue;
                    }
                    let event_sender = nested_event_sender.clone();
                    let mcp_snapshot = Arc::clone(&mcp_snapshot);
                    let reply_sender = nested.reply;
                    let root = job.root.clone();
                    let workspace = job.workspace.clone();
                    let command_executor = Arc::clone(&job.command_executor);
                    let interaction = job.interaction.clone();
                    let cancellation = job.cancellation.clone();
                    let model_image_resize = job.model_image_resize.clone();
                    running.push(Box::pin(async move {
                        let mut nested_emit_event = |event| {
                            event_sender.send(event).map_err(|_| {
                                anyhow::anyhow!("CodeMode event receiver closed")
                            })
                        };
                        let result = tools::execute_parallel_tool(
                            authorized,
                            &root,
                            &workspace,
                            &command_executor,
                            interaction.as_ref(),
                            mcp_snapshot.as_ref(),
                            &cancellation,
                            model_image_resize.as_ref(),
                            &mut nested_emit_event,
                        )
                        .await;
                        (record_index, reply_sender, result, nested_started_at)
                    }));
                    continue;
                }

                let result = match nested_call.name.as_str() {
                    "goal" => match job.goal.execute(&nested_call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    "todo" => match job.todos.execute(&nested_call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    name => error_result(format!("tool error: unknown tool: {name}")),
                };
                let reply = finish_nested_result(
                    &mut calls[record_index],
                    result,
                    nested_started_at,
                    job.cancellation.is_cancelled(),
                );
                let _ = nested.reply.send(reply);
            }
            _ = job.cancellation.cancelled() => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Aborted);
            }
            _ = until_deadline(deadline) => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Timeout);
            }
            _ = sleep(STALLED_CHECK_INTERVAL), if pending_calls.load(Ordering::Acquire) == 0 => {
                if started.load(Ordering::Acquire) {
                    let idle = activity_epoch
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64;
                    let last = last_activity.load(Ordering::Acquire);
                    if idle.saturating_sub(last) >= STALLED_IDLE_GRACE.as_millis() as u64 {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Script(
                            "The script is waiting on a promise that can never settle: no tool call is pending, and timers do not exist here.".to_owned(),
                        ));
                    }
                }
            }
        }
    };

    for call in &mut calls {
        if call.status == "running" {
            call.status = "cancelled".to_owned();
            call.duration_ms = Some(
                call.started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
        }
    }

    let wall_time = started_at.elapsed().as_secs_f64();
    let mut succeeded = false;
    let mut output_items = Vec::new();
    let mut store_writes = StoreWrites::default();
    let error;

    match response {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(response) => {
                succeeded = response.get("ok").and_then(Value::as_bool) == Some(true);
                output_items = match response_output_items(&response) {
                    Ok(items) => items,
                    Err(message) => {
                        return job.into_outcome(
                            error_result(message),
                            StoreWrites::default(),
                            sink.into_events(),
                        );
                    }
                };
                error = response
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if succeeded && let Some(value) = response.get("value") {
                    let rendered = match value {
                        Value::String(text) => text.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    };
                    output_items.push(CodeModeOutputItem::Text {
                        text: rendered.clone(),
                        console: false,
                    });
                    if let Err(error) =
                        output_events.push(&format!("{rendered}\n"), &mut |event| sink.emit(event))
                    {
                        return job.into_outcome(
                            error_result(format!("could not emit CodeMode output: {error:#}")),
                            StoreWrites::default(),
                            sink.into_events(),
                        );
                    }
                }
                if succeeded && let Some(raw_writes) = response.get("storeWrites") {
                    let writes = match serde_json::from_value::<StoreWrites>(raw_writes.clone()) {
                        Ok(writes) => writes,
                        Err(error) => {
                            return job.into_outcome(
                                error_result(format!(
                                    "codemode returned invalid store updates: {error}"
                                )),
                                StoreWrites::default(),
                                sink.into_events(),
                            );
                        }
                    };
                    if !writes.is_empty() {
                        store_writes = writes;
                    }
                }
            }
            Err(error) => {
                return job.into_outcome(
                    error_result(format!(
                        "codemode returned an invalid runtime result: {error}"
                    )),
                    StoreWrites::default(),
                    sink.into_events(),
                );
            }
        },
        Err(ScriptFailure::Script(message)) => {
            error = Some(message);
        }
        Err(ScriptFailure::Timeout) => {
            error = Some(match job.parsed.timeout {
                Some(timeout) => format!(
                    "Script timed out: Execution timed out after {} ms",
                    timeout.as_millis()
                ),
                None => "Script timed out: Execution timed out".to_owned(),
            });
        }
        Err(ScriptFailure::Aborted) => {
            error = Some("Script aborted: Execution aborted".to_owned());
        }
        Err(ScriptFailure::Sandbox(message)) => {
            error = Some(format!("Script sandbox failed: {message}"));
        }
    }

    if !succeeded && output_items.is_empty() && !streamed_output.is_empty() {
        output_items.push(CodeModeOutputItem::Text {
            text: streamed_output,
            console: false,
        });
    }

    if let Err(error) = output_events.finish(&mut |event| sink.emit(event)) {
        return job.into_outcome(
            error_result(format!("could not emit CodeMode output: {error:#}")),
            StoreWrites::default(),
            sink.into_events(),
        );
    }

    let max_output_tokens = job.parsed.max_output_tokens;
    job.into_outcome(
        finish_codemode_result(
            succeeded,
            wall_time,
            output_items,
            error,
            model_usage,
            &calls,
            max_output_tokens,
        ),
        store_writes,
        sink.into_events(),
    )
}

fn finish_nested_result(
    record: &mut CodeModeNestedCall,
    result: ToolResult,
    started_at: StdInstant,
    cancelled: bool,
) -> BridgeReply {
    record.duration_ms = Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    record.status = if result.is_error {
        if cancelled {
            "cancelled".to_owned()
        } else {
            "error".to_owned()
        }
    } else {
        "ok".to_owned()
    };
    if result.is_error {
        let error = if result.content.is_empty() {
            format!("Tool {:?} failed", record.name)
        } else {
            result.content.clone()
        };
        record.error = Some(truncate_chars(&error, 500));
    }

    let image = result.content_blocks.iter().find_map(|block| match block {
        PiInputContent::Image(image) => Some(image.clone()),
        PiInputContent::Text(_) => None,
    });
    if let Some(value) = result.codemode_value {
        BridgeReply {
            ok: true,
            value: Some(value),
            error: None,
        }
    } else if let Some(resource_result) = result
        .details
        .as_ref()
        .and_then(|details| details.get("mcpResourceResult"))
    {
        BridgeReply {
            ok: true,
            value: Some(resource_result.clone()),
            error: None,
        }
    } else if result.is_error {
        BridgeReply {
            ok: false,
            value: None,
            error: Some(result.content),
        }
    } else if let Some(image) = image {
        BridgeReply {
            ok: true,
            value: Some(serde_json::json!({
                "type": "image",
                "data": image.data,
                "mimeType": image.mime_type,
                "note": result.content,
            })),
            error: None,
        }
    } else {
        BridgeReply {
            ok: true,
            value: Some(Value::String(result.content)),
            error: None,
        }
    }
}

fn worker_admission_result(started_at: StdInstant, error: String) -> ToolResult {
    let wall_time = started_at.elapsed().as_secs_f64();
    ToolResult {
        content: format!(
            "Script failed\nWall time {wall_time:.1} seconds\nOutput:\nScript error:\n{error}\n\nThe script did not start.\n"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({"calls": []})),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn response_output_items(response: &Value) -> std::result::Result<Vec<CodeModeOutputItem>, String> {
    if let Some(items) = response.get("outputItems").and_then(Value::as_array) {
        let mut output = Vec::with_capacity(items.len());
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = item.get("text").and_then(Value::as_str).ok_or_else(|| {
                        "codemode returned a text output item without text".to_owned()
                    })?;
                    let console = item
                        .get("console")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    output.push(CodeModeOutputItem::Text {
                        text: text.to_owned(),
                        console,
                    });
                }
                Some("image") => {
                    let image = serde_json::from_value::<PiImageContent>(item.clone()).map_err(
                        |error| format!("codemode returned an invalid image block: {error}"),
                    )?;
                    output.push(CodeModeOutputItem::Image(image));
                }
                _ => return Err("codemode returned an unknown output item".to_owned()),
            }
        }
        return Ok(output);
    }

    let mut output = Vec::new();
    for text in response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        output.push(CodeModeOutputItem::Text {
            text: text.to_owned(),
            console: false,
        });
    }
    for text in response
        .get("consoleOutput")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        output.push(CodeModeOutputItem::Text {
            text: text.to_owned(),
            console: true,
        });
    }
    for image in response
        .get("imageOutput")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let image = serde_json::from_value::<PiImageContent>(image.clone())
            .map_err(|error| format!("codemode returned an invalid image block: {error}"))?;
        output.push(CodeModeOutputItem::Image(image));
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn finish_codemode_result(
    succeeded: bool,
    wall_time_seconds: f64,
    output_items: Vec<CodeModeOutputItem>,
    error: Option<String>,
    usage: Option<ProviderUsage>,
    calls: &[CodeModeNestedCall],
    max_output_tokens: usize,
) -> ToolResult {
    let header = format!(
        "{}\nWall time {wall_time_seconds:.1} seconds\nOutput:\n",
        if succeeded {
            "Script completed"
        } else {
            "Script failed"
        }
    );
    let text_count = output_items
        .iter()
        .filter(|item| matches!(item, CodeModeOutputItem::Text { console: false, .. }))
        .count();
    let mut body = String::new();
    let mut ordered_items = Vec::new();
    let mut image_blocks = Vec::new();
    let mut console_lines = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    let mut text_index = 0usize;

    for item in output_items {
        match item {
            CodeModeOutputItem::Text {
                text,
                console: false,
            } => {
                text_index += 1;
                let prefix = if text_count > 1 {
                    format!("==> text {text_index}/{text_count} <==\n")
                } else {
                    String::new()
                };
                body.push_str(&prefix);
                push_body_line(&mut body, &text);
                ordered_items.push(PiInputContent::Text(PiTextContent {
                    text: format!("{prefix}{text}"),
                    text_signature: None,
                }));
            }
            CodeModeOutputItem::Text {
                text,
                console: true,
            } => {
                console_lines.push(text);
            }
            CodeModeOutputItem::Image(image) => {
                let label = if let Some(label) = labels.get(&image.data) {
                    label.clone()
                } else {
                    let label = save_image_label(&image);
                    labels.insert(image.data.clone(), label.clone());
                    label
                };
                image_blocks.push(PiInputContent::Text(PiTextContent {
                    text: label.clone(),
                    text_signature: None,
                }));
                image_blocks.push(PiInputContent::Image(image.clone()));
                ordered_items.push(PiInputContent::Text(PiTextContent {
                    text: label,
                    text_signature: None,
                }));
                ordered_items.push(PiInputContent::Image(image));
            }
        }
    }

    if !console_lines.is_empty() {
        let mut console_text = String::from("<console_output>\n");
        push_body_line(&mut body, "<console_output>");
        for line in &console_lines {
            body.push_str(line);
            body.push('\n');
            console_text.push_str(line);
            console_text.push('\n');
        }
        push_body_line(&mut body, "</console_output>");
        console_text.push_str("</console_output>\n");
        ordered_items.push(PiInputContent::Text(PiTextContent {
            text: console_text,
            text_signature: None,
        }));
    }

    if let Some(error) = &error {
        push_body_line(&mut body, "Script error:");
        push_body_line(&mut body, error);
        body.push('\n');
        let summary = format_call_summary(calls);
        push_body_line(&mut body, &summary);
        let mut error_text = String::from("Script error:\n");
        error_text.push_str(error);
        error_text.push_str("\n\n");
        error_text.push_str(&summary);
        error_text.push('\n');
        ordered_items.push(PiInputContent::Text(PiTextContent {
            text: error_text,
            text_signature: None,
        }));
    }

    let (body, full_output_path, truncated) = truncate_codemode_output(body, max_output_tokens);
    let content = format!("{header}{body}");
    let ordered_content = if truncated {
        let mut ordered = Vec::with_capacity(image_blocks.len() + 2);
        ordered.push(PiInputContent::Text(PiTextContent {
            text: header,
            text_signature: None,
        }));
        ordered.push(PiInputContent::Text(PiTextContent {
            text: body,
            text_signature: None,
        }));
        ordered.extend(image_blocks);
        ordered
    } else {
        let mut ordered = Vec::with_capacity(ordered_items.len() + 1);
        ordered.push(PiInputContent::Text(PiTextContent {
            text: header,
            text_signature: None,
        }));
        ordered.extend(ordered_items);
        ordered
    };
    let mut details = serde_json::json!({"calls": calls});
    if let Some(path) = full_output_path {
        details["fullOutputPath"] = Value::String(path);
    }
    ToolResult {
        content,
        is_error: !succeeded,
        content_blocks: Vec::new(),
        details: Some(details),
        usage,
        ordered_content: Some(ordered_content),
        codemode_value: None,
    }
}

fn push_body_line(body: &mut String, line: &str) {
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(line);
    if !body.ends_with('\n') {
        body.push('\n');
    }
}

fn format_call_summary(calls: &[CodeModeNestedCall]) -> String {
    if calls.is_empty() {
        return "No tool calls were made.".to_owned();
    }
    format!(
        "Tool calls made before the failure (they are not undone): {}",
        calls
            .iter()
            .map(|call| format!("{} ({})", call.name, call.status))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn truncate_codemode_output(
    text: String,
    max_output_tokens: usize,
) -> (String, Option<String>, bool) {
    let budget = max_output_tokens.saturating_mul(CHARS_PER_TOKEN);
    let total = text.encode_utf16().count();
    if total <= budget {
        return (text, None, false);
    }
    let head_chars = budget / 2;
    let tail_chars = budget - head_chars;
    let removed = total.saturating_sub(head_chars + tail_chars);
    let head = slice_head(&text, head_chars);
    let tail = slice_tail(&text, tail_chars);
    let mut truncated = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{}…{} tokens truncated…{}",
        total.div_ceil(CHARS_PER_TOKEN),
        text.split('\n').count(),
        head,
        removed.div_ceil(CHARS_PER_TOKEN),
        tail
    );
    match write_codemode_output_file(&text) {
        Ok(path) => {
            truncated.push_str(&format!(
                "\n\n[Full output: {path} (read with offset/limit)]"
            ));
            (truncated, Some(path), true)
        }
        Err(error) => {
            truncated.push_str(&format!("\n\n[Could not save the full output: {error}]"));
            (truncated, None, true)
        }
    }
}

fn slice_head(text: &str, max_chars: usize) -> &str {
    for (count, (index, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            return &text[..index];
        }
    }
    text
}

fn slice_tail(text: &str, max_chars: usize) -> &str {
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let skip = total - max_chars;
    let index = text
        .char_indices()
        .nth(skip)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    &text[index..]
}

fn write_codemode_output_file(text: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-codemode-")
        .suffix(".txt")
        .tempfile()?;
    file.as_file_mut().write_all(text.as_bytes())?;
    let (file, path) = file.keep().map_err(|error| error.error)?;
    drop(file);
    Ok(path.to_string_lossy().into_owned())
}

fn save_image_label(image: &PiImageContent) -> String {
    let bytes = STANDARD.decode(&image.data);
    let size = bytes.as_ref().map_or(0, Vec::len);
    let kind = format!("{}, {}", image.mime_type, tools::format_size(size));
    let extension = match image.mime_type.as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => {
            return format!(
                "[Image ({kind}) could not be saved: no file extension for image type {}]",
                image.mime_type
            );
        }
    };
    match write_codemode_image_file(bytes.as_deref().unwrap_or_default(), extension) {
        Ok(path) => format!("[Image saved to {path} ({kind})]"),
        Err(error) => format!("[Image ({kind}) could not be saved: {error}]"),
    }
}

fn write_codemode_image_file(bytes: &[u8], extension: &str) -> std::io::Result<String> {
    let mut file = TempFileBuilder::new()
        .prefix("vanora-codemode-")
        .suffix(extension)
        .tempfile()?;
    file.as_file_mut().write_all(bytes)?;
    let (file, path) = file.keep().map_err(|error| error.error)?;
    drop(file);
    Ok(path.to_string_lossy().into_owned())
}

fn preview_json(value: &Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_default();
    truncate_chars(&rendered, 200)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

async fn until_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_script(
    code: String,
    manifest: Vec<ToolManifestEntry>,
    codemode_store_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    model_sender: mpsc::Sender<ModelCall>,
    output_sender: mpsc::UnboundedSender<String>,
    pending_calls: Arc<AtomicUsize>,
    call_ids: Arc<AtomicUsize>,
    started: Arc<AtomicBool>,
    last_activity: Arc<AtomicU64>,
    activity_epoch: StdInstant,
    cancellation: CancellationToken,
    deadline: Option<TokioInstant>,
    runtime_stopped: Arc<AtomicBool>,
    mut stop_receiver: oneshot::Receiver<()>,
) -> std::result::Result<String, ScriptFailure> {
    let runtime = AsyncRuntime::new()
        .map_err(|error| ScriptFailure::Sandbox(format!("create QuickJS runtime: {error}")))?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES).await;
    runtime.set_max_stack_size(MAX_STACK_BYTES).await;
    let last_activity_for_interrupt = Arc::clone(&last_activity);
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            last_activity_for_interrupt.store(
                activity_epoch
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
                Ordering::Release,
            );
            cancellation.is_cancelled()
                || runtime_stopped.load(Ordering::Acquire)
                || deadline.is_some_and(|deadline| TokioInstant::now() >= deadline)
        })))
        .await;
    let context = AsyncContext::full(&runtime).await.map_err(|error| {
        ScriptFailure::Sandbox(format!("create isolated QuickJS context: {error}"))
    })?;
    let discovery_tools = Arc::new(
        manifest
            .iter()
            .map(ToolSearchEntry::from)
            .collect::<Vec<_>>(),
    );
    let manifest_json = serde_json::to_string(&manifest).map_err(|error| {
        ScriptFailure::Sandbox(format!("serialize built-in tool list: {error}"))
    })?;
    let store_json_literal = serde_json::to_string(&codemode_store_json).map_err(|error| {
        ScriptFailure::Sandbox(format!("serialize CodeMode store for JavaScript: {error}"))
    })?;
    let code_literal = serde_json::to_string(&code)
        .map_err(|error| ScriptFailure::Sandbox(format!("serialize CodeMode source: {error}")))?;
    let source = runtime_source(&manifest_json, &store_json_literal, &code_literal);

    context
        .async_with(async move |ctx| {
            let output_sender = output_sender.clone();
            let output_bridge = Function::new(ctx.clone(), move |output: String| {
                output_sender.send(output).is_ok()
            })
            .map_err(|error| ScriptFailure::Sandbox(format!("create output bridge: {error}")))?;
            let model_pending_calls = Arc::clone(&pending_calls);
            let bridge = Function::new(
                ctx.clone(),
                Async(move |name: String, arguments_json: String| {
                    invoke_tool(
                        name,
                        arguments_json,
                        sender.clone(),
                        Arc::clone(&pending_calls),
                        Arc::clone(&call_ids),
                    )
                }),
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create tool bridge: {error}")))?;
            let model_bridge = Function::new(
                ctx.clone(),
                Async(move |operation: String, arguments_json: String| {
                    invoke_model(
                        operation,
                        arguments_json,
                        model_sender.clone(),
                        Arc::clone(&model_pending_calls),
                    )
                }),
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create model bridge: {error}")))?;
            let started_bridge = Function::new(ctx.clone(), move || {
                started.store(true, Ordering::Release);
            })
            .map_err(|error| ScriptFailure::Sandbox(format!("create start bridge: {error}")))?;
            let discovery_tools = Arc::clone(&discovery_tools);
            let discovery = Function::new(
                ctx.clone(),
                move |operation: String, arguments_json: String| {
                    encode_discovery_response(
                        &operation,
                        &arguments_json,
                        discovery_tools.as_slice(),
                    )
                },
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create discovery bridge: {error}")))?;
            ctx.globals()
                .set("__vanoraCodeModeOutput", output_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install output bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeBridge", bridge)
                .map_err(|error| ScriptFailure::Sandbox(format!("install tool bridge: {error}")))?;
            ctx.globals()
                .set("__vanoraCodeModeDiscovery", discovery)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install discovery bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeModels", model_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install model bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeStarted", started_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install start bridge: {error}"))
                })?;
            let promise = ctx
                .eval_promise(source)
                .map_err(|error| ScriptFailure::Script(error.to_string()))?;
            let outer = tokio::select! {
                biased;
                result = promise.into_future::<rquickjs::Value>() => {
                    result
                        .catch(&ctx)
                        .map_err(|error| ScriptFailure::Script(error.throw(&ctx).to_string()))
                },
                _ = &mut stop_receiver => Err(ScriptFailure::Aborted),
            }?;
            // QuickJS's async eval wraps the completion value in
            // `{ value: ... }`, and the prelude is an async IIFE, so that
            // property is itself a promise.
            let wrapped = outer.as_object().and_then(|object| {
                object
                    .get::<_, Option<rquickjs::Value>>("value")
                    .ok()
                    .flatten()
            });
            let value = wrapped.unwrap_or(outer);
            if value.is_promise() {
                let promise = value.into_promise().ok_or_else(|| {
                    ScriptFailure::Sandbox("script result promise disappeared".to_owned())
                })?;
                let value = tokio::select! {
                    biased;
                    result = promise.into_future::<rquickjs::Value>() => {
                        result
                            .catch(&ctx)
                            .map_err(|error| ScriptFailure::Script(error.throw(&ctx).to_string()))
                    },
                    _ = &mut stop_receiver => Err(ScriptFailure::Aborted),
                }?;
                value
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            } else {
                value
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            }
        })
        .await
}

async fn invoke_tool(
    name: String,
    arguments_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    pending_calls: Arc<AtomicUsize>,
    call_ids: Arc<AtomicUsize>,
) -> rquickjs::Result<String> {
    let input = match serde_json::from_str::<Value>(&arguments_json) {
        Ok(Value::Object(input)) => Value::Object(input),
        Ok(_) => {
            return Ok(encode_bridge_reply(BridgeReply {
                ok: false,
                value: None,
                error: Some("nested tool arguments must be a JSON object".to_owned()),
            }));
        }
        Err(error) => {
            return Ok(encode_bridge_reply(BridgeReply {
                ok: false,
                value: None,
                error: Some(format!("nested tool arguments are not valid JSON: {error}")),
            }));
        }
    };

    let _pending = PendingCallGuard::new(pending_calls);
    let (reply, result) = oneshot::channel();
    let call_number = call_ids.fetch_add(1, Ordering::AcqRel) + 1;
    let nested = NestedToolCall {
        id: format!("codemode-{call_number}"),
        name,
        input,
        reply,
    };
    if sender.send(nested).await.is_err() {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some("nested tool dispatcher is no longer available".to_owned()),
        }));
    }
    let reply = result.await.unwrap_or_else(|_| BridgeReply {
        ok: false,
        value: None,
        error: Some("nested tool call was cancelled".to_owned()),
    });
    Ok(encode_bridge_reply(reply))
}

async fn invoke_model(
    operation: String,
    arguments_json: String,
    sender: mpsc::Sender<ModelCall>,
    pending_calls: Arc<AtomicUsize>,
) -> rquickjs::Result<String> {
    let arguments = serde_json::from_str::<Value>(&arguments_json).unwrap_or(Value::Null);
    let _pending = PendingCallGuard::new(pending_calls);
    let (reply, result) = oneshot::channel();
    let call = ModelCall {
        operation,
        arguments,
        reply,
    };
    if sender.send(call).await.is_err() {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some("model dispatcher is no longer available".to_owned()),
        }));
    }
    let reply = result.await.unwrap_or_else(|_| BridgeReply {
        ok: false,
        value: None,
        error: Some("model call was cancelled".to_owned()),
    });
    Ok(encode_bridge_reply(reply))
}

fn model_args_preview(arguments: &Value) -> String {
    let Some(model) = arguments.as_array().and_then(|arguments| arguments.first()) else {
        return String::new();
    };
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
    if provider.is_empty() && id.is_empty() {
        String::new()
    } else {
        format!("{provider}/{id}")
    }
}

fn encode_bridge_reply(reply: BridgeReply) -> String {
    serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode nested tool result"}"#.to_owned()
    })
}

fn stop_runtime(runtime_stopped: &AtomicBool, stop_sender: &mut Option<oneshot::Sender<()>>) {
    runtime_stopped.store(true, Ordering::Release);
    if let Some(sender) = stop_sender.take() {
        let _ = sender.send(());
    }
}

fn runtime_source(manifest_json: &str, store_json_literal: &str, code: &str) -> String {
    let max_store_value_chars = MAX_STORE_VALUE_CHARS.to_string();
    let max_store_total_chars = MAX_STORE_TOTAL_CHARS.to_string();
    let max_output_chars = MAX_OUTPUT_CHARS.to_string();
    let max_output_items = MAX_OUTPUT_ITEMS.to_string();
    render_prelude(
        PRELUDE_SOURCE,
        &[
            ("__VANORA_MANIFEST__", manifest_json),
            ("__VANORA_STORE__", store_json_literal),
            ("__VANORA_CODE__", code),
            ("__VANORA_MAX_STORE_VALUE_CHARS__", &max_store_value_chars),
            ("__VANORA_MAX_STORE_TOTAL_CHARS__", &max_store_total_chars),
            ("__VANORA_MAX_OUTPUT_CHARS__", &max_output_chars),
            ("__VANORA_MAX_OUTPUT_ITEMS__", &max_output_items),
        ],
    )
}

fn render_prelude(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    loop {
        let next = replacements
            .iter()
            .filter_map(|(key, value)| rest.find(key).map(|index| (index, *key, *value)))
            .min_by_key(|(index, _, _)| *index);
        let Some((index, key, value)) = next else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..index]);
        output.push_str(value);
        rest = &rest[index + key.len()..];
    }
    output
}

fn tool_output_schema(name: &str) -> Value {
    match name {
        // Bash resolves to one of two shapes: an exited command with an exit
        // code, or a running process session identified by `session_id`.
        "bash" => serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "output": {"type": "string"},
                        "truncated": {"type": "boolean"},
                        "full_output_path": {"type": "string"},
                        "exit_code": {"type": "number"},
                        "wall_time_seconds": {"type": "number"}
                    },
                    "required": ["output", "truncated", "exit_code", "wall_time_seconds"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "output": {"type": "string"},
                        "truncated": {"type": "boolean"},
                        "full_output_path": {"type": "string"},
                        "session_id": {"type": "string"},
                        "wall_time_seconds": {"type": "number"}
                    },
                    "required": ["output", "truncated", "session_id", "wall_time_seconds"],
                    "additionalProperties": false
                }
            ]
        }),
        "read" => serde_json::json!({
            "anyOf": [
                {"type": "string"},
                {
                    "type": "object",
                    "properties": {
                        "type": {"const": "image"},
                        "data": {"type": "string"},
                        "mimeType": {"type": "string"},
                        "note": {"type": "string"}
                    },
                    "required": ["type", "data", "mimeType", "note"]
                }
            ]
        }),
        "list_mcp_resources" | "list_mcp_resource_templates" => serde_json::json!({
            "type": "object",
            "properties": {
                "resources": {"type": "array", "items": {}},
                "resourceTemplates": {"type": "array", "items": {}},
                "nextCursor": {"type": "string"}
            }
        }),
        "read_mcp_resource" => serde_json::json!({
            "type": "object",
            "properties": {
                "server": {"type": "string"},
                "uri": {"type": "string"},
                "contents": {"type": "array", "items": {}}
            },
            "required": ["server", "uri", "contents"]
        }),
        name if name.starts_with("mcp__") => serde_json::json!({
            "type": "object",
            "properties": {
                "content": {"type": "array", "items": {}},
                "structuredContent": {},
                "isError": {"type": "boolean"}
            },
            "required": ["content"],
            "additionalProperties": true
        }),
        _ => serde_json::json!({"type": "string"}),
    }
}

const CODEMODE_DESCRIPTION_INTRO: &str = concat!(
    "Run JavaScript that calls other tools. Call this tool with a JSON object whose `code` field is a string containing the JavaScript source (not a code fence). The source runs as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers; scripts reach the outside world only through tools and `models`.\n",
    "- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object; check its fields. Calls still running when the script ends are cancelled.\n",
    "- Optional first line of `code`: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`\n",
    "- Optional `yield_time_ms`: return a running cell with a `cell_id` after that many milliseconds instead of waiting for completion. Use `codemode_wait` with the id to collect the final result, or `codemode_terminate` to cancel it.",
);

fn describe_codemode_globals() -> String {
    [
        "Globals:",
        "- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.",
        "- `store(key, value)` and `load(key)` keep JSON values across codemode calls.",
        "- `ALL_TOOLS`, `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, `await describeNamespace(name)`: find unlisted tools, such as MCP tools.",
        "- `models`: classifiers and image generation.",
    ]
    .join("\n")
}

pub(crate) fn create_description(
    listed: &[ToolSpec],
    mcp: Option<&McpClientManager>,
    inline_budget: Option<usize>,
) -> String {
    let mut sections = vec![
        CODEMODE_DESCRIPTION_INTRO.to_owned(),
        describe_codemode_globals(),
    ];
    if listed.is_empty() {
        return sections.join("\n\n");
    }

    let mut groups: BTreeMap<Option<String>, CatalogGroup> = BTreeMap::new();
    for tool in listed {
        let namespace = mcp_namespace(&tool.name).map(str::to_owned);
        let description = namespace
            .as_deref()
            .and_then(|namespace| mcp.and_then(|mcp| mcp.namespace_description(namespace)))
            .map(str::to_owned);
        let output_schema = tool_output_schema(&tool.name);
        let section = render_tool_section(
            &tool.name,
            &tool.description,
            &tool.input_schema,
            &output_schema,
        );
        let cost = section.chars().count().div_ceil(CHARS_PER_TOKEN);
        let group = groups
            .entry(namespace.clone())
            .or_insert_with(|| CatalogGroup {
                namespace,
                description: None,
                entries: Vec::new(),
            });
        if group.description.is_none() {
            group.description = description;
        }
        group.entries.push(CatalogEntry {
            name: tool.name.clone(),
            section,
            cost,
        });
    }
    let groups = groups.into_values().collect::<Vec<_>>();
    let shown = select_catalog(&groups, inline_budget.unwrap_or(DEFAULT_INLINE_BUDGET));
    let mut tool_sections = vec!["Nested tools:".to_owned()];
    for group in &groups {
        let visible = group
            .entries
            .iter()
            .filter(|entry| shown.contains(&entry.name))
            .collect::<Vec<_>>();
        if let Some(namespace) = &group.namespace {
            let listing = if visible.len() == group.entries.len() {
                ""
            } else if visible.is_empty() {
                " (tools not listed)"
            } else {
                " (some tools not listed)"
            };
            let description = group
                .description
                .as_deref()
                .map(|description| format!("\n{description}"))
                .unwrap_or_default();
            tool_sections.push(format!("## {namespace}{listing}{description}"));
        }
        for entry in visible {
            tool_sections.push(entry.section.clone());
        }
    }
    sections.push(tool_sections.join("\n\n"));
    sections.join("\n\n")
}

#[derive(Clone)]
struct CatalogEntry {
    name: String,
    section: String,
    cost: usize,
}

struct CatalogGroup {
    namespace: Option<String>,
    description: Option<String>,
    entries: Vec<CatalogEntry>,
}

fn select_catalog(groups: &[CatalogGroup], budget: usize) -> HashSet<String> {
    let mut queues = groups
        .iter()
        .map(|group| {
            let mut entries = group.entries.clone();
            entries.sort_by_key(|entry| entry.cost);
            entries.into_iter().collect::<VecDeque<_>>()
        })
        .collect::<Vec<_>>();
    let mut shown = HashSet::new();
    let mut remaining = budget;
    loop {
        let mut placed = false;
        for queue in &mut queues {
            let Some(next) = queue.front() else {
                continue;
            };
            if next.cost > remaining {
                queue.clear();
                continue;
            }
            remaining -= next.cost;
            if let Some(entry) = queue.pop_front() {
                shown.insert(entry.name);
                placed = true;
            }
        }
        if !placed {
            break;
        }
    }
    shown
}

/// Add the model-facing CodeMode description and the `Codemode:` call hints to
/// declared tools. `listed` is the set of tools the CodeMode description lists:
/// tools with `codemode` exposure, which are not declared directly.
pub(crate) fn apply_model_tool_descriptions(
    tool_specs: &mut Vec<ToolSpec>,
    listed: &[ToolSpec],
    mcp: &McpClientManager,
    mode: crate::CodeModeMode,
    inline_budget: Option<usize>,
) {
    if !tool_specs.iter().any(|tool| tool.name == "codemode") {
        return;
    }
    let description = create_description(listed, Some(mcp), inline_budget);
    for tool in tool_specs.iter_mut() {
        if tool.name == "codemode" {
            tool.description = description.clone();
        }
    }
    if mode == crate::CodeModeMode::Only {
        tool_specs.retain(|tool| matches!(tool.name.as_str(), "codemode" | "tool_search"));
        return;
    }
    for tool in tool_specs.iter_mut() {
        if tool.name == "codemode"
            || tool.name == "tool_search"
            || tool.description.contains("Codemode: `tools.")
        {
            continue;
        }
        let output = describe_output(&tool.name, &tool_output_schema(&tool.name));
        tool.description.push_str(&format!(
            "\n\nCodemode: `tools.{}(args)` resolves to {output}.",
            to_codemode_identifier(&tool.name)
        ));
    }
}

fn encode_discovery_response(
    operation: &str,
    arguments_json: &str,
    tools: &[ToolSearchEntry],
) -> String {
    let response = match discover(operation, arguments_json, tools) {
        Ok(Some(value)) => serde_json::json!({"ok": true, "value": value}),
        Ok(None) => serde_json::json!({"ok": true}),
        Err(error) => serde_json::json!({"ok": false, "error": error}),
    };
    serde_json::to_string(&response).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode discovery result"}"#.to_owned()
    })
}

fn discover(
    operation: &str,
    arguments_json: &str,
    tools: &[ToolSearchEntry],
) -> std::result::Result<Option<Value>, String> {
    let arguments: Value = serde_json::from_str(arguments_json)
        .map_err(|error| format!("tool discovery arguments are invalid JSON: {error}"))?;
    let arguments = arguments
        .as_array()
        .ok_or_else(|| "tool discovery arguments must be an array".to_owned())?;

    match operation {
        "searchTools" => {
            let query = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "searchTools() expects a query string".to_owned())?;
            let options = arguments
                .get(1)
                .filter(|value| !value.is_null())
                .and_then(Value::as_object);
            let limit = match options.and_then(|options| options.get("limit")) {
                None | Some(Value::Null) => 8,
                Some(value) => value
                    .as_u64()
                    .filter(|limit| *limit > 0)
                    .and_then(|limit| usize::try_from(limit).ok())
                    .ok_or_else(|| "searchTools() limit must be a positive integer".to_owned())?,
            };
            let namespace = match options.and_then(|options| options.get("namespace")) {
                None | Some(Value::Null) => None,
                Some(Value::String(namespace)) => Some(namespace.as_str()),
                Some(_) => {
                    return Err("searchTools() namespace must be a string".to_owned());
                }
            };
            let matches = rank_tools(query, namespace, limit, tools);
            let results = matches
                .into_iter()
                .map(|index| {
                    let tool = &tools[index];
                    serde_json::json!({
                        "name": tool.js_name,
                        "description": tool.sample,
                    })
                })
                .collect::<Vec<_>>();
            Ok(Some(Value::Array(results)))
        }
        "describeTool" => {
            let name = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "describeTool() expects a tool name".to_owned())?;
            Ok(tools
                .iter()
                .find(|tool| tool.name == name || tool.js_name == name)
                .map(|tool| Value::String(tool.sample.clone())))
        }
        "describeNamespace" => {
            let name = arguments
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| "describeNamespace() expects a namespace name".to_owned())?;
            let namespace = tools
                .iter()
                .filter_map(|tool| tool.namespace.as_deref())
                .find(|namespace| namespace_matches(namespace, name));
            let Some(namespace) = namespace else {
                return Ok(None);
            };
            let first = tools
                .iter()
                .find(|tool| tool.namespace.as_deref() == Some(namespace));
            let names = tools
                .iter()
                .filter(|tool| tool.namespace.as_deref() == Some(namespace))
                .map(|tool| tool.js_name.as_str())
                .collect::<Vec<_>>();
            let mut value = serde_json::Map::new();
            value.insert("name".to_owned(), Value::String(namespace.to_owned()));
            if let Some(description) = first
                .and_then(|tool| tool.namespace_description.as_deref())
                .filter(|description| !description.is_empty())
            {
                value.insert(
                    "description".to_owned(),
                    Value::String(description.to_owned()),
                );
            }
            if let Some(instructions) = first
                .and_then(|tool| tool.namespace_instructions.as_deref())
                .filter(|instructions| !instructions.is_empty())
            {
                value.insert(
                    "instructions".to_owned(),
                    Value::String(instructions.to_owned()),
                );
            }
            value.insert("tools".to_owned(), serde_json::json!(names));
            Ok(Some(Value::Object(value)))
        }
        _ => Err(format!("unknown tool discovery operation {operation:?}")),
    }
}

fn rank_tools(
    query: &str,
    namespace: Option<&str>,
    limit: usize,
    tools: &[ToolSearchEntry],
) -> Vec<usize> {
    let query_terms = tokenize_search_text(query)
        .into_iter()
        .collect::<BTreeSet<_>>();
    if query_terms.is_empty() || tools.is_empty() || limit == 0 {
        return Vec::new();
    }

    let indexed = tools
        .iter()
        .enumerate()
        .filter(|(_, tool)| {
            namespace.is_none_or(|query| {
                query.is_empty()
                    || tool
                        .namespace
                        .as_deref()
                        .is_some_and(|name| namespace_matches(name, query))
            })
        })
        .map(|(index, tool)| {
            let mut text_counts = HashMap::new();
            for term in tokenize_search_text(&tool.search_text) {
                *text_counts.entry(term).or_insert(0usize) += 1;
            }
            let local_name = tool.name.rsplit("__").next().unwrap_or(&tool.name);
            IndexedTool {
                entry_index: index,
                entry: tool,
                name_terms: tokenize_search_text(&tool.name).into_iter().collect(),
                local_name_terms: tokenize_search_text(local_name)
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                text_length: text_counts.values().copied().sum(),
                text_counts,
                namespace_terms: tokenize_search_text(&tool.namespace_text)
                    .into_iter()
                    .collect(),
            }
        })
        .collect::<Vec<_>>();
    if indexed.is_empty() {
        return Vec::new();
    }

    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    const NAME_WEIGHT: f64 = 3.0;
    const NAMESPACE_WEIGHT: f64 = 0.5;
    let average_length = indexed
        .iter()
        .map(|tool| tool.text_length as f64)
        .sum::<f64>()
        / indexed.len() as f64;
    let average_length = if average_length == 0.0 {
        1.0
    } else {
        average_length
    };
    let idf = query_terms
        .iter()
        .map(|term| {
            let frequency = indexed
                .iter()
                .filter(|tool| {
                    tool.name_terms.contains(term)
                        || tool.text_counts.contains_key(term)
                        || tool.namespace_terms.contains(term)
                })
                .count() as f64;
            (
                term.as_str(),
                (1.0 + (indexed.len() as f64 - frequency + 0.5) / (frequency + 0.5)).ln(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let full_name_bonus = idf.values().sum::<f64>();
    let normalized_query = normalize_search_name(query);
    let mut matches = Vec::new();

    for tool in &indexed {
        let norm = K1 * (1.0 - B + B * tool.text_length as f64 / average_length);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &query_terms {
            let count = tool.text_counts.get(term).copied().unwrap_or_default() as f64;
            let weight = (if tool.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            }) + (if tool.namespace_terms.contains(term) {
                NAMESPACE_WEIGHT
            } else {
                0.0
            }) + (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf.get(term.as_str()).copied().unwrap_or_default() * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !tool.local_name_terms.is_empty()
            && tool
                .local_name_terms
                .iter()
                .all(|term| query_terms.contains(term))
        {
            score += full_name_bonus;
        }
        let normalized_name = normalize_search_name(&tool.entry.name);
        let suffix = format!("__{normalized_query}");
        let exact =
            normalized_name == normalized_query || normalized_name.ends_with(suffix.as_str());
        matches.push(ScoredTool {
            index: tool.entry_index,
            exact,
            covered,
            score,
        });
    }

    matches.sort_by(|left, right| {
        right
            .exact
            .cmp(&left.exact)
            .then_with(|| right.covered.cmp(&left.covered))
            .then_with(|| right.score.total_cmp(&left.score))
    });
    matches
        .into_iter()
        .take(limit)
        .map(|matched| matched.index)
        .collect()
}

fn namespace_matches(namespace: &str, query: &str) -> bool {
    let query_identifier = to_codemode_identifier(query);
    let namespace_identifier = to_codemode_identifier(namespace);
    namespace == query
        || namespace_identifier == query_identifier
        || format!("mcp__{namespace}") == query
        || to_codemode_identifier(&format!("mcp__{namespace}")) == query_identifier
}

fn normalize_search_name(name: &str) -> String {
    name.trim()
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '$' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn mcp_namespace(name: &str) -> Option<&str> {
    name.strip_prefix("mcp__")?
        .split_once("__")
        .map(|(server, _)| server)
}

fn append_schema_search_text(
    schema: &Value,
    root: &Value,
    parts: &mut Vec<String>,
    seen_refs: &mut HashSet<String>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(reference) = object.get("$ref").and_then(Value::as_str)
        && seen_refs.insert(reference.to_owned())
        && let Some(target) = crate::codemode_declarations::resolve_schema_ref(reference, root)
    {
        append_schema_search_text(target, root, parts, seen_refs);
    }
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        parts.push(description.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            parts.push(name.clone());
            append_schema_search_text(property, root, parts, seen_refs);
        }
    }
    for key in ["items", "anyOf", "oneOf", "allOf"] {
        match object.get(key) {
            Some(Value::Array(items)) => {
                for item in items {
                    append_schema_search_text(item, root, parts, seen_refs);
                }
            }
            Some(item) if key == "items" => append_schema_search_text(item, root, parts, seen_refs),
            _ => {}
        }
    }
}

fn tokenize_search_text(text: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of",
        "on", "or", "that", "the", "this", "to", "with",
    ];
    let normalized = text.nfc().collect::<String>();
    let characters = normalized.chars().collect::<Vec<_>>();
    let mut words = Vec::new();
    let mut word = String::new();
    let flush = |word: &mut String, words: &mut Vec<String>| {
        if word.is_empty() {
            return;
        }
        let lowered = std::mem::take(word).to_lowercase();
        let terms = if lowered.is_ascii() {
            lowered
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            lowered
                .unicode_words()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        for term in terms {
            if STOP_WORDS.contains(&term.as_str()) {
                continue;
            }
            words.push(stem_search_term(&term));
        }
    };
    for (index, character) in characters.iter().copied().enumerate() {
        let previous = index.checked_sub(1).and_then(|index| characters.get(index));
        let next = characters.get(index + 1);
        let camel_boundary = character.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_numeric()
                    || (previous.is_uppercase() && next.is_some_and(|next| next.is_lowercase()))
            });
        if camel_boundary {
            flush(&mut word, &mut words);
        }
        if character.is_alphanumeric() || is_combining_mark(character) {
            word.push(character);
        } else {
            flush(&mut word, &mut words);
        }
    }
    flush(&mut word, &mut words);
    words
}

fn stem_search_term(term: &str) -> String {
    if !term
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return term.to_owned();
    }
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|suffix| term.ends_with(suffix))
    {
        return term[..term.len() - 2].to_owned();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_owned();
    }
    term.to_owned()
}

fn parse_source(source: &str) -> Result<ParsedSource> {
    if source.trim().is_empty() {
        bail!(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {{\"max_output_tokens\": 1000}}`."
        );
    }
    let lines = source.split('\n').collect::<Vec<_>>();
    if let Some(line) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_start().starts_with("// @options:"))
        .map(|(index, _)| index + 1)
    {
        bail!(
            "The // @options: line must be the first line of the input; found one on line {line}"
        );
    }

    let first_line = lines[0].trim_end_matches('\r').trim_start();
    let Some(directive) = first_line.strip_prefix("// @options:") else {
        return Ok(ParsedSource {
            code: source.to_owned(),
            timeout: None,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        });
    };
    let newline = source
        .find('\n')
        .context("The @options line must be followed by JavaScript source on subsequent lines")?;
    let code = &source[newline..];
    if code.trim().is_empty() {
        bail!("The @options line must be followed by JavaScript source on subsequent lines");
    }

    let directive = directive.trim();
    if directive.is_empty() {
        bail!(
            "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`"
        );
    }
    let options: Value = serde_json::from_str(directive).map_err(|error| {
        anyhow::anyhow!(
            "@options must be valid JSON with supported fields `max_output_tokens` and `timeout_ms`: {error}"
        )
    })?;
    let fields = options.as_object().context(
        "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`",
    )?;
    for name in fields.keys() {
        if !matches!(name.as_str(), "max_output_tokens" | "timeout_ms") {
            bail!("@options only supports `max_output_tokens` and `timeout_ms`; got `{name}`");
        }
    }
    let max_output_tokens = match fields.get("max_output_tokens") {
        None => DEFAULT_MAX_OUTPUT_TOKENS,
        Some(value) => {
            let value = value
                .as_u64()
                .filter(|value| *value <= 9_007_199_254_740_991)
                .context(
                    "@options field `max_output_tokens` must be a non-negative safe integer",
                )?;
            usize::try_from(value).unwrap_or(usize::MAX)
        }
    };
    let timeout = match fields.get("timeout_ms") {
        None => None,
        Some(value) => {
            let millis = value
                .as_u64()
                .filter(|millis| *millis > 0 && *millis <= MAX_TIMEOUT_MS)
                .context(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                ))?;
            Some(Duration::from_millis(millis))
        }
    };

    Ok(ParsedSource {
        code: code.to_owned(),
        timeout,
        max_output_tokens,
    })
}

fn error_result(content: impl Into<String>) -> ToolResult {
    ToolResult::text(content.into(), true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::time::{sleep, timeout};

    use crate::{
        interaction::{InteractionClient, InteractionEvent, InteractionResponse},
        tool_command::{LocalToolCommandExecutor, ToolCommandExecutor},
        tool_fs::ToolWorkspace,
    };

    use super::*;

    struct TestHost {
        _directory: tempfile::TempDir,
        root: std::path::PathBuf,
        workspace: ToolWorkspace,
        command_executor: Arc<dyn ToolCommandExecutor>,
        mcp: McpClientManager,
        subagent_config: SubagentConfig,
    }

    impl TestHost {
        fn new() -> Self {
            let directory = tempdir().expect("temporary workspace");
            let root = directory.path().to_path_buf();
            let workspace = ToolWorkspace::local(&root).expect("tool workspace");
            let command_executor: Arc<dyn ToolCommandExecutor> =
                Arc::new(LocalToolCommandExecutor::default());
            let mcp = McpClientManager::empty(root.clone());
            let subagent_config = SubagentConfig {
                provider: "anthropic".parse().expect("provider"),
                api: None,
                model: "test-model".to_owned(),
                api_key: String::new(),
                api_key_override: None,
                base_url_override: None,
                base_url: None,
                google_cloud_project: None,
                google_cloud_location: None,
                agent_user_dir: root.join("agent"),
                agent_project_dir: root.join("project"),
                request_options: ProviderRequestOptions::default(),
                provider_overrides: HashMap::new(),
                codemode_mode: crate::CodeModeMode::On,
                codemode_inline_budget: None,
                tool_execution_mode: crate::ToolExecutionMode::Sequential,
                system_prompt: String::new(),
            };
            Self {
                _directory: directory,
                root,
                workspace,
                command_executor,
                mcp,
                subagent_config,
            }
        }
    }

    #[derive(Default)]
    struct TestSession {
        goal: GoalState,
        todos: TodoState,
        allowed: HashSet<String>,
        store: CodeModeStore,
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_codemode(
        host: &mut TestHost,
        session: &mut TestSession,
        input: Value,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let mut permissions = crate::permissions::SessionPermissions::new(
            crate::legacy_permission_policy(permission_mode),
            crate::permissions::PermissionRules::empty(),
            false,
        );
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &crate::permissions::PlanState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute(
            "test-codemode",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            interaction,
            &mut session.allowed,
            &mut host.mcp,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut persist_plan,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
            &host.subagent_config,
            None,
            cancellation,
            None,
            None,
        )
        .await
    }

    async fn run_codemode_wait(
        session: &mut TestSession,
        cell_id: &str,
        yield_ms: u64,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
    ) -> ToolResult {
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute_wait(
            &json!({"cell_id": cell_id, "yield_time_ms": yield_ms}),
            permission_mode,
            interaction,
            &mut session.allowed,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
        )
        .await
    }

    async fn run_codemode_terminate(
        session: &mut TestSession,
        cell_id: &str,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
    ) -> ToolResult {
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute_terminate(
            &json!({"cell_id": cell_id}),
            permission_mode,
            interaction,
            &mut session.allowed,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
        )
        .await
    }

    fn result_cell_id(result: &ToolResult) -> String {
        result
            .details
            .as_ref()
            .and_then(|details| details.get("cell_id"))
            .and_then(Value::as_str)
            .expect("running result includes a cell id")
            .to_owned()
    }

    #[test]
    fn description_matches_the_json_input_schema() {
        let description = create_description(&[], None, None);
        assert!(description.contains("JSON object"), "{description}");
        assert!(description.contains("`code` field"), "{description}");
        assert!(!description.contains("raw JavaScript"), "{description}");
        assert!(
            !description.contains("not JSON"),
            "the description must not contradict the registered schema: {description}"
        );

        let codemode = crate::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "codemode")
            .expect("codemode is registered");
        assert_eq!(
            codemode.input_schema["required"],
            serde_json::json!(["code"])
        );
        assert_eq!(
            codemode.input_schema["properties"]["code"]["type"],
            serde_json::json!("string")
        );
    }

    #[test]
    fn bash_declaration_describes_exited_and_running_results() {
        let schema = tool_output_schema("bash");
        let variants = schema["oneOf"].as_array().expect("bash output is a union");
        assert_eq!(variants.len(), 2);
        assert!(
            variants.iter().any(|variant| {
                variant["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&json!("exit_code")))
            }),
            "the exited shape needs an exit code: {schema}"
        );
        assert!(
            variants.iter().any(|variant| {
                variant["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&json!("session_id")))
            }),
            "the running shape needs a session id: {schema}"
        );
        let declaration = crate::codemode_declarations::render_tool_signature(
            "bash",
            &json!({"type": "object", "properties": {}}),
            &schema,
        );
        assert!(declaration.contains("session_id"), "{declaration}");
        assert!(declaration.contains("exit_code"), "{declaration}");
        assert!(declaration.contains(" | "), "{declaration}");
    }

    #[test]
    fn worker_count_parsing_is_bounded() {
        assert_eq!(parse_codemode_workers("1"), Some(1));
        assert_eq!(parse_codemode_workers(" 7 "), Some(7));
        assert_eq!(parse_codemode_workers("16"), Some(16));
        assert_eq!(parse_codemode_workers("0"), Some(1));
        assert_eq!(parse_codemode_workers("99"), Some(16));
        assert_eq!(parse_codemode_workers("nope"), None);
    }

    #[tokio::test]
    async fn bare_codemode_waits_for_completion() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": r#"return "hello";"#}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(
            result.content.starts_with("Script completed"),
            "{}",
            result.content
        );
        assert!(result.content.contains("hello"), "{}", result.content);
        assert!(!result.content.contains("Script running"));
    }

    #[tokio::test]
    async fn start_finishes_within_the_yield_window() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": "return 7;", "yield_time_ms": 5000}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(
            result.content.starts_with("Script completed"),
            "{}",
            result.content
        );
        assert!(!result.content.contains("Script running"));
    }

    #[tokio::test]
    async fn start_yields_then_wait_completes() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let (interaction, mut receiver) = InteractionClient::channel();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"text("before"); await tools.ask({question: "go?"}); return "done";"#,
                "yield_time_ms": 0
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(
            started.content.contains("Script running"),
            "{}",
            started.content
        );
        let cell_id = result_cell_id(&started);

        let event = timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("ask request")
            .expect("interaction event");
        let InteractionEvent::Request(request) = event else {
            panic!("expected an interaction request");
        };

        let partial = run_codemode_wait(
            &mut session,
            &cell_id,
            0,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            partial.content.contains("Script running"),
            "{}",
            partial.content
        );
        assert!(partial.content.contains("before"), "{}", partial.content);

        request
            .respond(InteractionResponse::Answer("yes".to_owned()))
            .expect("answer ask");
        let finished = run_codemode_wait(
            &mut session,
            &cell_id,
            5000,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            finished.content.contains("Script completed"),
            "{}",
            finished.content
        );
        assert!(finished.content.contains("done"), "{}", finished.content);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_cancels_a_running_loop() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({"code": "while (true) {}", "yield_time_ms": 0}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        let cell_id = result_cell_id(&started);
        sleep(Duration::from_millis(50)).await;

        let terminated =
            run_codemode_terminate(&mut session, &cell_id, None, PermissionMode::Allow).await;
        assert!(
            terminated.content.starts_with("Script terminated"),
            "{}",
            terminated.content
        );
        let waited =
            run_codemode_wait(&mut session, &cell_id, 0, None, PermissionMode::Allow).await;
        assert!(waited.is_error, "{}", waited.content);
        assert!(
            waited.content.contains("unknown or expired"),
            "{}",
            waited.content
        );
    }

    #[tokio::test]
    async fn nested_tool_permission_still_applies() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"try {
                    await tools.write({ path: "blocked.txt", content: "x" });
                    return "wrote";
                } catch (error) {
                    return "permission: " + error;
                }"#
            }),
            None,
            PermissionMode::Ask,
            &cancellation,
        )
        .await;
        assert!(
            result.content.contains("Script completed"),
            "{}",
            result.content
        );
        assert!(result.content.contains("permission:"), "{}", result.content);
        assert!(
            result.content.contains("requires permission"),
            "{}",
            result.content
        );
        assert!(!host.root.join("blocked.txt").exists());
    }

    #[tokio::test]
    async fn nested_tool_cancellation_stops_the_script() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let (interaction, mut receiver) = InteractionClient::channel();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"await tools.ask({question: "hold"}); return "unreachable";"#,
                "yield_time_ms": 0
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        let cell_id = result_cell_id(&started);
        let event = timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("ask request")
            .expect("interaction event");
        let InteractionEvent::Request(request) = event else {
            panic!("expected an interaction request");
        };

        let terminated = run_codemode_terminate(
            &mut session,
            &cell_id,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            terminated.content.starts_with("Script terminated"),
            "{}",
            terminated.content
        );
        drop(request);
    }
}
