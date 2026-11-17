//! Fixed built-in JavaScript tool orchestration.
//!
//! The QuickJS context is created without a module loader or host libraries.
//! Scripts can reach Rust only through tool calls sent back to `tools::execute`,
//! so every nested call uses the normal permission and cancellation path.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, bail};
use rquickjs::function::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{sleep, sleep_until},
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{
    AgentEvent, CancellationToken, GoalState, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision, PermissionMode, SubagentConfig, TodoState,
    ToolCommandExecutor, ToolWorkspace,
    mcp::McpClientManager,
    model::{PiInputContent, ToolCall, ToolSpec},
    subagent_runtime::BackgroundSubagentManager,
    tools::{self, ToolOutputEventEmitter, ToolResult},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SOURCE_BYTES: usize = 128 * 1024;
const MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 256 * 1024;
const MAX_TOOL_CALLS: usize = 64;
const MAX_TOOL_QUEUE: usize = 8;
const MAX_NESTED_ARGUMENTS_BYTES: usize = 256 * 1024;
const MAX_RESULT_BYTES: usize = 64 * 1024;
const MAX_CODEMODE_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CODEMODE_IMAGE_ITEMS: usize = 16;
const MAX_STORE_VALUE_CHARS: usize = 256 * 1024;
const MAX_STORE_TOTAL_CHARS: usize = 1024 * 1024;
const CODEMODE_STORE_PERMISSION_KEY: &str = "codemode_store";
const STALLED_CHECK_INTERVAL: Duration = Duration::from_millis(25);
const MAX_ACTIVE_RUNTIMES: usize = 2;
static RUNTIME_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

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

fn validate_store(store: &CodeModeStore) -> Result<()> {
    for value in store.values() {
        let serialized = serde_json::to_string(value)?;
        if serialized.encode_utf16().count() > MAX_STORE_VALUE_CHARS {
            bail!("a serialized value exceeds the 256 Ki character limit");
        }
    }
    let serialized = serde_json::to_string(store)?;
    if serialized.encode_utf16().count() > MAX_STORE_TOTAL_CHARS {
        bail!("the serialized store exceeds the 1 Mi character limit");
    }
    Ok(())
}

async fn authorize_store_writes(
    writes: &StoreWrites,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
) -> Result<()> {
    if permission_mode == PermissionMode::Allow {
        return Ok(());
    }
    if permission_mode == PermissionMode::ReadOnly {
        bail!("CodeMode store writes are disabled in read-only permission mode");
    }
    if session_allowed_tools.contains(CODEMODE_STORE_PERMISSION_KEY) {
        return Ok(());
    }

    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "CodeMode store writes require permission, but no interaction frontend is connected"
        )
    })?;
    let input = serde_json::json!({
        "action": "update_session_store",
        "set_keys": writes.set.keys().collect::<Vec<_>>(),
        "delete_keys": writes.deleted,
    });
    let response = interaction
        .request(InteractionKind::Permission {
            tool_name: "CodeMode store".to_owned(),
            input,
        })
        .await
        .context("CodeMode store permission request failed; refusing to persist writes")?;

    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(CODEMODE_STORE_PERMISSION_KEY.to_owned());
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied permission to update the CodeMode store")
        }
        InteractionResponse::Answer(_) => {
            bail!("CodeMode store permission request received an answer")
        }
    }
}

#[derive(Clone, Serialize)]
struct ToolManifestEntry {
    name: String,
    js_name: String,
    description: String,
    #[serde(skip_serializing)]
    input_schema: Value,
}

struct ToolSearchEntry {
    name: String,
    js_name: String,
    description: String,
    input_schema: Value,
    search_text: String,
    namespace: Option<String>,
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
        let namespace = mcp_namespace(&tool.name).map(str::to_owned);
        Self {
            name: tool.name.clone(),
            js_name: tool.js_name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            search_text: parts
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            namespace,
        }
    }
}

/// Rank model-deferred tool definitions with the same BM25 document used by
/// CodeMode's `searchTools()`. This keeps direct model activation and script
/// discovery consistent.
pub(crate) fn search_tool_specs(query: &str, limit: usize, tools: &[ToolSpec]) -> Vec<usize> {
    let entries = tools
        .iter()
        .map(|tool| {
            let manifest = ToolManifestEntry {
                name: tool.name.clone(),
                js_name: to_js_identifier(&tool.name),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
            };
            ToolSearchEntry::from(&manifest)
        })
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

#[derive(Serialize)]
struct BridgeReply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
    timeout: Duration,
}

/// Run a script while servicing each nested call through the built-in tool
/// executor. This keeps permission checks, session grants, interaction
/// requests, and existing tool-specific cancellation behavior in one path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    call_id: &str,
    input: &Value,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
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
    if source.len() > MAX_SOURCE_BYTES {
        return error_result(format!(
            "codemode source exceeds the {} KiB limit",
            MAX_SOURCE_BYTES / 1024
        ));
    }
    let parsed = match parse_source(source) {
        Ok(source) => source,
        Err(error) => return error_result(format!("codemode source error: {error:#}")),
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
        // outer agent loop after any tool call that changes it, including a
        // nested call made by this script.
        // `tool_search` changes the model's declared tool loadout; it is not a
        // script-callable operation, matching Pi's model-only tool.
        .filter(|tool| !matches!(tool.name.as_str(), "codemode" | "tool_search"))
        .map(|tool| ToolManifestEntry {
            name: tool.name.clone(),
            js_name: to_js_identifier(&tool.name),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        })
        .collect::<Vec<_>>();
    let available = manifest
        .iter()
        .map(|tool| tool.name.to_owned())
        .collect::<HashSet<_>>();

    let started_at = StdInstant::now();
    let runtime_slots = RUNTIME_SLOTS.get_or_init(|| Arc::new(Semaphore::new(MAX_ACTIVE_RUNTIMES)));
    let stop_at = tokio::time::Instant::now() + parsed.timeout;
    let permit = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return error_result("codemode execution was cancelled while waiting for a runtime slot"),
        _ = sleep_until(stop_at) => return error_result("codemode timed out while waiting for a runtime slot"),
        permit = Arc::clone(runtime_slots).acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return error_result("codemode runtime admission is unavailable"),
        },
    };

    let (sender, mut receiver) = mpsc::channel::<NestedToolCall>(MAX_TOOL_QUEUE);
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel::<String>();
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let deadline = stop_at;
    let runtime_deadline = started_at + parsed.timeout;
    let runtime_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop_sender, stop_receiver) = oneshot::channel();
    let runtime_stopped_for_worker = Arc::clone(&runtime_stopped);
    let worker_pending_calls = Arc::clone(&pending_calls);
    let worker_tool_calls = Arc::clone(&tool_calls);
    let worker_cancellation = cancellation.clone();
    let codemode_store_json = match serde_json::to_string(codemode_store) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not encode CodeMode store: {error}")),
    };
    let script = tokio::task::spawn_blocking(move || {
        let _runtime_slot = permit;
        let worker_runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => return Err(anyhow::anyhow!("create isolated script executor: {error}")),
        };
        worker_runtime.block_on(run_script(
            parsed.code,
            manifest,
            codemode_store_json,
            sender,
            output_sender,
            worker_pending_calls,
            worker_tool_calls,
            worker_cancellation,
            runtime_deadline,
            runtime_stopped_for_worker,
            stop_receiver,
        ))
    });
    tokio::pin!(script);
    let mut stop_sender = Some(stop_sender);
    let mut nested_image_bytes = 0usize;
    let mut output_events = ToolOutputEventEmitter::new(call_id);
    let mut output_receiver_open = true;

    let response = loop {
        tokio::select! {
            biased;
            output = output_receiver.recv(), if output_receiver_open => {
                match output {
                    Some(output) => {
                        if let Err(error) = output_events.push(&output, emit_event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(error.context("could not emit CodeMode output"));
                        }
                    }
                    None => output_receiver_open = false,
                }
            }
            result = &mut script => {
                break result
                    .context("isolated script task failed")
                    .and_then(|result| result);
            }
            nested = receiver.recv() => {
                let Some(nested) = nested else {
                    break Err(anyhow::anyhow!("JavaScript runtime stopped before the script completed"));
                };
                if !available.contains(&nested.name) {
                    let _ = nested.reply.send(BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(format!("tool {:?} is not available inside codemode", nested.name)),
                    });
                    continue;
                }

                let nested_call = ToolCall {
                    id: nested.id,
                    name: nested.name,
                    input: nested.input,
                    arguments_error: None,
                };
                let previous_goal = goal.clone();
                let previous_todos = todos.clone();
                let mut nested_execution_started_at = None;
                let result = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(anyhow::anyhow!("codemode execution was cancelled"));
                    }
                    _ = sleep_until(deadline) => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(anyhow::anyhow!("codemode timed out while waiting for a nested tool"));
                    }
                    result = Box::pin(tools::execute(
                        &nested_call,
                        root,
                        workspace,
                        command_executor,
                        permission_mode,
                        interaction,
                        session_allowed_tools,
                        mcp,
                        goal,
                        todos,
                        persist_goal,
                        persist_todos,
                        emit_event,
                        codemode_store,
                        persist_codemode_store,
                        subagent_config,
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize,
                        &mut nested_execution_started_at,
                    )) => result,
                };
                let mut result = result;
                let mut persistence_errors = Vec::new();
                let mut persisted_state_changed = false;
                if *goal != previous_goal {
                    match persist_goal(goal) {
                        Ok(()) => persisted_state_changed = true,
                        Err(error) => {
                            *goal = previous_goal;
                            persistence_errors
                                .push(format!("could not persist goal state: {error:#}"));
                        }
                    }
                }
                if *todos != previous_todos {
                    match persist_todos(todos) {
                        Ok(()) => persisted_state_changed = true,
                        Err(error) => {
                            *todos = previous_todos;
                            persistence_errors
                                .push(format!("could not persist TODO state: {error:#}"));
                        }
                    }
                }
                if persisted_state_changed
                    && let Err(error) = emit_event(AgentEvent::GoalTodoStateChanged {
                        goal: goal.clone(),
                        todos: todos.clone(),
                    })
                {
                    stop_runtime(&runtime_stopped, &mut stop_sender);
                    break Err(error.context("could not emit goal/TODO state change"));
                }
                if !persistence_errors.is_empty() {
                    result.content = format!(
                        "tool error after nested {:?} call: {}",
                        nested_call.name,
                        persistence_errors.join("; ")
                    );
                    result.is_error = true;
                }
                let image = result.content_blocks.iter().find_map(|block| match block {
                    PiInputContent::Image(image) => Some(image),
                    PiInputContent::Text(_) => None,
                });
                let reply = if let Some(value) = result.codemode_value {
                    BridgeReply {
                        ok: true,
                        value: Some(value),
                        error: None,
                    }
                } else if result.is_error {
                    BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(result.content),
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
                } else if let Some(image) = image {
                    let image_bytes = image.data.len();
                    if nested_image_bytes.saturating_add(image_bytes) > MAX_CODEMODE_IMAGE_BYTES {
                        BridgeReply {
                            ok: false,
                            value: None,
                            error: Some(format!(
                                "nested image data exceeded the {} MiB CodeMode limit",
                                MAX_CODEMODE_IMAGE_BYTES / (1024 * 1024)
                            )),
                        }
                    } else {
                        nested_image_bytes += image_bytes;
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
                    }
                } else {
                    BridgeReply {
                        ok: true,
                        value: Some(Value::String(result.content)),
                        error: None,
                    }
                };
                let _ = nested.reply.send(reply);
            }
            _ = cancellation.cancelled() => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(anyhow::anyhow!("codemode execution was cancelled"));
            }
            _ = sleep_until(deadline) => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(anyhow::anyhow!("codemode execution timed out"));
            }
            _ = sleep(STALLED_CHECK_INTERVAL), if pending_calls.load(Ordering::Acquire) == 0 => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(anyhow::anyhow!(
                    "script is waiting on a promise that cannot settle; timers and external I/O are unavailable"
                ));
            }
        }
    };

    let response = match response {
        Ok(response) => match serde_json::from_str::<Value>(&response) {
            Ok(response) => response,
            Err(error) => {
                return error_result(format!(
                    "codemode returned an invalid runtime result: {error}"
                ));
            }
        },
        Err(error) => return error_result(format!("codemode runtime error: {error:#}")),
    };
    let succeeded = response.get("ok").and_then(Value::as_bool) == Some(true);
    if succeeded && let Some(raw_writes) = response.get("storeWrites") {
        let writes = match serde_json::from_value::<StoreWrites>(raw_writes.clone()) {
            Ok(writes) => writes,
            Err(error) => {
                return error_result(format!("codemode returned invalid store updates: {error}"));
            }
        };
        if !writes.is_empty() {
            let mut updated_store = codemode_store.clone();
            apply_store_writes(&mut updated_store, &writes);
            if let Err(error) = validate_store(&updated_store) {
                return error_result(format!("codemode store update was rejected: {error:#}"));
            }
            if let Err(error) =
                authorize_store_writes(&writes, permission_mode, interaction, session_allowed_tools)
                    .await
            {
                return error_result(format!(
                    "codemode store update was not authorized: {error:#}"
                ));
            }
            if let Err(error) = persist_codemode_store(&writes) {
                return error_result(format!("could not persist CodeMode store: {error:#}"));
            }
            *codemode_store = updated_store;
        }
    }
    let elapsed_seconds = started_at.elapsed().as_secs_f64();
    let mut output = format!(
        "{}\nWall time {:.1} seconds\nOutput:\n",
        if succeeded {
            "Script completed"
        } else {
            "Script failed"
        },
        elapsed_seconds,
    );

    let mut text_items = response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let console_output = response
        .get("consoleOutput")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if let Some(value) = response.get("value") {
        let rendered = match value {
            Value::String(text) => text.clone(),
            other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
        };
        text_items.push(rendered.clone());
        if let Err(error) = output_events.push(&format!("{rendered}\n"), emit_event) {
            return error_result(format!("could not emit CodeMode output: {error:#}"));
        }
    }

    let text_item_count = text_items.len();
    for (index, text) in text_items.into_iter().enumerate() {
        if text_item_count > 1 {
            output.push_str(&format!("==> text {}/{text_item_count} <==\n", index + 1));
        }
        output.push_str(&text);
        output.push('\n');
    }
    if !console_output.is_empty() {
        output.push_str("<console_output>\n");
        for line in console_output {
            output.push_str(line);
            output.push('\n');
        }
        output.push_str("</console_output>\n");
    }
    if !succeeded {
        let message = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("JavaScript execution failed");
        output.push_str("Script error:\n");
        output.push_str(message);
        output.push('\n');
        if let Err(error) = output_events.push(&format!("Script error:\n{message}\n"), emit_event) {
            return error_result(format!("could not emit CodeMode output: {error:#}"));
        }
    }

    if let Err(error) = output_events.finish(emit_event) {
        return error_result(format!("could not emit CodeMode output: {error:#}"));
    }

    let mut content_blocks = Vec::new();
    if succeeded && let Some(images) = response.get("imageOutput").and_then(Value::as_array) {
        if images.len() > MAX_CODEMODE_IMAGE_ITEMS {
            return error_result("codemode returned too many images");
        }
        let mut image_bytes = 0usize;
        for image in images {
            match serde_json::from_value::<PiInputContent>(image.clone()) {
                Ok(PiInputContent::Image(image)) => {
                    image_bytes = image_bytes.saturating_add(image.data.len());
                    if image_bytes > MAX_CODEMODE_IMAGE_BYTES {
                        return error_result("codemode image output exceeded the 8 MiB limit");
                    }
                    content_blocks.push(PiInputContent::Image(image));
                }
                Ok(PiInputContent::Text(_)) => {
                    return error_result("codemode returned text in its image output");
                }
                Err(error) => {
                    return error_result(format!(
                        "codemode returned an invalid image block: {error}"
                    ));
                }
            }
        }
    }

    let (content, details) = truncate_output(output);
    ToolResult {
        content,
        is_error: !succeeded,
        content_blocks,
        details,
        codemode_value: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_script(
    code: String,
    manifest: Vec<ToolManifestEntry>,
    codemode_store_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    output_sender: mpsc::UnboundedSender<String>,
    pending_calls: Arc<AtomicUsize>,
    tool_calls: Arc<AtomicUsize>,
    cancellation: CancellationToken,
    deadline: StdInstant,
    runtime_stopped: Arc<std::sync::atomic::AtomicBool>,
    mut stop_receiver: oneshot::Receiver<()>,
) -> Result<String> {
    let runtime = AsyncRuntime::new().context("create QuickJS runtime")?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES).await;
    runtime.set_max_stack_size(MAX_STACK_BYTES).await;
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            cancellation.is_cancelled()
                || runtime_stopped.load(Ordering::Acquire)
                || StdInstant::now() >= deadline
        })))
        .await;
    let context = AsyncContext::full(&runtime)
        .await
        .context("create isolated QuickJS context")?;
    let discovery_tools = Arc::new(
        manifest
            .iter()
            .map(ToolSearchEntry::from)
            .collect::<Vec<_>>(),
    );
    let manifest_json = serde_json::to_string(&manifest).context("serialize built-in tool list")?;
    let store_json_literal = serde_json::to_string(&codemode_store_json)
        .context("serialize CodeMode store for JavaScript")?;
    let code_literal = serde_json::to_string(&code).context("serialize CodeMode source")?;
    let source = runtime_source(&manifest_json, &store_json_literal, &code_literal);

    context
        .async_with(async move |ctx| {
            let output_sender = output_sender.clone();
            let output_bridge = Function::new(ctx.clone(), move |output: String| {
                output_sender.send(output).is_ok()
            })?;
            let bridge = Function::new(
                ctx.clone(),
                Async(move |name: String, arguments_json: String| {
                    invoke_tool(
                        name,
                        arguments_json,
                        sender.clone(),
                        Arc::clone(&pending_calls),
                        Arc::clone(&tool_calls),
                    )
                }),
            )?;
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
            )?;
            ctx.globals()
                .set("__vanoraCodeModeOutput", output_bridge)?;
            ctx.globals().set("__vanoraCodeModeBridge", bridge)?;
            ctx.globals()
                .set("__vanoraCodeModeDiscovery", discovery)?;
            let promise = ctx.eval_promise(source)?;
            tokio::select! {
                biased;
                result = promise.into_future::<String>() => {
                    result.catch(&ctx).map_err(|error| error.throw(&ctx))
                },
                _ = &mut stop_receiver => Err(rquickjs::Exception::throw_message(&ctx, "script runtime stopped")),
            }
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))
}

async fn invoke_tool(
    name: String,
    arguments_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    pending_calls: Arc<AtomicUsize>,
    tool_calls: Arc<AtomicUsize>,
) -> rquickjs::Result<String> {
    let call_number = tool_calls.fetch_add(1, Ordering::AcqRel) + 1;
    if call_number > MAX_TOOL_CALLS {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some(format!(
                "script exceeded the limit of {MAX_TOOL_CALLS} nested tool calls"
            )),
        }));
    }
    if arguments_json.len() > MAX_NESTED_ARGUMENTS_BYTES {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some(format!(
                "nested tool arguments exceed the {} KiB limit",
                MAX_NESTED_ARGUMENTS_BYTES / 1024
            )),
        }));
    }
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

fn encode_bridge_reply(reply: BridgeReply) -> String {
    serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode nested tool result"}"#.to_owned()
    })
}

fn stop_runtime(
    runtime_stopped: &std::sync::atomic::AtomicBool,
    stop_sender: &mut Option<oneshot::Sender<()>>,
) {
    runtime_stopped.store(true, Ordering::Release);
    if let Some(sender) = stop_sender.take() {
        let _ = sender.send(());
    }
}

fn runtime_source(manifest_json: &str, store_json_literal: &str, code: &str) -> String {
    format!(
        r#"(async () => {{
const __bridge = globalThis.__vanoraCodeModeBridge;
delete globalThis.__vanoraCodeModeBridge;
const __outputEvent = globalThis.__vanoraCodeModeOutput;
delete globalThis.__vanoraCodeModeOutput;
const __discovery = globalThis.__vanoraCodeModeDiscovery;
delete globalThis.__vanoraCodeModeDiscovery;
delete globalThis.WebAssembly;
const __manifest = {manifest_json};
const __jsonParse = JSON.parse;
const __jsonStringify = JSON.stringify;
const __store = new Map(Object.entries(__jsonParse({store_json_literal})).map(([key, value]) => [key, __jsonStringify(value)]));
const __originalStoreKeys = new Set(__store.keys());
const __storeWrites = new Map();
const __storeDeletes = new Set();
const __MAX_STORE_VALUE_CHARS = {max_store_value_chars};
const __MAX_STORE_TOTAL_CHARS = {max_store_total_chars};
const __MAX_IMAGE_OUTPUT_BYTES = {max_image_output_bytes};
const __MAX_IMAGE_OUTPUT_ITEMS = {max_image_output_items};
function store(key, value) {{
    if (typeof key !== "string") throw new TypeError("store key must be a string");
    if (value === undefined) {{
        __store.delete(key);
        __storeWrites.delete(key);
        if (__originalStoreKeys.has(key)) __storeDeletes.add(key);
        else __storeDeletes.delete(key);
        return;
    }}
    let serialized;
    try {{
        serialized = __jsonStringify(value);
    }} catch (error) {{
        throw new TypeError(`store value is not JSON serializable: ${{error}}`);
    }}
    if (serialized === undefined) throw new TypeError("store value is not JSON serializable");
    if (serialized.length > __MAX_STORE_VALUE_CHARS) throw new RangeError("store value exceeds the 256 Ki character limit");
    const previous = __store.get(key);
    __store.set(key, serialized);
    const total = __jsonStringify(Object.fromEntries([...__store].map(([itemKey, itemValue]) => [itemKey, __jsonParse(itemValue)]))).length;
    if (total > __MAX_STORE_TOTAL_CHARS) {{
        if (previous === undefined) __store.delete(key);
        else __store.set(key, previous);
        throw new RangeError("store exceeds the 1 Mi character limit");
    }}
    __storeWrites.set(key, serialized);
    __storeDeletes.delete(key);
}}
function load(key) {{
    if (typeof key !== "string") throw new TypeError("load key must be a string");
    const serialized = __store.get(key);
    return serialized === undefined ? undefined : __jsonParse(serialized);
}}
function __discover(operation, args) {{
    const result = __jsonParse(__discovery(operation, __jsonStringify(args)));
    if (!result.ok) throw new TypeError(result.error || "tool discovery failed");
    return result.value;
}}
async function searchTools(query, options = {{}}) {{
    return __discover("searchTools", [query, options]);
}}
async function describeTool(name) {{
    return __discover("describeTool", [name]);
}}
async function describeNamespace(name) {{
    return __discover("describeNamespace", [name]);
}}
const __output = [];
const __consoleOutput = [];
let __outputSize = 0;
let __fatalOutputError;
const __MAX_OUTPUT_CHARS = 16 * 1024;
const __imageOutput = [];
let __imageOutputSize = 0;
function __render(value) {{
    if (typeof value === "string") return value;
    if (value instanceof Error) return value.stack || `${{value.name}}: ${{value.message}}`;
    if (value === undefined) return "undefined";
    try {{
        const json = __jsonStringify(value);
        return json === undefined ? String(value) : json;
    }} catch (_) {{
        return String(value);
    }}
}}
function __emit(value) {{
    const rendered = __render(value);
    __outputSize += rendered.length;
    if (__outputSize > __MAX_OUTPUT_CHARS || __output.length + __consoleOutput.length >= 128) {{
        __fatalOutputError = "script output exceeded the 16 Ki character or 128 item limit";
        throw new RangeError(__fatalOutputError);
    }}
    __output.push(rendered);
    __outputEvent(rendered + "\n");
}}
function __emitConsole(values) {{
    const rendered = values.map(__render).join(" ");
    __outputSize += rendered.length;
    if (__outputSize > __MAX_OUTPUT_CHARS || __output.length + __consoleOutput.length >= 128) {{
        __fatalOutputError = "script output exceeded the 16 Ki character or 128 item limit";
        throw new RangeError(__fatalOutputError);
    }}
    __consoleOutput.push(rendered);
    __outputEvent(rendered + "\n");
}}
const text = value => __emit(value);
function image(value) {{
    if (!value || value.type !== "image" || typeof value.data !== "string" || typeof value.mimeType !== "string") {{
        throw new TypeError("image() expects an image block returned by a tool");
    }}
    if (!["image/png", "image/jpeg", "image/gif", "image/webp"].includes(value.mimeType)) {{
        throw new TypeError(`image() does not support ${{value.mimeType}}`);
    }}
    if (__imageOutput.length >= __MAX_IMAGE_OUTPUT_ITEMS) {{
        __fatalOutputError = `script image output exceeded the ${{__MAX_IMAGE_OUTPUT_ITEMS}} image limit`;
        throw new RangeError(__fatalOutputError);
    }}
    if (__imageOutputSize + value.data.length > __MAX_IMAGE_OUTPUT_BYTES) {{
        __fatalOutputError = `script image output exceeded the ${{__MAX_IMAGE_OUTPUT_BYTES / (1024 * 1024)}} MiB limit`;
        throw new RangeError(__fatalOutputError);
    }}
    if (typeof value.note === "string" && value.note.length > 0) __emit(value.note);
    __imageOutput.push({{ type: "image", data: value.data, mimeType: value.mimeType }});
    __imageOutputSize += value.data.length;
}}
const console = Object.freeze(Object.fromEntries(
    ["log", "info", "warn", "error", "debug"].map(level => [level, (...values) => __emitConsole(values)])
));
const tools = Object.create(null);
const ALL_TOOLS = [];
for (const item of __manifest) {{
    const invoke = async (...args) => {{
        if (__fatalOutputError) throw new RangeError(__fatalOutputError);
        const raw = await __bridge(item.name, __jsonStringify(args.length === 0 || args[0] === undefined ? {{}} : args[0]));
        const result = __jsonParse(raw);
        if (!result.ok) throw new Error(result.error || "nested tool call failed");
        return result.value;
    }};
    if (!(item.js_name in tools)) {{
        tools[item.js_name] = invoke;
        ALL_TOOLS.push(Object.freeze({{ name: item.js_name, description: item.description }}));
    }}
    if (!(item.name in tools)) tools[item.name] = invoke;
}}
Object.freeze(tools);
Object.freeze(ALL_TOOLS);
const __exit = Object.freeze({{}});
function exit() {{ throw __exit; }}
let __value;
const __AsyncFunction = Object.getPrototypeOf(async function() {{}}).constructor;
const __run = new __AsyncFunction("tools", "ALL_TOOLS", "searchTools", "describeTool", "describeNamespace", "text", "image", "console", "store", "load", "exit", {code});
try {{
    __value = await __run(tools, ALL_TOOLS, searchTools, describeTool, describeNamespace, text, image, console, store, load, exit);
}} catch (error) {{
    if (error !== __exit) {{
        return __jsonStringify({{ ok: false, output: __output, consoleOutput: __consoleOutput, error: __render(error) }});
    }}
}}
if (__fatalOutputError) return __jsonStringify({{ ok: false, output: __output, consoleOutput: __consoleOutput, error: __fatalOutputError }});
const __storeSet = Object.create(null);
for (const [key, serialized] of __storeWrites) __storeSet[key] = __jsonParse(serialized);
return __jsonStringify({{ ok: true, output: __output, consoleOutput: __consoleOutput, imageOutput: __imageOutput, storeWrites: {{ set: __storeSet, delete: [...__storeDeletes] }}, ...(typeof __value === "undefined" ? {{}} : {{ value: __value }}) }});
}})()"#,
        max_store_value_chars = MAX_STORE_VALUE_CHARS,
        max_store_total_chars = MAX_STORE_TOTAL_CHARS,
        max_image_output_bytes = MAX_CODEMODE_IMAGE_BYTES,
        max_image_output_items = MAX_CODEMODE_IMAGE_ITEMS,
    )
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
                        "toolName": tool.name,
                        "description": tool.description.trim().lines().next().unwrap_or_default(),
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
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.js_name,
                        "toolName": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema,
                    })
                }))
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
            let names = tools
                .iter()
                .filter(|tool| tool.namespace.as_deref() == Some(namespace))
                .map(|tool| tool.js_name.as_str())
                .collect::<Vec<_>>();
            Ok(Some(serde_json::json!({
                "name": namespace,
                "tools": names,
            })))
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
                namespace_terms: tokenize_search_text(
                    tool.namespace.as_deref().unwrap_or_default(),
                )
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
    let query_identifier = to_js_identifier(query);
    let namespace_identifier = to_js_identifier(namespace);
    namespace == query
        || namespace_identifier == query_identifier
        || format!("mcp__{namespace}") == query
        || to_js_identifier(&format!("mcp__{namespace}")) == query_identifier
}

fn normalize_search_name(name: &str) -> String {
    name.chars()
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
        && let Some(pointer) = reference.strip_prefix('#')
        && seen_refs.insert(reference.to_owned())
        && let Some(target) = root.pointer(pointer)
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
        for term in lowered.split_whitespace() {
            if STOP_WORDS.contains(&term) {
                continue;
            }
            words.push(stem_search_term(term));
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
        bail!("expected non-empty JavaScript source");
    }
    let lines = source.split('\n').collect::<Vec<_>>();
    if let Some(line) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_start().starts_with("// @options:"))
        .map(|(index, _)| index + 1)
    {
        bail!("the `// @options:` directive must be on the first line (found line {line})");
    }

    let first_line = lines[0].trim_end_matches('\r').trim_start();
    let Some(directive) = first_line.strip_prefix("// @options:") else {
        return Ok(ParsedSource {
            code: source.to_owned(),
            timeout: DEFAULT_TIMEOUT,
        });
    };
    let newline = source
        .find('\n')
        .context("the options directive must be followed by JavaScript source")?;
    let code = &source[newline..];
    if code.trim().is_empty() {
        bail!("the options directive must be followed by JavaScript source");
    }

    let options: Value = serde_json::from_str(directive.trim())
        .context("the options directive must contain a JSON object")?;
    let fields = options
        .as_object()
        .context("the options directive must contain a JSON object")?;
    for name in fields.keys() {
        if name != "timeout_ms" {
            bail!("codemode currently supports only the `timeout_ms` source option; got {name:?}");
        }
    }
    let timeout = match fields.get("timeout_ms") {
        None => DEFAULT_TIMEOUT,
        Some(value) => {
            let millis = value
                .as_u64()
                .filter(|millis| *millis > 0)
                .context("`timeout_ms` must be a positive integer")?;
            let requested = Duration::from_millis(millis);
            if requested > MAX_TIMEOUT {
                bail!("`timeout_ms` cannot exceed {} ms", MAX_TIMEOUT.as_millis());
            }
            requested
        }
    };

    Ok(ParsedSource {
        code: code.to_owned(),
        timeout,
    })
}

fn to_js_identifier(name: &str) -> String {
    let mut identifier = String::new();
    for character in name.chars() {
        let valid = if identifier.is_empty() {
            character.is_ascii_alphabetic() || character == '_' || character == '$'
        } else {
            character.is_ascii_alphanumeric() || character == '_' || character == '$'
        };
        identifier.push(if valid { character } else { '_' });
    }
    if identifier.is_empty() {
        "_".to_owned()
    } else {
        identifier
    }
}

fn truncate_output(mut output: String) -> (String, Option<Value>) {
    if output.len() <= MAX_RESULT_BYTES {
        return (output, None);
    }
    let total_bytes = output.len();
    let total_lines = output.lines().count();
    let mut end = MAX_RESULT_BYTES.saturating_sub("\n[output truncated]".len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    let omitted_bytes = total_bytes.saturating_sub(end);
    let omitted_lines = total_lines.saturating_sub(output[..end].lines().count());
    output.truncate(end);
    output.push_str("\n[output truncated]");
    let details = tools::truncation_details(
        omitted_bytes,
        Some(omitted_lines),
        "CodeMode output is retained within its result limit; the complete output was not saved.",
    );
    (output, details)
}

fn error_result(content: impl Into<String>) -> ToolResult {
    ToolResult::text(content.into(), true)
}
