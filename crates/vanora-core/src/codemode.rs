//! Fixed built-in JavaScript tool orchestration.
//!
//! The QuickJS context is created without a module loader or host libraries.
//! Scripts can reach Rust only through tool calls sent back to `tools::execute`,
//! so every nested call uses the normal permission and cancellation path.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, bail};
use rquickjs::{Async, AsyncContext, AsyncRuntime, CatchResultExt, Function};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant, sleep, sleep_until},
};

use crate::{
    CancellationToken, GoalState, InteractionClient, PermissionMode, SubagentConfig, TodoState,
    ToolCommandExecutor, ToolWorkspace,
    mcp::McpClientManager,
    model::ToolCall,
    subagent_runtime::BackgroundSubagentManager,
    tools::{self, ToolResult},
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
const MAX_STORE_VALUE_CHARS: usize = 256 * 1024;
const MAX_STORE_TOTAL_CHARS: usize = 1024 * 1024;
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

#[derive(Serialize)]
struct ToolManifestEntry {
    name: &'static str,
    js_name: String,
    description: &'static str,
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
    value: Option<String>,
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
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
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
    definitions.extend(mcp.definitions().iter().cloned());
    let manifest = definitions
        .into_iter()
        // Avoid recursive runtimes. Goal and TODO state is persisted by the
        // outer agent loop after any tool call that changes it, including a
        // nested call made by this script.
        .filter(|tool| tool.name != "codemode")
        .map(|tool| ToolManifestEntry {
            name: tool.name.clone(),
            js_name: to_js_identifier(&tool.name),
            description: tool.description.clone(),
        })
        .collect::<Vec<_>>();
    let available = manifest
        .iter()
        .map(|tool| tool.name.to_owned())
        .collect::<HashSet<_>>();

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
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let deadline = stop_at;
    let runtime_deadline = StdInstant::now() + parsed.timeout;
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

    let response = loop {
        tokio::select! {
            biased;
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
                        codemode_store,
                        persist_codemode_store,
                        subagent_config,
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        &mut nested_execution_started_at,
                    )) => result,
                };
                let mut result = result;
                let mut persistence_errors = Vec::new();
                if *goal != previous_goal
                    && let Err(error) = persist_goal(goal)
                {
                    *goal = previous_goal;
                    persistence_errors.push(format!("could not persist goal state: {error:#}"));
                }
                if *todos != previous_todos
                    && let Err(error) = persist_todos(todos)
                {
                    *todos = previous_todos;
                    persistence_errors.push(format!("could not persist TODO state: {error:#}"));
                }
                if !persistence_errors.is_empty() {
                    result.content = format!(
                        "tool error after nested {:?} call: {}",
                        nested_call.name,
                        persistence_errors.join("; ")
                    );
                    result.is_error = true;
                }
                let reply = if result.is_error {
                    BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(result.content),
                    }
                } else {
                    BridgeReply {
                        ok: true,
                        value: Some(result.content),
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
            if let Err(error) = persist_codemode_store(&writes) {
                return error_result(format!("could not persist CodeMode store: {error:#}"));
            }
            *codemode_store = updated_store;
        }
    }
    let mut output = String::new();
    output.push_str(if succeeded {
        "Script completed\n"
    } else {
        "Script failed\n"
    });

    if let Some(items) = response.get("output").and_then(Value::as_array) {
        if !items.is_empty() {
            output.push_str("Output:\n");
            for item in items {
                if let Some(text) = item.as_str() {
                    output.push_str(text);
                    output.push('\n');
                }
            }
        }
    }
    if response.get("value").is_some() {
        let value = &response["value"];
        let rendered = match value {
            Value::String(text) => text.clone(),
            other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
        };
        output.push_str("Return value:\n");
        output.push_str(&rendered);
        output.push('\n');
    }
    if !succeeded {
        let message = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("JavaScript execution failed");
        output.push_str("Script error:\n");
        output.push_str(message);
        output.push('\n');
    }

    ToolResult {
        content: truncate_output(output),
        is_error: !succeeded,
    }
}

async fn run_script(
    code: String,
    manifest: Vec<ToolManifestEntry>,
    codemode_store_json: String,
    sender: mpsc::Sender<NestedToolCall>,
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
    let manifest_json = serde_json::to_string(&manifest).context("serialize built-in tool list")?;
    let store_json_literal = serde_json::to_string(&codemode_store_json)
        .context("serialize CodeMode store for JavaScript")?;
    let code_literal = serde_json::to_string(&code).context("serialize CodeMode source")?;
    let source = runtime_source(&manifest_json, &store_json_literal, &code_literal);

    context
        .async_with(async move |ctx| {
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
            ctx.globals().set("__vanoraCodeModeBridge", bridge)?;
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
const __output = [];
let __outputSize = 0;
let __fatalOutputError;
const __MAX_OUTPUT_CHARS = 16 * 1024;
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
    if (__outputSize > __MAX_OUTPUT_CHARS || __output.length >= 128) {{
        __fatalOutputError = "script output exceeded the 16 Ki character or 128 item limit";
        throw new RangeError(__fatalOutputError);
    }}
    __output.push(rendered);
}}
const text = value => __emit(value);
const console = Object.freeze(Object.fromEntries(
    ["log", "info", "warn", "error", "debug"].map(level => [level, (...values) => __emit("[console] " + values.map(__render).join(" "))])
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
const __run = new __AsyncFunction("tools", "ALL_TOOLS", "text", "console", "store", "load", "exit", {code});
try {{
    __value = await __run(tools, ALL_TOOLS, text, console, store, load, exit);
}} catch (error) {{
    if (error !== __exit) {{
        return __jsonStringify({{ ok: false, output: __output, error: __render(error) }});
    }}
}}
if (__fatalOutputError) return __jsonStringify({{ ok: false, output: __output, error: __fatalOutputError }});
const __storeSet = Object.create(null);
for (const [key, serialized] of __storeWrites) __storeSet[key] = __jsonParse(serialized);
return __jsonStringify({{ ok: true, output: __output, storeWrites: {{ set: __storeSet, delete: [...__storeDeletes] }}, ...(typeof __value === "undefined" ? {{}} : {{ value: __value }}) }});
}})()"#,
        max_store_value_chars = MAX_STORE_VALUE_CHARS,
        max_store_total_chars = MAX_STORE_TOTAL_CHARS,
    )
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

fn truncate_output(mut output: String) -> String {
    if output.len() <= MAX_RESULT_BYTES {
        return output;
    }
    let mut end = MAX_RESULT_BYTES.saturating_sub("\n[output truncated]".len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str("\n[output truncated]");
    output
}

fn error_result(content: impl Into<String>) -> ToolResult {
    ToolResult {
        content: content.into(),
        is_error: true,
    }
}
