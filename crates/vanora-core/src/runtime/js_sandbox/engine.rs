//! Neutral QuickJS async runtime execution and host function bridges.

use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::Poll,
    time::{Duration, Instant as StdInstant},
};

use futures_util::future::{BoxFuture, FutureExt};
use rquickjs::function::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Function, Promise};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant as TokioInstant,
};

use super::output::BridgeReply;
use crate::runtime::{CancellationToken, tools::ToolResult};

const MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
/// Maximum continuous synchronous JavaScript execution allowed without yielding
/// to an async host bridge call. Prevents infinite synchronous loops such as
/// `while (true) {}` from running forever when no explicit `timeout_ms` is set.
const DEFAULT_SYNC_CPU_LIMIT: Duration = Duration::from_secs(30);

#[cfg(test)]
static TEST_SYNC_CPU_LIMIT_MS: AtomicU64 = AtomicU64::new(0);

fn sync_cpu_limit() -> Duration {
    #[cfg(test)]
    {
        let override_ms = TEST_SYNC_CPU_LIMIT_MS.load(Ordering::Acquire);
        if override_ms > 0 {
            return Duration::from_millis(override_ms);
        }
    }
    DEFAULT_SYNC_CPU_LIMIT
}

pub(crate) enum ScriptFailure {
    Script(String),
    Timeout,
    Aborted,
    Sandbox(String),
}

pub(crate) struct NestedToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) reply: oneshot::Sender<BridgeReply>,
}

pub(crate) struct ModelCall {
    pub(crate) operation: String,
    pub(crate) arguments: Value,
    pub(crate) reply: oneshot::Sender<BridgeReply>,
}

pub(crate) type NestedCallFuture<'a> =
    BoxFuture<'a, (usize, oneshot::Sender<BridgeReply>, ToolResult, StdInstant)>;

pub(crate) type DiscoveryHandler = Arc<dyn Fn(&str, &str) -> String + Send + Sync>;

pub(crate) struct StopRuntimeOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for StopRuntimeOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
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

pub(crate) struct ScriptRuntimeInput {
    pub(crate) source: String,
    pub(crate) call_id_prefix: &'static str,
    pub(crate) sender: mpsc::Sender<NestedToolCall>,
    pub(crate) model_sender: Option<mpsc::Sender<ModelCall>>,
    pub(crate) discovery: Option<DiscoveryHandler>,
    pub(crate) output_sender: mpsc::UnboundedSender<String>,
    pub(crate) call_ids: Arc<AtomicUsize>,
    pub(crate) cancellation: CancellationToken,
    pub(crate) deadline: Option<TokioInstant>,
    pub(crate) runtime_stopped: Arc<AtomicBool>,
    pub(crate) stop_receiver: oneshot::Receiver<()>,
}

pub(crate) async fn run_script(
    input: ScriptRuntimeInput,
) -> std::result::Result<String, ScriptFailure> {
    let ScriptRuntimeInput {
        source,
        call_id_prefix,
        sender,
        model_sender,
        discovery,
        output_sender,
        call_ids,
        cancellation,
        deadline,
        runtime_stopped,
        mut stop_receiver,
    } = input;

    let runtime = AsyncRuntime::new()
        .map_err(|error| ScriptFailure::Sandbox(format!("create QuickJS runtime: {error}")))?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES).await;
    runtime.set_max_stack_size(MAX_STACK_BYTES).await;
    let std_deadline = deadline.map(TokioInstant::into_std);
    let sync_limit = sync_cpu_limit();
    let bridge_activity_gen = Arc::new(AtomicU64::new(0));
    let sync_timed_out = Arc::new(AtomicBool::new(false));
    let bridge_activity_for_interrupt = Arc::clone(&bridge_activity_gen);
    let sync_timed_out_for_interrupt = Arc::clone(&sync_timed_out);
    let cancellation_for_interrupt = cancellation.clone();
    let runtime_stopped_for_interrupt = Arc::clone(&runtime_stopped);
    let mut burst_start: Option<StdInstant> = None;
    let mut seen_bridge_gen = 0_u64;
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            let now = StdInstant::now();
            let current_gen = bridge_activity_for_interrupt.load(Ordering::Acquire);
            if current_gen != seen_bridge_gen {
                seen_bridge_gen = current_gen;
                burst_start = Some(now);
            }
            let start = *burst_start.get_or_insert(now);
            if now.duration_since(start) >= sync_limit {
                sync_timed_out_for_interrupt.store(true, Ordering::Release);
                return true;
            }
            cancellation_for_interrupt.is_cancelled()
                || runtime_stopped_for_interrupt.load(Ordering::Acquire)
                || std_deadline.is_some_and(|deadline| now >= deadline)
        })))
        .await;
    let context = AsyncContext::full(&runtime).await.map_err(|error| {
        ScriptFailure::Sandbox(format!("create isolated QuickJS context: {error}"))
    })?;

    let tool_bridge_gen = Arc::clone(&bridge_activity_gen);
    let model_bridge_gen = Arc::clone(&bridge_activity_gen);
    let calls_in_flight = Arc::new(AtomicUsize::new(0));
    let pending_calls = Arc::clone(&calls_in_flight);
    let stalled = &AtomicBool::new(false);
    let mut script = context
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
                        call_id_prefix,
                        name,
                        arguments_json,
                        sender.clone(),
                        PendingCallGuard::new(Arc::clone(&pending_calls)),
                        Arc::clone(&call_ids),
                        Arc::clone(&tool_bridge_gen),
                    )
                }),
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create tool bridge: {error}")))?;

            ctx.globals()
                .set("__vanoraScriptOutput", output_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install output bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraScriptBridge", bridge)
                .map_err(|error| ScriptFailure::Sandbox(format!("install tool bridge: {error}")))?;

            if let Some(discovery) = discovery {
                let discovery_bridge = Function::new(
                    ctx.clone(),
                    move |operation: String, arguments_json: String| {
                        discovery(&operation, &arguments_json)
                    },
                )
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("create discovery bridge: {error}"))
                })?;
                ctx.globals()
                    .set("__vanoraScriptDiscovery", discovery_bridge)
                    .map_err(|error| {
                        ScriptFailure::Sandbox(format!("install discovery bridge: {error}"))
                    })?;
            }

            if let Some(model_sender) = model_sender {
                let model_bridge = Function::new(
                    ctx.clone(),
                    Async(move |operation: String, arguments_json: String| {
                        invoke_model(
                            operation,
                            arguments_json,
                            model_sender.clone(),
                            PendingCallGuard::new(Arc::clone(&model_pending_calls)),
                            Arc::clone(&model_bridge_gen),
                        )
                    }),
                )
                .map_err(|error| ScriptFailure::Sandbox(format!("create model bridge: {error}")))?;
                ctx.globals()
                    .set("__vanoraScriptModels", model_bridge)
                    .map_err(|error| {
                        ScriptFailure::Sandbox(format!("install model bridge: {error}"))
                    })?;
            }

            let promise = ctx
                .eval_promise(source)
                .catch(&ctx)
                .map_err(|error| script_error(&error))?;
            let outer = settle(&ctx, promise, &mut stop_receiver, stalled).await?;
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
                settle(&ctx, promise, &mut stop_receiver, stalled)
                    .await?
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            } else {
                value
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            }
        })
        .boxed_local();
    // The engine waits only after it has run every job. From then on nothing but
    // the reply to a call can bring it another one, so without a call in flight
    // the script would wait forever.
    let outcome = poll_fn(|cx| {
        let outcome = script.as_mut().poll(cx);
        if outcome.is_ready() || calls_in_flight.load(Ordering::Acquire) > 0 {
            return outcome;
        }
        stalled.store(true, Ordering::Release);
        script.as_mut().poll(cx)
    })
    .await;
    // Promises turn ordinary errors into rejections. A job fails only when a
    // `queueMicrotask` callback throws, or on an interrupt or another error that
    // scripts cannot catch. The engine then drops the script, because that job
    // may be the one that would have settled the promise it awaits.
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(job_error) => {
            let failure = context
                .with(|ctx| {
                    let error = job_error
                        .into_value(&ctx)
                        .map_or_else(|error| error, |thrown| ctx.throw(thrown));
                    script_error(&CaughtError::from_error(&ctx, error))
                })
                .await;
            Err(failure)
        }
    };

    match outcome {
        Ok(value) => Ok(value),
        Err(ScriptFailure::Script(_)) if sync_timed_out.load(Ordering::Acquire) => {
            Err(ScriptFailure::Timeout)
        }
        Err(ScriptFailure::Script(_))
            if std_deadline.is_some_and(|deadline| StdInstant::now() >= deadline) =>
        {
            Err(ScriptFailure::Timeout)
        }
        Err(ScriptFailure::Script(_)) if cancellation.is_cancelled() => Err(ScriptFailure::Aborted),
        Err(other) => Err(other),
    }
}

/// Wait for a promise of the script until the script is stopped or stalls.
async fn settle<'js>(
    ctx: &Ctx<'js>,
    promise: Promise<'js>,
    stop_receiver: &mut oneshot::Receiver<()>,
    stalled: &AtomicBool,
) -> std::result::Result<rquickjs::Value<'js>, ScriptFailure> {
    let stall = poll_fn(|_| {
        if stalled.load(Ordering::Acquire) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    tokio::select! {
        biased;
        result = promise.into_future::<rquickjs::Value>() => {
            result.catch(ctx).map_err(|error| script_error(&error))
        }
        _ = stop_receiver => Err(ScriptFailure::Aborted),
        () = stall => Err(ScriptFailure::Script(
            "The script is waiting on a promise that can never settle: no tool call is pending, and timers do not exist here.".to_owned(),
        )),
    }
}

/// Describe an error that ended the engine's work without passing the prelude,
/// which renders all others.
fn script_error(error: &CaughtError<'_>) -> ScriptFailure {
    let message = error.to_string();
    // The frames of the prelude say nothing to the author of the script.
    let lines = message
        .lines()
        .filter(|line| !line.contains("(eval_script:"))
        .collect::<Vec<_>>();
    ScriptFailure::Script(lines.join("\n"))
}

/// `_pending` counts from the moment the script makes the call, because the
/// engine polls this future only later.
async fn invoke_tool(
    call_id_prefix: &'static str,
    name: String,
    arguments_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    _pending: PendingCallGuard,
    call_ids: Arc<AtomicUsize>,
    bridge_activity_gen: Arc<AtomicU64>,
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

    let (reply, result) = oneshot::channel();
    let call_number = call_ids.fetch_add(1, Ordering::AcqRel) + 1;
    let nested = NestedToolCall {
        id: format!("{call_id_prefix}-{call_number}"),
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
    bridge_activity_gen.fetch_add(1, Ordering::AcqRel);
    Ok(encode_bridge_reply(reply))
}

async fn invoke_model(
    operation: String,
    arguments_json: String,
    sender: mpsc::Sender<ModelCall>,
    _pending: PendingCallGuard,
    bridge_activity_gen: Arc<AtomicU64>,
) -> rquickjs::Result<String> {
    let arguments = serde_json::from_str::<Value>(&arguments_json).unwrap_or(Value::Null);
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
    bridge_activity_gen.fetch_add(1, Ordering::AcqRel);
    Ok(encode_bridge_reply(reply))
}

fn encode_bridge_reply(reply: BridgeReply) -> String {
    serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode nested tool result"}"#.to_owned()
    })
}

pub(crate) fn stop_runtime(
    runtime_stopped: &AtomicBool,
    stop_sender: &mut Option<oneshot::Sender<()>>,
) {
    runtime_stopped.store(true, Ordering::Release);
    if let Some(sender) = stop_sender.take() {
        let _ = sender.send(());
    }
}

pub(crate) fn render_prelude(template: &str, replacements: &[(&str, &str)]) -> String {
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
