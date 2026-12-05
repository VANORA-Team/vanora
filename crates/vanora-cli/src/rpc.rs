//! Pi-style stdio JSONL frontend for the shared Vanora session runtime.

use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    future::{Future, pending, ready},
    io::{self, BufRead, Write},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;
use tokio::sync::mpsc;
use vanora_core::session_rpc::{
    SessionHistoryFormat, model_scope_changed_event, model_scope_read_response,
    reload_workspace_response, replace_session_model_scope, session_history_response,
    session_runtime_response, session_tree_change_event, session_tree_mutation_response,
};
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentSession, BashControlHandle, BashExecutionResult,
    BrowserControl, BrowserStatus, CancellationToken, ComputerUseControl, InteractionEvent,
    InteractionIdAllocator, InteractionReceiver, InteractionRequest, ManualCompactionResult,
    ModelCycleDirection, PromptBehavior, PromptTemplates, QueueMode, RawImageContent,
    RetryControlHandle, RpcBashExecutionHandle, RunConfig, ScopedModel, ScopedModelDefaults,
    SessionForkPosition, SessionId, SessionNameHandle, SessionReadHandle, SessionStore, SideAnswer,
    SideQuestionRecord, SideQuestionSource, SkillCatalog, TaskCompletionNotificationMode,
    ThinkingLevel, ThinkingSelection, VanoraSettings, parse_image_contents,
};
use vanora_protocol::commands::{is_known_stdio_record_type, unknown_record_correlation};
use vanora_protocol::{
    BrowserControlRequest, CompactResult, ComputerUseControlRequest, EVENT_SIDE_QUESTION_DELTA,
    EVENT_SIDE_QUESTION_END, EVENT_SIDE_QUESTION_START, InteractionReplyStatus,
    InteractionRequestMessage, InteractionRequestType, InteractionResolvedMessage,
    InteractionResolvedType, InteractionResponse, PermissionPreset as RpcPermissionPreset,
    PermissionSettings, RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord,
    RpcQueueMode, RpcResponse, RpcScopedModel, RpcStdioInput, RpcThinkingLevel,
    SideQuestionControlRequest, StreamingBehavior, SwitchSessionResult, parse_stdio_input,
    serialize_jsonl_record,
};

use crate::TaskNotificationTracker;
use crate::json_events::{PiJsonEventMapper, pi_usage};

// A 16 MiB source-image budget can expand to about 21.34 MiB of base64; leave
// the remaining space for JSON fields and line framing.
const MAX_RPC_RECORD_BYTES: usize = 24 * 1024 * 1024;

type Output = Arc<Mutex<io::Stdout>>;
type PendingInteractions = Arc<Mutex<PendingInteractionState>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonlRpcSessionState {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<serde_json::Value>,
    thinking_level: RpcThinkingLevel,
    is_streaming: bool,
    is_compacting: bool,
    steering_mode: RpcQueueMode,
    follow_up_mode: RpcQueueMode,
    /// Vanora's in-memory session has no persistent identifier; represent that
    /// honestly while retaining Pi's required field in the JSONL response.
    session_id: Option<String>,
    /// Absolute JSONL path for a persistent session; omitted for in-memory ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_name: Option<String>,
    auto_compaction_enabled: bool,
    message_count: usize,
    pending_message_count: usize,
    // Vanora-specific state extensions retained for existing clients.
    is_busy: bool,
    auto_retry_enabled: bool,
    auto_resize_images: bool,
    goal: serde_json::Value,
    todos: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission_preset: Option<RpcPermissionPreset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission: Option<PermissionSettings>,
}

#[derive(Default)]
struct PendingInteractionState {
    requests: HashMap<u64, InteractionRequest>,
}

enum InputRecord {
    Record(RpcInputRecord),
    ComputerUse(ComputerUseControlRequest),
    Browser(BrowserControlRequest),
    SideQuestion(SideQuestionControlRequest),
    SideQuestionFinished {
        question_id: String,
        generation: u64,
        cancelled_flag: bool,
        result: std::result::Result<Option<SideAnswer>, String>,
    },
    /// A syntactically valid command object whose `type` is not supported.
    UnknownCommand {
        id: Option<String>,
        command: String,
    },
    BashFinished {
        id: Option<String>,
        result: std::result::Result<BashExecutionResult, String>,
    },
    ParseError(String),
    ReadError(String),
    Eof,
}

enum LimitedLine {
    Eof,
    Complete,
    TooLarge,
}

struct PendingNewSession {
    id: Option<String>,
    parent_session: Option<String>,
}

/// Runtime inputs needed to rebuild an [`AgentSession`] from a session file.
#[derive(Clone)]
pub(crate) struct SessionSwitchContext {
    pub action_review_mode: Option<vanora_core::ActionReviewMode>,
    pub config: RunConfig,
    pub prompt_templates: Arc<PromptTemplates>,
    pub skill_catalog: Arc<SkillCatalog>,
    pub plugins: Arc<vanora_core::plugins::PluginManager>,
    pub load_mcp: bool,
    pub task_completion_notification_mode: TaskCompletionNotificationMode,
    pub session_search_enabled: bool,
    pub workspace_resources: vanora_core::workspace_resources::WorkspaceResourceOptions,
}

struct SwitchTarget {
    store: SessionStore,
    id: SessionId,
}

struct PendingSwitchSession {
    id: Option<String>,
    target: SwitchTarget,
}

struct PendingManualCompaction {
    id: Option<String>,
    custom_instructions: Option<String>,
}

fn reserve_pending_new_session(
    pending: &mut Option<PendingNewSession>,
    id: Option<String>,
    parent_session: Option<String>,
) -> std::result::Result<(), ()> {
    if pending.is_some() {
        return Err(());
    }
    *pending = Some(PendingNewSession { id, parent_session });
    Ok(())
}

#[derive(Default)]
struct RpcModelSnapshot {
    active_model: Mutex<Option<serde_json::Value>>,
    models: Option<std::result::Result<Vec<serde_json::Value>, String>>,
    thinking_levels: Option<std::result::Result<Vec<String>, String>>,
    scoped_models: Vec<RpcScopedModel>,
    startup_scoped_models: Vec<ScopedModel>,
    model_scope_defaults: Option<Arc<ScopedModelDefaults>>,
}

impl RpcModelSnapshot {
    async fn refresh(&mut self, agent: &AgentSession) {
        self.models = Some(
            agent
                .available_models()
                .await
                .map_err(|error| format!("{error:#}")),
        );
        self.refresh_active(agent);
    }

    fn refresh_active(&mut self, agent: &AgentSession) {
        self.scoped_models = agent.scoped_models().iter().map(Into::into).collect();
        self.remember_model(agent.model_info().ok());
        self.thinking_levels = Some(
            agent
                .available_thinking_levels()
                .map_err(|error| format!("{error:#}")),
        );
    }

    fn default_scoped_models(&self) -> Vec<ScopedModel> {
        self.model_scope_defaults
            .as_deref()
            .and_then(ScopedModelDefaults::saved)
            .unwrap_or_else(|| self.startup_scoped_models.clone())
    }

    fn remember_model(&self, model: Option<serde_json::Value>) {
        *lock(&self.active_model) = model;
    }

    fn active_model(&self) -> Option<serde_json::Value> {
        lock(&self.active_model).clone()
    }
}

#[derive(Clone)]
struct QueueUpdateEmitter {
    queue: AgentQueueHandle,
    last_contents: Arc<Mutex<(Vec<String>, Vec<String>)>>,
}

impl QueueUpdateEmitter {
    fn new(queue: AgentQueueHandle) -> Self {
        let snapshot = queue.snapshot();
        Self {
            queue,
            last_contents: Arc::new(Mutex::new((snapshot.steering, snapshot.follow_up))),
        }
    }

    fn emit_if_changed(&self, output: &Output, force: bool) -> Result<()> {
        let snapshot = self.queue.snapshot();
        let event = {
            let mut last_contents = lock(&self.last_contents);
            if !force
                && last_contents.0 == snapshot.steering
                && last_contents.1 == snapshot.follow_up
            {
                None
            } else {
                *last_contents = (snapshot.steering.clone(), snapshot.follow_up.clone());
                Some(json!({
                    "type": "queue_update",
                    "steering": snapshot.steering,
                    "followUp": snapshot.follow_up,
                }))
            }
        };
        if let Some(event) = event {
            write_record(output, &RpcOutputRecord::Event(event))?;
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_record<T: Serialize>(output: &Output, record: &T) -> Result<()> {
    let line = serialize_jsonl_record(record).context("serialize JSONL output record")?;
    let mut stdout = lock(output);
    stdout
        .write_all(&line)
        .context("write JSONL output record")?;
    stdout.flush().context("flush JSONL output record")?;
    Ok(())
}

fn write_response(output: &Output, response: RpcResponse) -> Result<()> {
    write_record(output, &RpcOutputRecord::Response(response))
}

struct PendingModelScope {
    id: Option<String>,
    models: Vec<RpcScopedModel>,
    save_default: bool,
}

fn defer_model_scope_update(
    output: &Output,
    pending: &mut VecDeque<PendingModelScope>,
    update: PendingModelScope,
) -> Result<()> {
    if pending.len() == 32 {
        return write_failure(
            output,
            update.id,
            vanora_protocol::COMMAND_SET_SCOPED_MODELS,
            "too many queued session requests",
        );
    }
    pending.push_back(update);
    Ok(())
}

async fn apply_model_scope_update(
    agent: &mut AgentSession,
    model_snapshot: &mut RpcModelSnapshot,
    output: &Output,
    update: PendingModelScope,
) -> Result<()> {
    let command = vanora_protocol::COMMAND_SET_SCOPED_MODELS;
    let PendingModelScope {
        id,
        models,
        save_default,
    } = update;
    let result = replace_session_model_scope(
        agent,
        model_snapshot.models.as_ref(),
        &models,
        save_default,
        model_snapshot.model_scope_defaults.as_ref(),
    )
    .await;
    match result {
        Ok(changed) => {
            if changed {
                model_snapshot.scoped_models = models;
                write_record(
                    output,
                    &RpcOutputRecord::Event(model_scope_changed_event(
                        &model_snapshot.scoped_models,
                    )),
                )?;
            }
            write_response(output, RpcResponse::success(id, command, None))
        }
        Err(error) => write_failure(output, id, command, format!("{error:#}")),
    }
}

async fn flush_model_scope_updates(
    agent: &mut AgentSession,
    model_snapshot: &mut RpcModelSnapshot,
    output: &Output,
    pending: &mut VecDeque<PendingModelScope>,
) -> Result<()> {
    while let Some(update) = pending.pop_front() {
        apply_model_scope_update(agent, model_snapshot, output, update).await?;
    }
    Ok(())
}

fn model_read_response(command: &RpcCommand, snapshot: &RpcModelSnapshot) -> Option<RpcResponse> {
    match command {
        RpcCommand::GetScopedModels { id } => Some(model_scope_read_response(
            id.clone(),
            &snapshot.scoped_models,
            snapshot.models.as_ref(),
        )),
        RpcCommand::GetAvailableModels { id } => Some(match snapshot.models.as_ref() {
            Some(Ok(models)) => RpcResponse::success(
                id.clone(),
                "get_available_models",
                Some(json!({ "models": models })),
            ),
            Some(Err(error)) => {
                RpcResponse::failure(id.clone(), "get_available_models", error.clone())
            }
            None => RpcResponse::failure(
                id.clone(),
                "get_available_models",
                "model availability has not been initialized",
            ),
        }),
        RpcCommand::GetAvailableThinkingLevels { id } => {
            Some(match snapshot.thinking_levels.as_ref() {
                Some(Ok(levels)) => RpcResponse::success(
                    id.clone(),
                    "get_available_thinking_levels",
                    Some(json!({ "levels": levels })),
                ),
                Some(Err(error)) => {
                    RpcResponse::failure(id.clone(), "get_available_thinking_levels", error.clone())
                }
                None => RpcResponse::failure(
                    id.clone(),
                    "get_available_thinking_levels",
                    "thinking levels have not been initialized",
                ),
            })
        }
        _ => None,
    }
}

fn write_failure(
    output: &Output,
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> Result<()> {
    write_response(output, RpcResponse::failure(id, command, error))
}

#[derive(Default)]
struct DesktopRequests {
    transition: Option<Pin<Box<dyn Future<Output = RpcResponse> + Send>>>,
}

impl DesktopRequests {
    async fn handle(
        &mut self,
        control: &ComputerUseControl,
        request: ComputerUseControlRequest,
        output: &Output,
    ) -> Result<()> {
        let id = Some(request.id().to_owned());
        let command = request.command_name();
        if !request.has_valid_id() {
            return write_failure(output, id, command, "Invalid Computer Use correlation ID");
        }

        let response = match request {
            ComputerUseControlRequest::Status { .. } => RpcResponse::success(
                id,
                command,
                Some(json!({
                    "session": control.snapshot(),
                    "restrictedBySharing": !control.is_available(),
                })),
            ),
            ComputerUseControlRequest::Stop { .. } => {
                RpcResponse::success(id, command, Some(json!({"stopped": control.stop()})))
            }
            ComputerUseControlRequest::Pause { .. } | ComputerUseControlRequest::Resume { .. } => {
                if self.transition.is_some() {
                    return write_failure(
                        output,
                        id,
                        command,
                        "A desktop takeover request is already in progress.",
                    );
                }
                let control = control.clone();
                let mut transition = Box::pin(async move {
                    let result = match request {
                        ComputerUseControlRequest::Pause { .. } => control.pause().await,
                        _ => control.resume().await,
                    };
                    match result {
                        Ok(session) => {
                            RpcResponse::success(id, command, Some(json!({"session": session})))
                        }
                        Err(error) => RpcResponse::failure(id, command, error.message),
                    }
                });
                // Poll now so the control captures this grant before the next input
                // can stop it or switch sessions.
                tokio::select! {
                    biased;
                    response = &mut transition => response,
                    _ = ready(()) => {
                        self.transition = Some(transition);
                        return Ok(());
                    }
                }
            }
        };
        write_response(output, response)
    }

    async fn next(&mut self) -> RpcResponse {
        let Some(transition) = &mut self.transition else {
            return pending().await;
        };
        let response = transition.await;
        self.transition = None;
        response
    }
}

fn browser_status_json(status: BrowserStatus) -> serde_json::Value {
    json!({
        "running": status.running,
        "engine": status.engine.map(vanora_protocol::browser::Engine::as_str),
        "headless": status.headless,
        "version": status.version,
    })
}

fn handle_browser_request(
    control: Option<&BrowserControl>,
    request: BrowserControlRequest,
    output: &Output,
) -> Result<()> {
    let id = request.id().map(str::to_owned);
    let command = request.command_name();
    let Some(control) = control.cloned() else {
        return write_failure(
            output,
            id,
            command,
            "Managed browser control is unavailable in this session.",
        );
    };
    let output = Arc::clone(output);
    tokio::spawn(async move {
        let response = match request {
            BrowserControlRequest::Start {
                engine,
                headless,
                browser_path,
                driver_path,
                ..
            } => {
                let options = vanora_protocol::browser::LaunchOptions {
                    engine: engine.unwrap_or(vanora_protocol::browser::Engine::Chromium),
                    headless,
                    browser_path: browser_path
                        .filter(|path| !path.trim().is_empty())
                        .map(Into::into),
                    driver_path: driver_path
                        .filter(|path| !path.trim().is_empty())
                        .map(Into::into),
                };
                match control.start(options).await {
                    Ok(status) => {
                        RpcResponse::success(id, command, Some(browser_status_json(status)))
                    }
                    Err(error) => RpcResponse::failure(id, command, error.message),
                }
            }
            BrowserControlRequest::Status { .. } => {
                let status = control.status().await;
                RpcResponse::success(id, command, Some(browser_status_json(status)))
            }
            BrowserControlRequest::Stop { .. } => match control.stop().await {
                Ok(()) => RpcResponse::success(id, command, Some(json!({ "stopped": true }))),
                Err(error) => RpcResponse::failure(id, command, error.message),
            },
        };
        let _ = write_response(&output, response);
    });
    Ok(())
}

#[derive(Default)]
struct SideQuestionManager {
    active: HashMap<String, (u64, CancellationToken)>,
    counter: u64,
    pending_to_persist: Vec<SideAnswer>,
    unrecorded: Vec<SideQuestionRecord>,
}

impl SideQuestionManager {
    fn handle(
        &mut self,
        request: SideQuestionControlRequest,
        source: Option<Result<SideQuestionSource>>,
        session_reader: Option<&SessionReadHandle>,
        input_sender: &mpsc::UnboundedSender<InputRecord>,
        output: &Output,
    ) -> Result<()> {
        match request {
            SideQuestionControlRequest::Ask {
                id,
                question,
                question_id,
            } => {
                let trimmed = question.trim().to_owned();
                if trimmed.is_empty() {
                    return write_failure(
                        output,
                        id,
                        vanora_protocol::COMMAND_ASK_SIDE_QUESTION,
                        "a side question needs a question",
                    );
                }
                let source = match source {
                    Some(Ok(source)) => source,
                    Some(Err(error)) => {
                        return write_failure(
                            output,
                            id,
                            vanora_protocol::COMMAND_ASK_SIDE_QUESTION,
                            format!("{error:#}"),
                        );
                    }
                    None => {
                        return write_failure(
                            output,
                            id,
                            vanora_protocol::COMMAND_ASK_SIDE_QUESTION,
                            "side questions are unavailable in this session",
                        );
                    }
                };
                self.counter = self.counter.wrapping_add(1).max(1);
                let generation = self.counter;
                let qid = question_id
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| value.trim().to_owned())
                    .unwrap_or_else(|| format!("sq-{generation}"));
                let token = CancellationToken::new();
                if let Some((_, previous)) =
                    self.active.insert(qid.clone(), (generation, token.clone()))
                {
                    previous.cancel();
                }
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        vanora_protocol::COMMAND_ASK_SIDE_QUESTION,
                        Some(json!({ "questionId": qid })),
                    ),
                )?;
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_START,
                        "questionId": qid,
                        "question": trimmed,
                    })),
                )?;
                let output_clone = Arc::clone(output);
                let sender = input_sender.clone();
                let qid_task = qid.clone();
                tokio::spawn(async move {
                    let delta_output = Arc::clone(&output_clone);
                    let delta_qid = qid_task.clone();
                    let mut on_text = |delta: &str| {
                        if !delta.is_empty() {
                            let _ = write_record(
                                &delta_output,
                                &RpcOutputRecord::Event(json!({
                                    "type": EVENT_SIDE_QUESTION_DELTA,
                                    "questionId": delta_qid,
                                    "delta": delta,
                                })),
                            );
                        }
                    };
                    let result = source
                        .ask(&trimmed, &token, &mut on_text)
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = sender.send(InputRecord::SideQuestionFinished {
                        question_id: qid_task,
                        generation,
                        cancelled_flag: token.is_cancelled(),
                        result,
                    });
                });
                Ok(())
            }
            SideQuestionControlRequest::Cancel { id, question_id } => {
                let cancelled = if let Some(qid) = question_id.filter(|v| !v.trim().is_empty()) {
                    if let Some((_, token)) = self.active.remove(qid.trim()) {
                        token.cancel();
                        true
                    } else {
                        false
                    }
                } else {
                    self.cancel_all()
                };
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        vanora_protocol::COMMAND_CANCEL_SIDE_QUESTION,
                        Some(json!({ "cancelled": cancelled })),
                    ),
                )
            }
            SideQuestionControlRequest::GetHistory { id } => {
                let mut records = match session_reader.map(SessionReadHandle::side_question_history)
                {
                    Some(Ok(items)) => items,
                    Some(Err(error)) => {
                        return write_failure(
                            output,
                            id,
                            vanora_protocol::COMMAND_GET_SIDE_QUESTIONS,
                            format!("{error:#}"),
                        );
                    }
                    None => Vec::new(),
                };
                records.extend(self.unrecorded.iter().cloned());
                let items = records
                    .into_iter()
                    .map(|item| {
                        let mut entry = json!({
                            "question": item.question,
                            "answer": item.answer,
                            "recordedAtMs": item.recorded_at_ms,
                        });
                        if let Some(usage) = item.usage.as_ref() {
                            entry["usage"] = pi_usage(usage);
                        }
                        entry
                    })
                    .collect::<Vec<_>>();
                write_response(
                    output,
                    RpcResponse::success(
                        id,
                        vanora_protocol::COMMAND_GET_SIDE_QUESTIONS,
                        Some(json!({ "items": items })),
                    ),
                )
            }
        }
    }

    fn finish(
        &mut self,
        question_id: String,
        generation: u64,
        cancelled_flag: bool,
        result: std::result::Result<Option<SideAnswer>, String>,
        output: &Output,
    ) -> Result<()> {
        if self
            .active
            .get(&question_id)
            .is_some_and(|(active_gen, _)| *active_gen == generation)
        {
            self.active.remove(&question_id);
        }
        match result {
            Ok(Some(answer)) => {
                let recorded_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or(0);
                let mut event = json!({
                    "type": EVENT_SIDE_QUESTION_END,
                    "questionId": question_id,
                    "answer": answer.text,
                    "cancelled": false,
                    "provider": answer.provider,
                    "model": answer.model,
                });
                if let Some(usage) = answer.usage.as_ref() {
                    event["usage"] = pi_usage(usage);
                }
                write_record(output, &RpcOutputRecord::Event(event))?;
                self.unrecorded.push(SideQuestionRecord {
                    question: answer.question.clone(),
                    answer: answer.text.clone(),
                    usage: answer.usage.clone(),
                    recorded_at_ms,
                });
                self.pending_to_persist.push(answer);
            }
            Ok(None) => {
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_END,
                        "questionId": question_id,
                        "cancelled": true,
                    })),
                )?;
            }
            Err(error) => {
                write_record(
                    output,
                    &RpcOutputRecord::Event(json!({
                        "type": EVENT_SIDE_QUESTION_END,
                        "questionId": question_id,
                        "cancelled": cancelled_flag,
                        "error": error,
                    })),
                )?;
            }
        }
        Ok(())
    }

    fn flush_to_agent(&mut self, agent: &mut AgentSession) {
        for answer in self.pending_to_persist.drain(..) {
            let _ = agent.record_side_question(&answer);
        }
        self.unrecorded.clear();
    }

    fn cancel_all(&mut self) -> bool {
        if self.active.is_empty() {
            return false;
        }
        for (_, (_, token)) in self.active.drain() {
            token.cancel();
        }
        true
    }
}

fn resolve_switch_target(session_path: &str) -> Result<SwitchTarget> {
    if session_path.trim().is_empty() {
        anyhow::bail!("sessionPath cannot be empty");
    }
    let requested = Path::new(session_path);
    let path = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .context("resolve sessionPath relative to the working directory")?
            .join(requested)
    };
    if !path.is_file() {
        anyhow::bail!("session file not found: {}", path.display());
    }
    let snapshot = SessionStore::load_path(&path)
        .with_context(|| format!("load Vanora session file {}", path.display()))?;
    let expected_name = format!("{}.jsonl", snapshot.id);
    if path.file_name().and_then(std::ffi::OsStr::to_str) != Some(expected_name.as_str()) {
        anyhow::bail!(
            "session file {} must be named {expected_name}",
            path.display()
        );
    }
    let sessions_dir = path
        .parent()
        .context("session file path has no parent directory")?;
    Ok(SwitchTarget {
        store: SessionStore::from_sessions_dir(sessions_dir),
        id: snapshot.id,
    })
}

async fn prepare_switched_agent(
    context: &SessionSwitchContext,
    target: &SwitchTarget,
    scoped_models: Vec<ScopedModel>,
) -> Result<AgentSession> {
    let snapshot = target
        .store
        .load(target.id)
        .with_context(|| format!("load Vanora session {}", target.id))?;
    let mut config = vanora_core::restore_session_run_config(&context.config, &snapshot).await?;
    config.scoped_models = scoped_models;
    let workspace = vanora_core::session_working_directory(&snapshot)
        .unwrap_or_else(|| config.tool_dir.clone());
    let trust = vanora_core::workspace_trust::WorkspaceTrustStore::new(
        &context.workspace_resources.user_config_dir,
    )
    .status(&workspace)?;
    let workspace_trusted = trust.allows_project_resources();
    let changed_workspace = trust.workspace
        != vanora_core::workspace_trust::resolve_workspace(&context.config.tool_dir)?;
    let resources = if changed_workspace || config.workspace_trusted != workspace_trusted {
        let resources = context
            .workspace_resources
            .load_with_trust(&trust.workspace, workspace_trusted)
            .await?;
        resources.configure(&mut config);
        if !context.load_mcp {
            config.mcp = vanora_core::McpConfig::default();
        }
        Some(resources)
    } else {
        None
    };
    config.tool_dir.clone_from(&trust.workspace);
    config.agent_project_dir = config.tool_dir.join(".vanora/agents");
    let mut agent = AgentSession::resume_with_tool_dir(config, target.store.clone(), target.id)?;
    if context.session_search_enabled {
        agent.enable_session_search();
    }
    if context.load_mcp {
        agent.enable_browser_control();
    }
    if let Some(resources) = resources {
        resources.install(&mut agent);
    } else {
        // Reuse the startup resources, but install settings on the fresh agent too.
        let user_config_dir = &context.workspace_resources.user_config_dir;
        let settings = if workspace_trusted {
            VanoraSettings::read_for_workspace(&trust.workspace, user_config_dir)
        } else {
            VanoraSettings::read_for_user(user_config_dir)
        };
        agent.set_settings(Arc::new(settings));
        agent.set_prompt_templates(Arc::clone(&context.prompt_templates));
        agent.set_skill_catalog(Arc::clone(&context.skill_catalog));
        agent.set_plugins(Arc::clone(&context.plugins));
    }
    if let Some(mode) = context.action_review_mode {
        agent.set_action_review_mode(mode);
    }
    agent.set_workspace_resource_options(context.workspace_resources.clone());
    Ok(agent)
}

pub(crate) async fn settle_outgoing_session(agent: &mut AgentSession) {
    let queue = agent.queue_handle();
    queue.abort();
    queue.clear_queue();
    queue.wait_for_idle().await;
    let bash_control = agent.bash_control_handle();
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
    agent.shutdown_plugins().await;
}

fn effective_thinking_level(agent: &AgentSession) -> RpcThinkingLevel {
    rpc_effective_thinking_level(agent.thinking_selection(), agent.model_info().ok().as_ref())
}

async fn complete_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    target: &SwitchTarget,
    cancelled: bool,
    scoped_models: Vec<ScopedModel>,
) -> Result<bool> {
    let new_agent = match prepare_switched_agent(context, target, scoped_models).await {
        Ok(agent) => agent,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    let previous_thinking = effective_thinking_level(agent);
    settle_outgoing_session(agent).await;
    *agent = new_agent;
    write_session_info_changed(output, agent.session_name())?;
    let thinking_level = effective_thinking_level(agent);
    if previous_thinking != thinking_level {
        write_record(
            output,
            &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
        )?;
    }
    QueueUpdateEmitter::new(agent.queue_handle()).emit_if_changed(output, true)?;
    write_response(
        output,
        RpcResponse::success(
            id,
            "switch_session",
            Some(serde_json::to_value(SwitchSessionResult { cancelled })?),
        ),
    )?;
    Ok(true)
}

async fn respond_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    session_path: &str,
    scoped_models: Vec<ScopedModel>,
) -> Result<bool> {
    let target = match resolve_switch_target(session_path) {
        Ok(target) => target,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    complete_switch_session(agent, context, output, id, &target, false, scoped_models).await
}

fn write_export_html_response(
    output: &Output,
    id: Option<String>,
    output_path: Option<&str>,
    reader: Option<&SessionReadHandle>,
) -> Result<()> {
    let Some(reader) = reader else {
        return write_failure(
            output,
            id,
            "export_html",
            "cannot export an in-memory session to HTML",
        );
    };
    match reader.export_html(output_path) {
        Ok(path) => write_response(
            output,
            RpcResponse::success(
                id,
                "export_html",
                Some(json!({ "path": path.to_string_lossy().into_owned() })),
            ),
        ),
        Err(error) => write_failure(output, id, "export_html", format!("{error:#}")),
    }
}

fn spawn_input_reader(sender: mpsc::UnboundedSender<InputRecord>, restricted_worker: bool) {
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut line = Vec::new();
        loop {
            match read_limited_line(&mut input, &mut line) {
                Ok(LimitedLine::Eof) => {
                    let _ = sender.send(InputRecord::Eof);
                    return;
                }
                Ok(LimitedLine::TooLarge) => {
                    let error =
                        format!("JSONL record exceeds the {MAX_RPC_RECORD_BYTES}-byte limit");
                    if sender.send(InputRecord::ParseError(error)).is_err() {
                        return;
                    }
                }
                Ok(LimitedLine::Complete) => match parse_stdio_input(&line) {
                    Ok(RpcStdioInput::Record(RpcInputRecord::Command(command)))
                        if restricted_worker
                            && !matches!(
                                command,
                                RpcCommand::Prompt { .. } | RpcCommand::Abort { .. }
                            ) =>
                    {
                        if sender
                            .send(InputRecord::UnknownCommand {
                                id: command.id().map(str::to_owned),
                                command: command.command_name().to_owned(),
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::Record(record)) => {
                        if sender.send(InputRecord::Record(record)).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::ComputerUse(request)) => {
                        let record = if restricted_worker {
                            InputRecord::UnknownCommand {
                                id: Some(request.id().to_owned()),
                                command: request.command_name().to_owned(),
                            }
                        } else {
                            InputRecord::ComputerUse(request)
                        };
                        if sender.send(record).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::Browser(request)) => {
                        let record = if restricted_worker {
                            InputRecord::UnknownCommand {
                                id: request.id().map(str::to_owned),
                                command: request.command_name().to_owned(),
                            }
                        } else {
                            InputRecord::Browser(request)
                        };
                        if sender.send(record).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::SideQuestion(request)) => {
                        let record = if restricted_worker {
                            InputRecord::UnknownCommand {
                                id: request.id().map(str::to_owned),
                                command: request.command_name().to_owned(),
                            }
                        } else {
                            InputRecord::SideQuestion(request)
                        };
                        if sender.send(record).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        if let Some((id, command)) = unknown_command_record(&line) {
                            if sender
                                .send(InputRecord::UnknownCommand { id, command })
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if sender
                            .send(InputRecord::ParseError(error.to_string()))
                            .is_err()
                        {
                            return;
                        }
                    }
                },
                Err(error) => {
                    let _ = sender.send(InputRecord::ReadError(error.to_string()));
                    return;
                }
            }
        }
    });
}

/// Recover the correlation ID and command name from an unknown command object.
/// This lets every well-formed request receive a correlated failure response;
/// a known command that fails to decode keeps the generic parse error.
fn unknown_command_record(line: &[u8]) -> Option<(Option<String>, String)> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    unknown_record_correlation(&value, is_known_stdio_record_type)
}

fn read_limited_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<LimitedLine> {
    line.clear();
    let mut too_large = false;
    loop {
        let (bytes_to_consume, has_newline) = {
            let available = input.fill_buf()?;
            if available.is_empty() {
                return Ok(if too_large {
                    LimitedLine::TooLarge
                } else if line.is_empty() {
                    LimitedLine::Eof
                } else {
                    LimitedLine::Complete
                });
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let bytes_to_consume = newline.map_or(available.len(), |index| index + 1);
            if !too_large {
                let remaining = MAX_RPC_RECORD_BYTES.saturating_sub(line.len());
                if bytes_to_consume <= remaining {
                    line.extend_from_slice(&available[..bytes_to_consume]);
                } else {
                    too_large = true;
                    line.clear();
                }
            }
            (bytes_to_consume, newline.is_some())
        };

        input.consume(bytes_to_consume);
        if has_newline {
            return Ok(if too_large {
                LimitedLine::TooLarge
            } else {
                LimitedLine::Complete
            });
        }
    }
}

fn spawn_interaction_writer(
    mut receiver: InteractionReceiver,
    output: Output,
    pending: PendingInteractions,
) {
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            match event {
                InteractionEvent::Request(request) => {
                    if !request.is_pending() {
                        continue;
                    }
                    let id = request.id();
                    let kind = request.kind().clone();
                    let mut state = lock(&pending);
                    let deferred = request.is_deferred();
                    state.requests.insert(id, request);
                    let record = RpcOutputRecord::InteractionRequest(InteractionRequestMessage {
                        message_type: InteractionRequestType::Request,
                        id,
                        kind,
                        deferred,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        state.requests.remove(&id);
                        eprintln!("vanora: could not write RPC interaction: {error:#}");
                        return;
                    }
                }
                InteractionEvent::Withdrawn(id) => {
                    let mut state = lock(&pending);
                    if state.requests.remove(&id).is_none() {
                        continue;
                    }
                    let record = RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                        message_type: InteractionResolvedType::Resolved,
                        id,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        eprintln!("vanora: could not write RPC interaction withdrawal: {error:#}");
                        return;
                    }
                }
            }
        }
    });
}

fn handle_interaction_response(
    interaction_id: u64,
    response: InteractionResponse,
    pending: &PendingInteractions,
    output: &Output,
) -> Result<InteractionReplyStatus> {
    let request = {
        let mut state = lock(pending);
        let Entry::Occupied(entry) = state.requests.entry(interaction_id) else {
            return Ok(InteractionReplyStatus::NotPending);
        };
        if let Err(error) = entry.get().validate_response(&response) {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            return Ok(InteractionReplyStatus::WrongKind);
        }
        entry.remove()
    };

    let status = match request.respond(response) {
        Ok(()) => InteractionReplyStatus::Accepted,
        Err(error) => {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            InteractionReplyStatus::NotPending
        }
    };
    write_record(
        output,
        &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id: interaction_id,
        }),
    )?;
    Ok(status)
}

fn close_pending_interactions(
    pending: &PendingInteractions,
    output: &Output,
    include_deferred: bool,
) -> Result<()> {
    let ids = {
        let mut state = lock(pending);
        let mut ids = Vec::new();
        state.requests.retain(|id, request| {
            if !include_deferred
                && (request.is_deferred() || request.is_background())
                && request.is_pending()
            {
                return true;
            }
            ids.push(*id);
            false
        });
        ids
    };

    for id in ids {
        write_record(
            output,
            &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            }),
        )?;
    }
    Ok(())
}

fn core_queue_mode(mode: RpcQueueMode) -> QueueMode {
    match mode {
        RpcQueueMode::All => QueueMode::All,
        RpcQueueMode::OneAtATime => QueueMode::OneAtATime,
    }
}

fn rpc_queue_mode(mode: QueueMode) -> RpcQueueMode {
    match mode {
        QueueMode::All => RpcQueueMode::All,
        QueueMode::OneAtATime => RpcQueueMode::OneAtATime,
    }
}

fn core_cycle_direction(direction: RpcCycleDirection) -> ModelCycleDirection {
    match direction {
        RpcCycleDirection::Forward => ModelCycleDirection::Forward,
        RpcCycleDirection::Backward => ModelCycleDirection::Backward,
    }
}

fn core_permission_preset(
    preset: vanora_protocol::PermissionPreset,
) -> vanora_core::permissions::PermissionPreset {
    match preset {
        vanora_protocol::PermissionPreset::AskForApproval => {
            vanora_core::permissions::PermissionPreset::AskForApproval
        }
        vanora_protocol::PermissionPreset::ApproveForMe => {
            vanora_core::permissions::PermissionPreset::ApproveForMe
        }
        vanora_protocol::PermissionPreset::FullAccess => {
            vanora_core::permissions::PermissionPreset::FullAccess
        }
        vanora_protocol::PermissionPreset::ReadOnly => {
            vanora_core::permissions::PermissionPreset::ReadOnly
        }
        vanora_protocol::PermissionPreset::Custom => {
            vanora_core::permissions::PermissionPreset::Custom
        }
    }
}

/// The core preset a `set_permission_preset` command may apply.
///
/// The `custom` label carries no bundle of its own, so applying it would
/// silently overwrite the caller's axes with defaults; a client that wants
/// individual axes must send `set_permissions` instead.
fn permission_preset_from_command(
    preset: vanora_protocol::PermissionPreset,
) -> Result<vanora_core::permissions::PermissionPreset> {
    if preset == vanora_protocol::PermissionPreset::Custom {
        bail!(
            "set_permission_preset cannot apply \"custom\" because it carries no permission bundle; send set_permissions with explicit axes instead"
        );
    }
    Ok(core_permission_preset(preset))
}

fn rpc_permission_preset(
    preset: vanora_core::permissions::PermissionPreset,
) -> RpcPermissionPreset {
    match preset {
        vanora_core::permissions::PermissionPreset::AskForApproval => {
            RpcPermissionPreset::AskForApproval
        }
        vanora_core::permissions::PermissionPreset::ApproveForMe => {
            RpcPermissionPreset::ApproveForMe
        }
        vanora_core::permissions::PermissionPreset::FullAccess => RpcPermissionPreset::FullAccess,
        vanora_core::permissions::PermissionPreset::ReadOnly => RpcPermissionPreset::ReadOnly,
        vanora_core::permissions::PermissionPreset::Custom => RpcPermissionPreset::Custom,
    }
}

fn core_sandbox_mode(mode: vanora_protocol::SandboxMode) -> vanora_core::permissions::SandboxMode {
    match mode {
        vanora_protocol::SandboxMode::ReadOnly => vanora_core::permissions::SandboxMode::ReadOnly,
        vanora_protocol::SandboxMode::WorkspaceWrite => {
            vanora_core::permissions::SandboxMode::WorkspaceWrite
        }
        vanora_protocol::SandboxMode::DangerFullAccess => {
            vanora_core::permissions::SandboxMode::DangerFullAccess
        }
    }
}

fn rpc_sandbox_mode(mode: vanora_core::permissions::SandboxMode) -> vanora_protocol::SandboxMode {
    match mode {
        vanora_core::permissions::SandboxMode::ReadOnly => vanora_protocol::SandboxMode::ReadOnly,
        vanora_core::permissions::SandboxMode::WorkspaceWrite => {
            vanora_protocol::SandboxMode::WorkspaceWrite
        }
        vanora_core::permissions::SandboxMode::DangerFullAccess => {
            vanora_protocol::SandboxMode::DangerFullAccess
        }
    }
}

fn rpc_permission_settings(axes: vanora_core::permissions::PermissionAxes) -> PermissionSettings {
    PermissionSettings {
        sandbox_mode: rpc_sandbox_mode(axes.sandbox_mode),
        approval_policy: axes.approval.into(),
        auto_review: axes.auto_review,
    }
}

fn updated_permission_axes(
    current: vanora_core::permissions::PermissionAxes,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> vanora_core::permissions::PermissionAxes {
    let mut axes = match preset {
        Some(vanora_protocol::PermissionPreset::Custom) | None => current,
        Some(preset) => core_permission_preset(preset).axes(),
    };
    if let Some(mode) = sandbox_mode {
        axes.sandbox_mode = core_sandbox_mode(mode);
    }
    if let Some(policy) = approval_policy {
        axes.approval = policy.into();
    }
    if let Some(auto_review) = auto_review {
        axes.auto_review = auto_review;
    }
    axes
}

/// Start from the preset when the client supplied one, then apply the explicit
/// axes on top.
fn apply_permission_settings(
    agent: &mut AgentSession,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> Result<()> {
    let axes = updated_permission_axes(
        agent.permission_axes(),
        preset,
        sandbox_mode,
        approval_policy,
        auto_review,
    );
    agent.set_permission_axes(axes)
}

fn core_thinking_selection(level: RpcThinkingLevel) -> ThinkingSelection {
    match level {
        RpcThinkingLevel::Off => ThinkingSelection::Off,
        RpcThinkingLevel::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
        RpcThinkingLevel::Low => ThinkingSelection::Level(ThinkingLevel::Low),
        RpcThinkingLevel::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
        RpcThinkingLevel::High => ThinkingSelection::Level(ThinkingLevel::High),
        RpcThinkingLevel::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        RpcThinkingLevel::Max => ThinkingSelection::Level(ThinkingLevel::Max),
    }
}

fn rpc_thinking_level(selection: ThinkingSelection) -> RpcThinkingLevel {
    match selection {
        ThinkingSelection::Unspecified => RpcThinkingLevel::Medium,
        ThinkingSelection::Off => RpcThinkingLevel::Off,
        ThinkingSelection::Level(ThinkingLevel::Minimal) => RpcThinkingLevel::Minimal,
        ThinkingSelection::Level(ThinkingLevel::Low) => RpcThinkingLevel::Low,
        ThinkingSelection::Level(ThinkingLevel::Medium) => RpcThinkingLevel::Medium,
        ThinkingSelection::Level(ThinkingLevel::High) => RpcThinkingLevel::High,
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => RpcThinkingLevel::Xhigh,
        ThinkingSelection::Level(ThinkingLevel::Max) => RpcThinkingLevel::Max,
    }
}

/// Resolve `Unspecified` to Pi's effective startup level for the selected
/// model: the default medium level when it supports reasoning, otherwise off.
fn rpc_effective_thinking_level(
    selection: ThinkingSelection,
    model: Option<&serde_json::Value>,
) -> RpcThinkingLevel {
    match selection {
        ThinkingSelection::Unspecified => {
            if model
                .and_then(|model| model.get("reasoning"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                RpcThinkingLevel::Medium
            } else {
                RpcThinkingLevel::Off
            }
        }
        selection => rpc_thinking_level(selection),
    }
}

fn thinking_level_changed_event(level: RpcThinkingLevel) -> serde_json::Value {
    json!({"type": "thinking_level_changed", "level": level})
}

fn write_thinking_level_change(
    output: &Output,
    previous: ThinkingSelection,
    current: ThinkingSelection,
) -> Result<()> {
    let level = rpc_thinking_level(current);
    if rpc_thinking_level(previous) == level {
        return Ok(());
    }
    write_record(
        output,
        &RpcOutputRecord::Event(thinking_level_changed_event(level)),
    )
}

fn respond_new_session(
    agent: &mut AgentSession,
    output: &Output,
    pending: &PendingInteractions,
    id: Option<String>,
    parent_session: Option<String>,
    queue_updates: &QueueUpdateEmitter,
    model_snapshot: &mut RpcModelSnapshot,
) -> Result<()> {
    let result = agent.new_session(parent_session.as_deref());
    queue_updates.emit_if_changed(output, false)?;
    match result {
        Ok(_) => {
            close_pending_interactions(pending, output, true)?;
            agent.set_scoped_models(model_snapshot.default_scoped_models());
            model_snapshot.refresh_active(agent);
            write_response(
                output,
                RpcResponse::success(
                    id,
                    "new_session",
                    Some(serde_json::to_value(vanora_protocol::NewSessionResult {
                        cancelled: false,
                        session_id: agent.session_id().map(|session_id| session_id.to_string()),
                    })?),
                ),
            )
        }
        Err(error) => write_failure(output, id, "new_session", format!("{error:#}")),
    }
}

/// Run one headless JSONL RPC process over stdin/stdout.
pub async fn run(
    agent: &mut AgentSession,
    switch_context: SessionSwitchContext,
    desktop_worker: Option<&crate::desktop_rpc::WorkerSession>,
) -> Result<()> {
    let mut model_snapshot = RpcModelSnapshot {
        startup_scoped_models: agent.scoped_models().to_vec(),
        model_scope_defaults: switch_context
            .config
            .agent_user_dir
            .parent()
            .map(|directory| Arc::new(ScopedModelDefaults::new(directory.join("settings.json")))),
        ..RpcModelSnapshot::default()
    };
    let mut deferred_model_scope = VecDeque::new();
    model_snapshot.refresh(agent).await;
    let mut queue = agent.queue_handle();
    let mut queue_updates = QueueUpdateEmitter::new(queue.clone());
    let mut retry_control = agent.retry_control_handle();
    let mut bash_control = agent.bash_control_handle();
    let mut session_name = agent.session_name_control_handle();
    let mut session_reader = agent.session_read_handle();
    let output = Arc::new(Mutex::new(io::stdout()));
    let (input_sender, mut input_receiver) = mpsc::unbounded_channel();
    let mut desktop = DesktopRequests::default();
    let mut browser_control = desktop_worker
        .is_none()
        .then(|| agent.enable_browser_control());
    let mut side_questions = SideQuestionManager::default();
    spawn_input_reader(input_sender.clone(), desktop_worker.is_some());
    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
    let interaction_client = if desktop_worker.is_none() {
        let (client, receiver) =
            vanora_core::InteractionClient::channel_with_allocator(InteractionIdAllocator::new());
        queue.enable_background_input();
        agent.set_interaction_client(client.clone());
        spawn_interaction_writer(receiver, Arc::clone(&output), Arc::clone(&pending));
        Some(client)
    } else {
        None
    };

    loop {
        let next = tokio::select! {
            text = queue.next_background_input(), if desktop_worker.is_none() => {
                Ok(CliRunInput::Background(text))
            }
            record = input_receiver.recv() => Err(record),
            response = desktop.next() => {
                write_response(&output, response)?;
                continue;
            }
        };
        let turn = match next {
            Ok(turn) => turn,
            Err(Some(InputRecord::ComputerUse(request))) => {
                desktop
                    .handle(&agent.computer_use_control(), request, &output)
                    .await?;
                continue;
            }
            Err(Some(InputRecord::Browser(request))) => {
                handle_browser_request(browser_control.as_ref(), request, &output)?;
                continue;
            }
            Err(Some(InputRecord::SideQuestion(request))) => {
                let source = desktop_worker
                    .is_none()
                    .then(|| agent.side_question_source());
                side_questions.handle(
                    request,
                    source,
                    session_reader.as_ref(),
                    &input_sender,
                    &output,
                )?;
                continue;
            }
            Err(Some(InputRecord::SideQuestionFinished {
                question_id,
                generation,
                cancelled_flag,
                result,
            })) => {
                side_questions.finish(question_id, generation, cancelled_flag, result, &output)?;
                side_questions.flush_to_agent(agent);
                session_reader = agent.session_read_handle();
                continue;
            }
            Err(Some(InputRecord::Record(RpcInputRecord::InteractionResponse(message)))) => {
                handle_interaction_response(message.id, message.response, &pending, &output)?;
                continue;
            }
            Err(Some(InputRecord::Record(RpcInputRecord::Command(
                RpcCommand::ReplyInteraction {
                    id,
                    interaction_id,
                    response,
                },
            )))) => {
                let status =
                    handle_interaction_response(interaction_id, response, &pending, &output)?;
                write_response(
                    &output,
                    RpcResponse::interaction_reply(id, interaction_id, status),
                )?;
                continue;
            }
            Err(Some(InputRecord::Record(RpcInputRecord::Command(command)))) => {
                if let RpcCommand::SwitchSession { id, session_path } = command {
                    side_questions.cancel_all();
                    side_questions.flush_to_agent(agent);
                    if let Some(browser) = &browser_control {
                        let _ = browser.stop().await;
                    }
                    if respond_switch_session(
                        agent,
                        &switch_context,
                        &output,
                        id,
                        &session_path,
                        model_snapshot.default_scoped_models(),
                    )
                    .await?
                    {
                        queue = agent.queue_handle();
                        close_pending_interactions(&pending, &output, true)?;
                        if let Some(client) = &interaction_client {
                            queue.enable_background_input();
                            agent.set_interaction_client(client.clone());
                        }
                        browser_control = desktop_worker
                            .is_none()
                            .then(|| agent.enable_browser_control());
                        queue_updates = QueueUpdateEmitter::new(queue.clone());
                        retry_control = agent.retry_control_handle();
                        bash_control = agent.bash_control_handle();
                        session_name = agent.session_name_control_handle();
                        model_snapshot.refresh(agent).await;
                    }
                    session_reader = agent.session_read_handle();
                    continue;
                } else if let RpcCommand::Compact {
                    id,
                    custom_instructions,
                } = command
                {
                    let bash_executor = agent.rpc_bash_execution_handle();
                    let side_source = desktop_worker
                        .is_none()
                        .then(|| agent.side_question_source());
                    let compact_eof = run_compact(CliRunCompactParams {
                        agent,
                        queue: &queue,
                        id,
                        custom_instructions,
                        pending: &pending,
                        output: &output,
                        model_snapshot: &model_snapshot,
                        session_reader: session_reader.as_ref(),
                        session_name: &session_name,
                        bash_control: &bash_control,
                        bash_executor,
                        input_sender: input_sender.clone(),
                        input: &mut input_receiver,
                        desktop: &mut desktop,
                        browser_control: browser_control.as_ref(),
                        side_questions: &mut side_questions,
                        side_source,
                        deferred_model_scope: &mut deferred_model_scope,
                    })
                    .await?;
                    side_questions.flush_to_agent(agent);
                    flush_model_scope_updates(
                        agent,
                        &mut model_snapshot,
                        &output,
                        &mut deferred_model_scope,
                    )
                    .await?;
                    if compact_eof {
                        break;
                    }
                    session_reader = agent.session_read_handle();
                    flush_rpc_bash_results(agent, &output)?;
                    continue;
                } else if let RpcCommand::Bash {
                    id,
                    command,
                    exclude_from_context,
                } = command
                {
                    spawn_rpc_bash(
                        agent.rpc_bash_execution_handle(),
                        input_sender.clone(),
                        Arc::clone(&output),
                        id,
                        command,
                        exclude_from_context,
                    );
                    continue;
                } else if let RpcCommand::Prompt {
                    id,
                    message,
                    images,
                    ..
                } = command
                {
                    let images = match parse_image_contents(&images) {
                        Ok(images) => images,
                        Err(error) => {
                            write_failure(&output, id, "prompt", format!("{error:#}"))?;
                            continue;
                        }
                    };
                    CliRunInput::Prompt {
                        id,
                        message,
                        images,
                    }
                } else if let RpcCommand::SetGoal { id, input } = command {
                    let starts_goal = vanora_core::goal_action_starts_run(&input);
                    match agent.apply_goal_action(&input) {
                        Ok(result) => {
                            if result.objective_text.is_none() {
                                write_session_run_event(
                                    &output,
                                    &mut PiJsonEventMapper::with_vanora_extensions(),
                                    &model_snapshot,
                                    AgentEvent::GoalTodoStateChanged {
                                        goal: result.goal.clone(),
                                        todos: agent.todo_state().clone(),
                                    },
                                )?;
                            }
                            write_response(
                                &output,
                                RpcResponse::success(id, "set_goal", Some(result.into_rpc_data())),
                            )?;
                        }
                        Err(error) => {
                            write_failure(&output, id, "set_goal", format!("{error:#}"))?;
                            continue;
                        }
                    }
                    if !starts_goal
                        || agent.goal_state().active().is_none()
                        || agent.plan_state().is_active()
                    {
                        continue;
                    }
                    CliRunInput::GoalContinuation
                } else {
                    handle_idle_command(
                        command,
                        agent,
                        &queue,
                        &queue_updates,
                        &output,
                        &pending,
                        &mut model_snapshot,
                    )
                    .await?;
                    session_reader = agent.session_read_handle();
                    continue;
                }
            }
            Err(Some(InputRecord::BashFinished { id, result })) => {
                flush_rpc_bash_results(agent, &output)?;
                write_bash_result(&output, id, result)?;
                session_reader = agent.session_read_handle();
                continue;
            }
            Err(Some(InputRecord::UnknownCommand { id, command })) => {
                write_failure(
                    &output,
                    id,
                    command.clone(),
                    format!("unsupported command: {command}"),
                )?;
                continue;
            }
            Err(Some(InputRecord::ParseError(error))) => {
                write_failure(
                    &output,
                    None,
                    "parse",
                    format!("failed to parse command: {error}"),
                )?;
                continue;
            }
            Err(Some(InputRecord::ReadError(error))) => {
                write_failure(
                    &output,
                    None,
                    "input",
                    format!("could not read stdin: {error}"),
                )?;
                break;
            }
            Err(Some(InputRecord::Eof) | None) => break,
        };
        let bash_executor = agent.rpc_bash_execution_handle();
        let side_source = desktop_worker
            .is_none()
            .then(|| agent.side_question_source());
        let turn_result = run_turn(CliRunTurnParams {
            agent,
            queue: queue.clone(),
            queue_updates: &queue_updates,
            turn,
            output: Arc::clone(&output),
            pending: Arc::clone(&pending),
            session_reader: session_reader.clone(),
            retry_control: retry_control.clone(),
            session_name: session_name.clone(),
            bash_control: bash_control.clone(),
            bash_executor,
            input_sender: input_sender.clone(),
            input: &mut input_receiver,
            desktop: &mut desktop,
            browser_control: browser_control.as_ref(),
            side_questions: &mut side_questions,
            side_source,
            deferred_model_scope: &mut deferred_model_scope,
            model_snapshot: &model_snapshot,
            notification_mode: switch_context.task_completion_notification_mode,
            desktop_worker,
        })
        .await;
        close_pending_interactions(&pending, &output, false)?;
        let (eof, new_session, manual_compaction, pending_session_switch) = turn_result?;
        side_questions.flush_to_agent(agent);
        model_snapshot.refresh_active(agent);
        // Apply settings to the outgoing session before honoring any
        // requested session switch.
        flush_model_scope_updates(
            agent,
            &mut model_snapshot,
            &output,
            &mut deferred_model_scope,
        )
        .await?;
        if let Some(new_session) = new_session {
            side_questions.cancel_all();
            respond_new_session(
                agent,
                &output,
                &pending,
                new_session.id,
                new_session.parent_session,
                &queue_updates,
                &mut model_snapshot,
            )?;
        }
        if let Some(manual_compaction) = manual_compaction {
            let bash_executor = agent.rpc_bash_execution_handle();
            let side_source = desktop_worker
                .is_none()
                .then(|| agent.side_question_source());
            let compact_eof = run_compact(CliRunCompactParams {
                agent,
                queue: &queue,
                id: manual_compaction.id,
                custom_instructions: manual_compaction.custom_instructions,
                pending: &pending,
                output: &output,
                model_snapshot: &model_snapshot,
                session_reader: session_reader.as_ref(),
                session_name: &session_name,
                bash_control: &bash_control,
                bash_executor,
                input_sender: input_sender.clone(),
                input: &mut input_receiver,
                desktop: &mut desktop,
                browser_control: browser_control.as_ref(),
                side_questions: &mut side_questions,
                side_source,
                deferred_model_scope: &mut deferred_model_scope,
            })
            .await?;
            side_questions.flush_to_agent(agent);
            flush_model_scope_updates(
                agent,
                &mut model_snapshot,
                &output,
                &mut deferred_model_scope,
            )
            .await?;
            if compact_eof {
                break;
            }
        }
        if let Some(pending_session_switch) = pending_session_switch {
            side_questions.cancel_all();
            if let Some(browser) = &browser_control {
                let _ = browser.stop().await;
            }
            if complete_switch_session(
                agent,
                &switch_context,
                &output,
                pending_session_switch.id,
                &pending_session_switch.target,
                true,
                model_snapshot.default_scoped_models(),
            )
            .await?
            {
                queue = agent.queue_handle();
                close_pending_interactions(&pending, &output, true)?;
                if let Some(client) = &interaction_client {
                    queue.enable_background_input();
                    agent.set_interaction_client(client.clone());
                }
                browser_control = desktop_worker
                    .is_none()
                    .then(|| agent.enable_browser_control());
                queue_updates = QueueUpdateEmitter::new(queue.clone());
                retry_control = agent.retry_control_handle();
                bash_control = agent.bash_control_handle();
                session_name = agent.session_name_control_handle();
                model_snapshot.refresh(agent).await;
            }
        }
        if eof {
            break;
        }
        flush_rpc_bash_results(agent, &output)?;
        session_reader = agent.session_read_handle();
    }

    queue.abort();
    side_questions.cancel_all();
    if desktop_worker.is_none() {
        agent.computer_use_control().stop();
        if desktop.transition.is_some() {
            write_response(&output, desktop.next().await)?;
        }
        if let Some(browser) = &browser_control {
            let _ = browser.stop().await;
        }
    }
    queue.wait_for_idle().await;
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
    flush_rpc_bash_results(agent, &output)?;
    while let Ok(record) = input_receiver.try_recv() {
        if let InputRecord::BashFinished { id, result } = record {
            write_bash_result(&output, id, result)?;
        }
    }
    close_pending_interactions(&pending, &output, true)?;
    agent.clear_interaction_client();
    Ok(())
}

fn spawn_rpc_bash(
    executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    output: Output,
    id: Option<String>,
    command: String,
    exclude_from_context: bool,
) {
    let bash_task = executor.start(command, exclude_from_context);
    tokio::spawn(async move {
        let event_id = id.clone();
        let event_output = Arc::clone(&output);
        let mut on_output = |delta: &str| -> Result<()> {
            let mut event = json!({
                "type": "bash_execution_update",
                "delta": delta,
            });
            if let Some(id) = &event_id {
                event["id"] = json!(id);
            }
            write_record(&event_output, &RpcOutputRecord::Event(event))
        };
        let result = bash_task
            .execute_and_record(&mut on_output)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = input_sender.send(InputRecord::BashFinished { id, result });
    });
}

fn write_bash_result(
    output: &Output,
    id: Option<String>,
    result: std::result::Result<BashExecutionResult, String>,
) -> Result<()> {
    match result {
        Ok(result) => write_response(
            output,
            RpcResponse::success(id, "bash", Some(serde_json::to_value(result)?)),
        ),
        Err(error) => write_failure(output, id, "bash", error),
    }
}

fn write_session_info_changed(output: &Output, name: Option<String>) -> Result<()> {
    let mut mapper = PiJsonEventMapper::with_vanora_extensions();
    for event in mapper.map(AgentEvent::SessionInfoChanged { name })? {
        write_record(output, &RpcOutputRecord::Event(event))?;
    }
    Ok(())
}

fn flush_rpc_bash_results(agent: &mut AgentSession, output: &Output) -> Result<()> {
    let mut event_mapper = PiJsonEventMapper::with_vanora_extensions();
    let mut sink = |event: AgentEvent| -> Result<()> {
        for value in event_mapper.map(event)? {
            write_record(output, &RpcOutputRecord::Event(value))?;
        }
        Ok(())
    };
    agent.flush_rpc_bash_results(&mut sink)?;
    Ok(())
}

struct CliRunCompactParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    id: Option<String>,
    custom_instructions: Option<String>,
    pending: &'a PendingInteractions,
    output: &'a Output,
    model_snapshot: &'a RpcModelSnapshot,
    session_reader: Option<&'a SessionReadHandle>,
    session_name: &'a SessionNameHandle,
    bash_control: &'a BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &'a mut mpsc::UnboundedReceiver<InputRecord>,
    desktop: &'a mut DesktopRequests,
    browser_control: Option<&'a BrowserControl>,
    side_questions: &'a mut SideQuestionManager,
    side_source: Option<Result<SideQuestionSource>>,
    deferred_model_scope: &'a mut VecDeque<PendingModelScope>,
}

async fn run_compact(params: CliRunCompactParams<'_>) -> Result<bool> {
    let CliRunCompactParams {
        agent,
        queue,
        id,
        custom_instructions,
        pending,
        output,
        model_snapshot,
        session_reader,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        input,
        desktop,
        browser_control,
        side_questions,
        side_source,
        deferred_model_scope,
    } = params;
    model_snapshot.remember_model(agent.model_info().ok());
    let permission_preset = Some(rpc_permission_preset(agent.permission_preset()));
    let permission = Some(rpc_permission_settings(agent.permission_axes()));
    let desktop_control = agent.computer_use_control();
    let mut event_mapper = PiJsonEventMapper::with_vanora_extensions();
    let mut sink = |event| {
        for value in event_mapper.map(event)? {
            write_record(output, &RpcOutputRecord::Event(value))?;
        }
        Ok(())
    };
    let compact_future = agent.compact_with_events(custom_instructions.as_deref(), &mut sink);
    tokio::pin!(compact_future);
    let mut abort_ids = Vec::new();
    let mut eof = false;
    let result = loop {
        tokio::select! {
            biased;
            response = desktop.next() => write_response(output, response)?,
            result = &mut compact_future => break result,
            input_record = input.recv(), if !eof => {
                match input_record {
                    Some(InputRecord::ComputerUse(request)) => {
                        desktop.handle(&desktop_control, request, output).await?;
                    }
                    Some(InputRecord::Browser(request)) => {
                        handle_browser_request(browser_control, request, output)?;
                    }
                    Some(InputRecord::SideQuestion(request)) => {
                        let cloned_source = side_source.as_ref().map(|res| match res {
                            Ok(src) => Ok(src.clone()),
                            Err(err) => Err(anyhow::anyhow!("{err:#}")),
                        });
                        side_questions.handle(
                            request,
                            cloned_source,
                            session_reader,
                            &input_sender,
                            output,
                        )?;
                    }
                    Some(InputRecord::SideQuestionFinished {
                        question_id,
                        generation,
                        cancelled_flag,
                        result,
                    }) => {
                        side_questions.finish(question_id, generation, cancelled_flag, result, output)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::InteractionResponse(message))) => {
                        handle_interaction_response(message.id, message.response, pending, output)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, response }))) => {
                        let status = handle_interaction_response(interaction_id, response, pending, output)?;
                        write_response(output, RpcResponse::interaction_reply(id, interaction_id, status))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Compact { id, .. }))) => {
                        write_failure(
                            output,
                            id,
                            "compact",
                            "cannot compact while the session is running; retry after it settles",
                        )?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Abort { id }))) => {
                        queue.abort();
                        abort_ids.push(id);
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortRetry { id }))) => {
                        write_response(output, RpcResponse::success(id, "abort_retry", None))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortBash { id }))) => {
                        bash_control.abort_bash();
                        write_response(output, RpcResponse::success(id, "abort_bash", None))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Bash { id, command, exclude_from_context }))) => {
                        spawn_rpc_bash(
                            bash_executor.clone(),
                            input_sender.clone(),
                            Arc::clone(output),
                            id,
                            command,
                            exclude_from_context,
                        );
                    }
                    Some(InputRecord::BashFinished { id, result }) => {
                        write_bash_result(output, id, result)?;
                    }
                    Some(InputRecord::UnknownCommand { id, command }) => {
                        write_failure(
                            output,
                            id,
                            command.clone(),
                            format!("unsupported command: {command}"),
                        )?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::SetSessionName { id, name }))) => {
                        match session_name.set(&name) {
                            Ok(()) => {
                                write_session_info_changed(output, session_name.get())?;
                                write_response(output, RpcResponse::success(id, "set_session_name", None))?;
                            }
                            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}"))?,
                        }
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::ExportHtml { id, output_path }))) => {
                        write_export_html_response(output, id, output_path.as_deref(), session_reader)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(command @ (
                        RpcCommand::GetState { .. }
                        | RpcCommand::GetMessages { .. }
                        | RpcCommand::GetForkMessages { .. }
                        | RpcCommand::GetEntries { .. }
                        | RpcCommand::GetTree { .. }
                        | RpcCommand::GetHtmlPreview { .. }
                        | RpcCommand::GetLastAssistantText { .. }
                        | RpcCommand::GetSessionStats { .. }
                        | RpcCommand::GetCommands { .. }
                        | RpcCommand::GetAvailableModels { .. }
                        | RpcCommand::GetScopedModels { .. }
                        | RpcCommand::GetAvailableThinkingLevels { .. }
                    )))) => {
                        let response = model_read_response(&command, model_snapshot).or_else(|| {
                            session_read_response(
                                &command,
                                session_reader,
                                queue,
                                SessionReadOptions {
                                    is_compacting: true,
                                    active_model: model_snapshot.active_model(),
                                    permission_preset,
                                    permission,
                                    ..SessionReadOptions::default()
                                },
                            )
                        }).expect("matched session read command");
                        write_response(output, response)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::SetScopedModels { id, models, save_default }))) => {
                        defer_model_scope_update(output, deferred_model_scope, PendingModelScope { id, models, save_default })?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                        write_failure(
                            output,
                            command.id().map(str::to_owned),
                            command.command_name(),
                            "cannot modify the session while compaction is running; retry after it settles",
                        )?;
                    }
                    Some(InputRecord::ParseError(error)) => write_failure(
                        output,
                        None,
                        "parse",
                        format!("failed to parse command: {error}"),
                    )?,
                    Some(InputRecord::ReadError(error)) => {
                        write_failure(
                            output,
                            None,
                            "input",
                            format!("could not read stdin: {error}"),
                        )?;
                        queue.abort();
                        eof = true;
                    }
                    Some(InputRecord::Eof) | None => {
                        queue.abort();
                        eof = true;
                    }
                }
            }
        }
    };

    match result {
        Ok(result) => write_response(
            output,
            RpcResponse::success(id, "compact", Some(compact_result_value(result)?)),
        )?,
        Err(error) => write_failure(output, id, "compact", format!("{error:#}"))?,
    }
    for id in abort_ids {
        write_response(output, RpcResponse::success(id, "abort", None))?;
    }
    Ok(eof)
}

fn compact_result_value(result: ManualCompactionResult) -> Result<serde_json::Value> {
    let usage = result.usage.as_ref().map(pi_usage);
    Ok(serde_json::to_value(CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        first_kept_entry_id: result.first_kept_entry_id,
        retained_messages: result.retained_messages,
        usage,
    })?)
}

async fn handle_idle_command(
    command: RpcCommand,
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    queue_updates: &QueueUpdateEmitter,
    output: &Output,
    pending: &PendingInteractions,
    model_snapshot: &mut RpcModelSnapshot,
) -> Result<()> {
    match command {
        command @ RpcCommand::GetScopedModels { .. } => {
            model_snapshot.refresh(agent).await;
            write_response(
                output,
                model_read_response(&command, model_snapshot).expect("model scope read command"),
            )
        }
        RpcCommand::SetScopedModels {
            id,
            models,
            save_default,
        } => {
            apply_model_scope_update(
                agent,
                model_snapshot,
                output,
                PendingModelScope {
                    id,
                    models,
                    save_default,
                },
            )
            .await
        }
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            let disposition = match queue.steer_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            queue_updates.emit_if_changed(output, false)?;
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "steer", Some(data)))
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
            ..
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            queue_updates.emit_if_changed(output, false)?;
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "follow_up", Some(data)))
        }
        RpcCommand::Abort { id } => {
            queue.abort();
            write_response(output, RpcResponse::success(id, "abort", None))
        }
        RpcCommand::ReplyInteraction {
            id, interaction_id, ..
        } => write_response(
            output,
            RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending),
        ),
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            queue_updates.emit_if_changed(output, true)?;
            write_response(
                output,
                RpcResponse::success(
                    id,
                    "clear_queue",
                    Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
                ),
            )
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            queue.set_steering_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_steering_mode", None))
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            queue.set_follow_up_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_follow_up_mode", None))
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            let previous = agent.thinking_selection();
            match agent.set_thinking_selection(core_thinking_selection(level)) {
                Ok(()) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    write_response(output, RpcResponse::success(id, "set_thinking_level", None))
                }
                Err(error) => write_failure(output, id, "set_thinking_level", format!("{error:#}")),
            }
        }
        RpcCommand::CycleThinkingLevel { id } => {
            let previous = agent.thinking_selection();
            match agent.cycle_thinking_level() {
                Ok(level) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    write_response(
                        output,
                        RpcResponse::success(
                            id,
                            "cycle_thinking_level",
                            level.map(|level| json!({"level": level})),
                        ),
                    )
                }
                Err(error) => {
                    write_failure(output, id, "cycle_thinking_level", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
            fast,
        } => {
            let previous = agent.thinking_selection();
            let speed = vanora_core::ModelSpeed::from_fast(fast.unwrap_or_default());
            match agent
                .set_model_with_speed(&provider, &model_id, speed)
                .await
            {
                Ok(model) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    model_snapshot.refresh(agent).await;
                    write_response(output, RpcResponse::success(id, "set_model", Some(model)))
                }
                Err(error) => write_failure(output, id, "set_model", format!("{error:#}")),
            }
        }
        RpcCommand::CycleModel { id, direction } => {
            let previous = agent.thinking_selection();
            match agent
                .cycle_model_with_direction(core_cycle_direction(direction))
                .await
            {
                Ok(result) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    model_snapshot.refresh(agent).await;
                    write_response(output, RpcResponse::success(id, "cycle_model", result))
                }
                Err(error) => write_failure(output, id, "cycle_model", format!("{error:#}")),
            }
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => write_response(
            output,
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            match agent.set_auto_compaction_enabled(enabled) {
                Ok(()) => write_response(
                    output,
                    RpcResponse::success(id, "set_auto_compaction", None),
                ),
                Err(error) => {
                    write_failure(output, id, "set_auto_compaction", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetImageAutoResize {
            id,
            enabled,
            save_default,
        } => write_image_auto_resize_response(
            output,
            Some(agent.image_auto_resize()),
            id,
            enabled,
            save_default,
        ),
        RpcCommand::SetAutoRetry { id, enabled } => match agent.set_auto_retry_enabled(enabled) {
            Ok(()) => write_response(output, RpcResponse::success(id, "set_auto_retry", None)),
            Err(error) => write_failure(output, id, "set_auto_retry", format!("{error:#}")),
        },
        RpcCommand::AbortRetry { id } => {
            agent.retry_control_handle().abort_retry();
            write_response(output, RpcResponse::success(id, "abort_retry", None))
        }
        RpcCommand::AbortBash { id } => {
            agent.bash_control_handle().abort_bash();
            write_response(output, RpcResponse::success(id, "abort_bash", None))
        }
        RpcCommand::SetSessionName { id, name } => match agent.set_session_name(&name) {
            Ok(()) => {
                write_session_info_changed(output, agent.session_name())?;
                write_response(output, RpcResponse::success(id, "set_session_name", None))
            }
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::ReloadWorkspaceResources { id } => {
            write_response(output, reload_workspace_response(agent, id, true).await)
        }
        command @ (RpcCommand::GetTeam { .. }
        | RpcCommand::GetWorkflows { .. }
        | RpcCommand::StopWorkflow { .. }
        | RpcCommand::GetProcesses { .. }
        | RpcCommand::StopProcess { .. }
        | RpcCommand::SendTeamMessage { .. }
        | RpcCommand::SendSubagentMessage { .. }
        | RpcCommand::StopSubagent { .. }
        | RpcCommand::GetSubagentHistory { .. }
        | RpcCommand::JoinTeam { .. }
        | RpcCommand::LeaveTeam { .. }
        | RpcCommand::GetTeamSession { .. }) => write_response(
            output,
            session_runtime_response(&command, agent).expect("matched session runtime command"),
        ),
        command @ (RpcCommand::SetEntryLabel { .. }
        | RpcCommand::NavigateTree { .. }
        | RpcCommand::Undo { .. }
        | RpcCommand::Redo { .. }) => {
            let previous_thinking = effective_thinking_level(agent);
            let response = session_tree_mutation_response(&command, agent)
                .await
                .expect("matched session tree mutation");
            let event = session_tree_change_event(&response);
            queue_updates.emit_if_changed(output, false)?;
            write_response(output, response)?;
            if let Some(event) = event {
                close_pending_interactions(pending, output, false)?;
                model_snapshot.refresh_active(agent);
                let thinking_level = effective_thinking_level(agent);
                if thinking_level != previous_thinking {
                    write_record(
                        output,
                        &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
                    )?;
                }
                write_record(output, &RpcOutputRecord::Event(event))?;
            }
            Ok(())
        }
        RpcCommand::SetPlan { id, input } => match agent.apply_plan_action(&input) {
            Ok(plan) => write_response(
                output,
                RpcResponse::success(id, "set_plan", Some(json!(plan))),
            ),
            Err(error) => write_failure(output, id, "set_plan", format!("{error:#}")),
        },
        RpcCommand::SetPermissionPreset { id, preset } => {
            let result = permission_preset_from_command(preset)
                .and_then(|preset| agent.set_permission_preset(preset));
            match result {
                Ok(()) => write_response(
                    output,
                    RpcResponse::success(id, "set_permission_preset", None),
                ),
                Err(error) => {
                    write_failure(output, id, "set_permission_preset", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetPermissions {
            id,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
        } => match apply_permission_settings(
            agent,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
        ) {
            Ok(()) => write_response(
                output,
                RpcResponse::success(
                    id,
                    "set_permissions",
                    Some(json!({
                        "preset": rpc_permission_preset(agent.permission_preset()),
                        "permission": rpc_permission_settings(agent.permission_axes()),
                    })),
                ),
            ),
            Err(error) => write_failure(output, id, "set_permissions", format!("{error:#}")),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            let reader = agent.session_read_handle();
            write_export_html_response(output, id, output_path.as_deref(), reader.as_ref())
        }
        RpcCommand::NewSession { id, parent_session } => respond_new_session(
            agent,
            output,
            pending,
            id,
            parent_session,
            queue_updates,
            model_snapshot,
        ),
        RpcCommand::Fork { id, entry_id } => {
            let entry_id = match entry_id.parse::<vanora_core::EntryId>() {
                Ok(entry_id) => entry_id,
                Err(error) => return write_failure(output, id, "fork", error.to_string()),
            };
            let previous_thinking = effective_thinking_level(agent);
            let result = agent
                .fork_session(Some(entry_id), SessionForkPosition::Before)
                .await;
            queue_updates.emit_if_changed(output, false)?;
            match result {
                Ok(result) => {
                    close_pending_interactions(pending, output, true)?;
                    model_snapshot.refresh_active(agent);
                    let thinking_level = effective_thinking_level(agent);
                    if thinking_level != previous_thinking {
                        write_record(
                            output,
                            &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
                        )?;
                    }
                    let mut data = json!({
                        "cancelled": false,
                        "sessionId": result.session_id.to_string(),
                    });
                    if let Some(text) = result.selected_text {
                        data["text"] = json!(text);
                    }
                    if !result.selected_images.is_empty() {
                        data["selectedImages"] = json!(result.selected_images);
                    }
                    write_response(output, RpcResponse::success(id, "fork", Some(data)))
                }
                Err(error) => write_failure(output, id, "fork", format!("{error:#}")),
            }
        }
        RpcCommand::Clone { id } => {
            let previous_thinking = effective_thinking_level(agent);
            let result = agent.fork_session(None, SessionForkPosition::At).await;
            queue_updates.emit_if_changed(output, false)?;
            match result {
                Ok(result) => {
                    close_pending_interactions(pending, output, true)?;
                    model_snapshot.refresh_active(agent);
                    let thinking_level = effective_thinking_level(agent);
                    if thinking_level != previous_thinking {
                        write_record(
                            output,
                            &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
                        )?;
                    }
                    write_response(
                        output,
                        RpcResponse::success(
                            id,
                            "clone",
                            Some(json!({
                                "cancelled": false,
                                "sessionId": result.session_id.to_string(),
                            })),
                        ),
                    )
                }
                Err(error) => write_failure(output, id, "clone", format!("{error:#}")),
            }
        }
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetHtmlPreview { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => write_response(
            output,
            session_read_response(
                &command,
                agent.session_read_handle().as_ref(),
                queue,
                SessionReadOptions {
                    active_model: agent.model_info().ok(),
                    context_usage: agent.context_usage(),
                    permission_preset: Some(rpc_permission_preset(agent.permission_preset())),
                    permission: Some(rpc_permission_settings(agent.permission_axes())),
                    ..SessionReadOptions::default()
                },
            )
            .expect("matched session read command"),
        ),
        RpcCommand::Prompt { .. } => {
            unreachable!("prompt commands are handled by the session loop")
        }
        unsupported => write_failure(
            output,
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ),
    }
}

enum CliRunInput {
    Prompt {
        id: Option<String>,
        message: String,
        images: Vec<RawImageContent>,
    },
    GoalContinuation,
    Background(vanora_core::BackgroundInput),
}

struct CliRunTurnParams<'a> {
    agent: &'a mut AgentSession,
    queue: AgentQueueHandle,
    queue_updates: &'a QueueUpdateEmitter,
    turn: CliRunInput,
    output: Output,
    pending: PendingInteractions,
    session_reader: Option<SessionReadHandle>,
    retry_control: RetryControlHandle,
    session_name: SessionNameHandle,
    bash_control: BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &'a mut mpsc::UnboundedReceiver<InputRecord>,
    desktop: &'a mut DesktopRequests,
    browser_control: Option<&'a BrowserControl>,
    side_questions: &'a mut SideQuestionManager,
    side_source: Option<Result<SideQuestionSource>>,
    deferred_model_scope: &'a mut VecDeque<PendingModelScope>,
    model_snapshot: &'a RpcModelSnapshot,
    notification_mode: TaskCompletionNotificationMode,
    desktop_worker: Option<&'a crate::desktop_rpc::WorkerSession>,
}

fn write_session_run_event(
    output: &Output,
    event_mapper: &mut PiJsonEventMapper,
    model_snapshot: &RpcModelSnapshot,
    event: AgentEvent,
) -> Result<()> {
    // The generic Pi output mapper omits Vanora's applied session switches.
    // RPC clients need the applied model, including an in-memory speed change.
    if let AgentEvent::SessionModelChanged { model } = &event {
        model_snapshot.remember_model(Some(model.clone()));
        return write_record(
            output,
            &RpcOutputRecord::Event(serde_json::to_value(event)?),
        );
    }

    for value in event_mapper.map(event)? {
        write_record(output, &RpcOutputRecord::Event(value))?;
    }
    Ok(())
}

async fn run_turn(
    params: CliRunTurnParams<'_>,
) -> Result<(
    bool,
    Option<PendingNewSession>,
    Option<PendingManualCompaction>,
    Option<PendingSwitchSession>,
)> {
    let CliRunTurnParams {
        agent,
        queue,
        queue_updates,
        turn,
        output,
        pending,
        session_reader,
        retry_control,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        input,
        desktop,
        browser_control,
        side_questions,
        side_source,
        deferred_model_scope,
        model_snapshot,
        notification_mode,
        desktop_worker,
    } = params;
    model_snapshot.remember_model(agent.model_info().ok());
    let permission_preset = Some(rpc_permission_preset(agent.permission_preset()));
    let permission = Some(rpc_permission_settings(agent.permission_axes()));
    let desktop_control = agent.computer_use_control();
    let cancellation = CancellationToken::new();
    let mut pending_undo = Vec::new();
    let mut abort_ids = Vec::new();
    let goal_control = agent.begin_live_goals();
    let pending_switch = agent.pending_switch_handle();
    let subagent_control = agent.subagent_control();
    let prompt = match &turn {
        CliRunInput::Prompt { id, message, .. } => Some((id.clone(), message.clone())),
        CliRunInput::GoalContinuation | CliRunInput::Background(_) => None,
    };
    let (result, accepted, eof, new_session, manual_compaction, pending_session_switch) = {
        let mut accepted = prompt.is_none();
        let mut eof = false;
        let mut new_session = None;
        let mut manual_compaction = None;
        let mut pending_session_switch = None;
        let mut notification = TaskNotificationTracker::default();
        let mut event_mapper = PiJsonEventMapper::with_vanora_extensions();
        let mut sink = |event: AgentEvent| -> Result<()> {
            notification.observe(&event);
            if matches!(&event, AgentEvent::AgentSettled { .. })
                && let Some(desktop_worker) = desktop_worker
            {
                desktop_worker.sync()?;
            }
            if let (Some((_, message)), AgentEvent::AgentSettled { aborted }) = (&prompt, &event) {
                notification.notify(Some(message), notification_mode, *aborted, true);
            }
            if matches!(&event, AgentEvent::MessageStart { message } if message.get("role").and_then(serde_json::Value::as_str) == Some("user"))
            {
                queue_updates.emit_if_changed(&output, false)?;
            }
            if !accepted
                && matches!(&event, AgentEvent::AgentStart)
                && let Some((id, _)) = &prompt
            {
                write_response(
                    &output,
                    RpcResponse::success(
                        id.clone(),
                        "prompt",
                        Some(json!({ "disposition": "started" })),
                    ),
                )?;
                accepted = true;
            }
            write_session_run_event(&output, &mut event_mapper, model_snapshot, event)
        };

        let result = {
            let turn_future = async {
                match turn {
                    CliRunInput::Prompt {
                        message, images, ..
                    } => {
                        agent
                            .prompt_with_raw_images_with_cancel(
                                message,
                                images,
                                &cancellation,
                                &mut sink,
                            )
                            .await
                    }
                    CliRunInput::Background(text) => {
                        agent
                            .prompt_from_background(text, &cancellation, &mut sink)
                            .await
                    }
                    CliRunInput::GoalContinuation => agent
                        .continue_goal(&cancellation, &mut sink)
                        .await
                        .map(|_| ()),
                }
            };
            tokio::pin!(turn_future);
            let mut input_closed = false;
            loop {
                tokio::select! {
                    biased;
                    response = desktop.next() => write_response(&output, response)?,
                    result = &mut turn_future => break result,
                    next = input.recv(), if !input_closed => {
                        match next {
                            Some(InputRecord::ComputerUse(request)) => {
                                desktop.handle(&desktop_control, request, &output).await?;
                            }
                            Some(InputRecord::Browser(request)) => {
                                handle_browser_request(browser_control, request, &output)?;
                            }
                            Some(InputRecord::SideQuestion(request)) => {
                                let cloned_source = side_source.as_ref().map(|res| match res {
                                    Ok(src) => Ok(src.clone()),
                                    Err(err) => Err(anyhow::anyhow!("{err:#}")),
                                });
                                side_questions.handle(
                                    request,
                                    cloned_source,
                                    session_reader.as_ref(),
                                    &input_sender,
                                    &output,
                                )?;
                            }
                            Some(InputRecord::SideQuestionFinished {
                                question_id,
                                generation,
                                cancelled_flag,
                                result,
                            }) => {
                                side_questions.finish(question_id, generation, cancelled_flag, result, &output)?;
                            }
                            Some(InputRecord::Record(RpcInputRecord::InteractionResponse(message))) => {
                                handle_interaction_response(message.id, message.response, &pending, &output)?;
                            }
                            Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                                if vanora_core::session_rpc::is_fresh_undo(&command) {
                                    if let Some(reply) = vanora_core::session_rpc::undo_queued_prompt_response(&command, &queue) {
                                        queue_updates.emit_if_changed(&output, false)?;
                                        write_response(&output, reply)?;
                                    } else {
                                        pending_undo.push(command);
                                        cancellation.cancel();
                                    }
                                    continue;
                                }
                                let is_new_session = matches!(&command, RpcCommand::NewSession { .. });
                                let is_session_switch = matches!(&command, RpcCommand::SwitchSession { .. });
                                handle_running_command(CliHandleRunningCommandParams {
                                    command,
                                    goal_control: &goal_control,
                                    queue: &queue,
                                    queue_updates,
                                    output: &output,
                                    pending: &pending,
                                    session_reader: session_reader.as_ref(),
                                    retry_control: &retry_control,
                                    session_name: &session_name,
                                    bash_control: &bash_control,
                                    bash_executor: &bash_executor,
                                    input_sender: &input_sender,
                                    pending_new_session: &mut new_session,
                                    pending_manual_compaction: &mut manual_compaction,
                                    pending_session_switch: &mut pending_session_switch,
                                    cancellation: &cancellation,
                                    abort_ids: &mut abort_ids,
                                    model_snapshot,
                                    deferred_model_scope,
                                    pending_switch: &pending_switch,
                                    subagent_control: &subagent_control,
                                    permission_preset,
                                    permission,
                                }).await?;
                                if (is_new_session && new_session.is_some())
                                    || (is_session_switch && pending_session_switch.is_some())
                                {
                                    cancellation.cancel();
                                    close_pending_interactions(&pending, &output, false)?;
                                    input_closed = true;
                                }
                            }
                            Some(InputRecord::BashFinished { id, result }) => {
                                write_bash_result(&output, id, result)?;
                            }
                            Some(InputRecord::UnknownCommand { id, command }) => {
                                write_failure(
                                    &output,
                                    id,
                                    command.clone(),
                                    format!("unsupported command: {command}"),
                                )?;
                            }
                            Some(InputRecord::ParseError(error)) => {
                                write_failure(&output, None, "parse", format!("failed to parse command: {error}"))?;
                            }
                            Some(InputRecord::ReadError(error)) => {
                                cancellation.cancel();
                                close_pending_interactions(&pending, &output, false)?;
                                write_failure(&output, None, "input", format!("could not read stdin: {error}"))?;
                                eof = true;
                                input_closed = true;
                            }
                            Some(InputRecord::Eof) | None => {
                                cancellation.cancel();
                                close_pending_interactions(&pending, &output, false)?;
                                eof = true;
                                input_closed = true;
                            }
                        }
                    }
                }
            }
        };
        drop(sink);
        (
            result,
            accepted,
            eof,
            new_session,
            manual_compaction,
            pending_session_switch,
        )
    };

    drop(goal_control);
    queue.wait_for_idle().await;
    if let Some((id, _)) = prompt {
        if !accepted {
            match &result {
                Ok(()) => write_response(
                    &output,
                    RpcResponse::success(id, "prompt", Some(json!({ "disposition": "started" }))),
                )?,
                Err(error) => write_failure(&output, id, "prompt", format!("{error:#}"))?,
            }
        }
    } else if let Err(error) = result {
        write_record(
            &output,
            &RpcOutputRecord::Event(json!({
                "type": "error",
                "message": format!("goal continuation failed: {error:#}"),
            })),
        )?;
    }
    // Reply for this run before the input loop can start another prompt.
    for id in abort_ids {
        write_response(&output, RpcResponse::success(id, "abort", None))?;
    }
    for command in pending_undo {
        let reply = session_tree_mutation_response(&command, agent)
            .await
            .expect("matched undo command");
        let event = session_tree_change_event(&reply);
        queue_updates.emit_if_changed(&output, false)?;
        write_response(&output, reply)?;
        if let Some(event) = event {
            write_record(&output, &RpcOutputRecord::Event(event))?;
        }
    }
    Ok((eof, new_session, manual_compaction, pending_session_switch))
}

struct CliHandleRunningCommandParams<'a> {
    command: RpcCommand,
    goal_control: &'a vanora_core::SessionGoalControl,
    queue: &'a AgentQueueHandle,
    queue_updates: &'a QueueUpdateEmitter,
    output: &'a Output,
    pending: &'a PendingInteractions,
    session_reader: Option<&'a SessionReadHandle>,
    retry_control: &'a RetryControlHandle,
    session_name: &'a SessionNameHandle,
    bash_control: &'a BashControlHandle,
    bash_executor: &'a RpcBashExecutionHandle,
    input_sender: &'a mpsc::UnboundedSender<InputRecord>,
    pending_new_session: &'a mut Option<PendingNewSession>,
    pending_manual_compaction: &'a mut Option<PendingManualCompaction>,
    pending_session_switch: &'a mut Option<PendingSwitchSession>,
    cancellation: &'a CancellationToken,
    abort_ids: &'a mut Vec<Option<String>>,
    model_snapshot: &'a RpcModelSnapshot,
    deferred_model_scope: &'a mut VecDeque<PendingModelScope>,
    pending_switch: &'a vanora_core::PendingSwitchHandle,
    subagent_control: &'a vanora_core::SubagentControl,
    permission_preset: Option<RpcPermissionPreset>,
    permission: Option<PermissionSettings>,
}

/// Queue a prompt typed while a turn is already running and report how the
/// queue took it.
///
/// Both prompt turns and goal continuations route user prompts here so typed
/// input is steered or followed up instead of waiting for the turn to settle.
async fn queue_streaming_prompt(
    id: Option<String>,
    message: String,
    images: Vec<serde_json::Value>,
    streaming_behavior: Option<StreamingBehavior>,
    queue: &AgentQueueHandle,
    queue_updates: &QueueUpdateEmitter,
    output: &Output,
) -> Result<()> {
    let images = match parse_image_contents(&images) {
        Ok(images) => images,
        Err(error) => return write_failure(output, id, "prompt", format!("{error:#}")),
    };
    let behavior = streaming_behavior.map(|behavior| match behavior {
        StreamingBehavior::Steer => PromptBehavior::Steer,
        StreamingBehavior::FollowUp => PromptBehavior::FollowUp,
    });
    match queue
        .prompt_with_raw_images(message, images, behavior)
        .await
    {
        Ok(disposition) => {
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "prompt", Some(json!({ "disposition": disposition }))),
            )
        }
        Err(error) => write_failure(output, id, "prompt", format!("{error:#}")),
    }
}

fn write_image_auto_resize_response(
    output: &Output,
    control: Option<&vanora_core::ImageAutoResizeHandle>,
    id: Option<String>,
    enabled: bool,
    save_default: bool,
) -> Result<()> {
    let command = vanora_protocol::COMMAND_SET_IMAGE_AUTO_RESIZE;
    let result = control
        .context("image resizing requires a live session")
        .and_then(|control| control.set(enabled, save_default));
    match result {
        Ok(_) => write_response(output, RpcResponse::success(id, command, None)),
        Err(error) => write_failure(output, id, command, format!("{error:#}")),
    }
}

async fn handle_running_command(params: CliHandleRunningCommandParams<'_>) -> Result<()> {
    let CliHandleRunningCommandParams {
        command,
        goal_control,
        queue,
        queue_updates,
        output,
        pending,
        session_reader,
        retry_control,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        pending_new_session,
        pending_manual_compaction,
        pending_session_switch,
        cancellation,
        abort_ids,
        model_snapshot,
        deferred_model_scope,
        pending_switch,
        subagent_control,
        permission_preset,
        permission,
    } = params;
    match command {
        // Agents are usually watched, steered or stopped while the turn that
        // started them goes on, so these are answered at once from the
        // session's registries.
        command @ (RpcCommand::SendSubagentMessage { .. }
        | RpcCommand::StopSubagent { .. }
        | RpcCommand::GetSubagentHistory { .. }
        | RpcCommand::GetWorkflows { .. }
        | RpcCommand::StopWorkflow { .. }
        | RpcCommand::GetProcesses { .. }
        | RpcCommand::StopProcess { .. }
        | RpcCommand::GetTeam { .. }
        | RpcCommand::JoinTeam { .. }
        | RpcCommand::LeaveTeam { .. }
        | RpcCommand::GetTeamSession { .. }) => write_response(
            output,
            vanora_core::session_rpc::subagent_control_response(&command, subagent_control)
                .expect("matched subagent control request"),
        ),
        command @ RpcCommand::GetScopedModels { .. } => write_response(
            output,
            model_read_response(&command, model_snapshot).expect("model scope read command"),
        ),
        RpcCommand::SetScopedModels {
            id,
            models,
            save_default,
        } => defer_model_scope_update(
            output,
            deferred_model_scope,
            PendingModelScope {
                id,
                models,
                save_default,
            },
        ),
        RpcCommand::ReplyInteraction {
            id,
            interaction_id,
            response,
        } => {
            let status = handle_interaction_response(interaction_id, response, pending, output)?;
            write_response(
                output,
                RpcResponse::interaction_reply(id, interaction_id, status),
            )
        }
        RpcCommand::Prompt {
            id,
            message,
            images,
            streaming_behavior,
            ..
        } => {
            queue_streaming_prompt(
                id,
                message,
                images,
                streaming_behavior,
                queue,
                queue_updates,
                output,
            )
            .await
        }
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            let disposition = match queue.steer_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "steer", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
            ..
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "follow_up", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::Abort { id } => {
            cancellation.cancel();
            close_pending_interactions(pending, output, false)?;
            abort_ids.push(id);
            Ok(())
        }
        RpcCommand::AbortRetry { id } => {
            retry_control.abort_retry();
            write_response(output, RpcResponse::success(id, "abort_retry", None))
        }
        RpcCommand::AbortBash { id } => {
            bash_control.abort_bash();
            write_response(output, RpcResponse::success(id, "abort_bash", None))
        }
        RpcCommand::Bash {
            id,
            command,
            exclude_from_context,
        } => {
            spawn_rpc_bash(
                bash_executor.clone(),
                input_sender.clone(),
                Arc::clone(output),
                id,
                command,
                exclude_from_context,
            );
            Ok(())
        }
        RpcCommand::SetSessionName { id, name } => match session_name.set(&name) {
            Ok(()) => {
                write_session_info_changed(output, session_name.get())?;
                write_response(output, RpcResponse::success(id, "set_session_name", None))
            }
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::ReloadWorkspaceResources { id } => write_failure(
            output,
            id,
            vanora_protocol::COMMAND_RELOAD_WORKSPACE_RESOURCES,
            "workspace resource reload requires an idle session",
        ),
        command @ RpcCommand::SendTeamMessage { .. } => write_failure(
            output,
            command.id().map(str::to_owned),
            command.command_name(),
            "finish the current turn before requesting session runtime data",
        ),
        command @ (RpcCommand::SetEntryLabel { .. }
        | RpcCommand::NavigateTree { .. }
        | RpcCommand::Undo { .. }
        | RpcCommand::Redo { .. }) => write_failure(
            output,
            command.id().map(str::to_owned),
            command.command_name(),
            "session tree changes require an idle session",
        ),
        RpcCommand::SetGoal { id, input } => {
            let output = Arc::clone(output);
            goal_control.submit(input, move |result| match result {
                Ok(result) => write_response(
                    &output,
                    RpcResponse::success(id, "set_goal", Some(result.into_rpc_data())),
                ),
                Err(error) => write_failure(&output, id, "set_goal", format!("{error:#}")),
            });
            Ok(())
        }
        RpcCommand::SetPlan { id, .. } => write_failure(
            output,
            id,
            "set_plan",
            "plan changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissionPreset { id, .. } => write_failure(
            output,
            id,
            "set_permission_preset",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissions { id, .. } => write_failure(
            output,
            id,
            "set_permissions",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::ExportHtml { id, output_path } => {
            write_export_html_response(output, id, output_path.as_deref(), session_reader)
        }
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            queue_updates.emit_if_changed(output, true)?;
            write_response(
                output,
                RpcResponse::success(
                    id,
                    "clear_queue",
                    Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
                ),
            )
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            queue.set_steering_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_steering_mode", None))
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            queue.set_follow_up_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_follow_up_mode", None))
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            pending_switch.request_thinking(core_thinking_selection(level));
            write_record(
                output,
                &RpcOutputRecord::Event(thinking_level_changed_event(level)),
            )?;
            write_response(output, RpcResponse::success(id, "set_thinking_level", None))
        }
        RpcCommand::CycleThinkingLevel { id } => {
            pending_switch.request_thinking_cycle();
            write_response(
                output,
                RpcResponse::success(id, "cycle_thinking_level", None),
            )
        }
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
            fast,
        } => match pending_switch.request_model_with_speed(
            &provider,
            &model_id,
            vanora_core::ModelSpeed::from_fast(fast.unwrap_or_default()),
        ) {
            Ok(mut model) => {
                model["pending"] = json!(true);
                write_response(output, RpcResponse::success(id, "set_model", Some(model)))
            }
            Err(error) => write_failure(output, id, "set_model", format!("{error:#}")),
        },
        RpcCommand::CycleModel { id, direction } => {
            pending_switch.request_model_cycle(core_cycle_direction(direction));
            write_response(
                output,
                RpcResponse::success(id, "cycle_model", Some(json!({ "pending": true }))),
            )
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => write_response(
            output,
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            pending_switch.request_auto_compaction(enabled);
            write_response(
                output,
                RpcResponse::success(id, "set_auto_compaction", None),
            )
        }
        RpcCommand::SetImageAutoResize {
            id,
            enabled,
            save_default,
        } => write_image_auto_resize_response(
            output,
            session_reader.map(SessionReadHandle::image_auto_resize),
            id,
            enabled,
            save_default,
        ),
        RpcCommand::SetAutoRetry { id, enabled } => {
            pending_switch.request_auto_retry(enabled);
            write_response(output, RpcResponse::success(id, "set_auto_retry", None))
        }
        RpcCommand::Compact {
            id,
            custom_instructions,
        } => {
            if pending_new_session.is_some() {
                return write_failure(
                    output,
                    id,
                    "compact",
                    "cannot compact while a new session is pending",
                );
            }
            if pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "compact",
                    "a manual compaction is already pending",
                );
            }
            *pending_manual_compaction = Some(PendingManualCompaction {
                id,
                custom_instructions,
            });
            cancellation.cancel();
            close_pending_interactions(pending, output, false)
        }
        RpcCommand::NewSession { id, parent_session } => {
            if pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "new_session",
                    "cannot start a new session while a manual compaction is pending",
                );
            }
            if pending_session_switch.is_some() {
                return write_failure(
                    output,
                    id,
                    "new_session",
                    "cannot start a new session while a session switch is pending",
                );
            }
            match reserve_pending_new_session(pending_new_session, id.clone(), parent_session) {
                Ok(()) => Ok(()),
                Err(()) => write_failure(
                    output,
                    id,
                    "new_session",
                    "a new session is already pending; retry after it starts",
                ),
            }
        }
        RpcCommand::SwitchSession { id, session_path } => {
            if pending_new_session.is_some() || pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "switch_session",
                    "cannot switch sessions while another session change is pending",
                );
            }
            if pending_session_switch.is_some() {
                return write_failure(
                    output,
                    id,
                    "switch_session",
                    "a session switch is already pending; retry after it settles",
                );
            }
            match resolve_switch_target(&session_path) {
                Ok(target) => {
                    *pending_session_switch = Some(PendingSwitchSession { id, target });
                    cancellation.cancel();
                    close_pending_interactions(pending, output, false)
                }
                Err(error) => write_failure(output, id, "switch_session", format!("{error:#}")),
            }
        }
        RpcCommand::Fork { id, .. } => {
            write_failure(output, id, "fork", "fork requires an idle agent session")
        }
        RpcCommand::Clone { id } => {
            write_failure(output, id, "clone", "clone requires an idle agent session")
        }
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetHtmlPreview { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => write_response(
            output,
            session_read_response(
                &command,
                session_reader,
                queue,
                SessionReadOptions {
                    active_model: model_snapshot.active_model(),
                    permission_preset,
                    permission,
                    ..SessionReadOptions::default()
                },
            )
            .expect("matched session read command"),
        ),
    }
}

#[derive(Default)]
struct SessionReadOptions {
    is_compacting: bool,
    active_model: Option<serde_json::Value>,
    context_usage: Option<serde_json::Value>,
    permission_preset: Option<RpcPermissionPreset>,
    permission: Option<PermissionSettings>,
}

fn session_read_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    options: SessionReadOptions,
) -> Option<RpcResponse> {
    let SessionReadOptions {
        is_compacting,
        active_model,
        context_usage,
        permission_preset,
        permission,
    } = options;
    let is_compacting = is_compacting || reader.is_some_and(SessionReadHandle::is_compacting);
    let (id, command_name, result) = match command {
        RpcCommand::GetCommands { id } => (
            id.clone(),
            "get_commands",
            Ok(queue.prompt_command_metadata(true)),
        ),
        RpcCommand::GetState { id } => {
            let session_file = reader
                .and_then(SessionReadHandle::session_file)
                .map(|path| path.to_string_lossy().into_owned());
            (
                id.clone(),
                "get_state",
                session_read_with_handle(reader, |reader| {
                    let snapshot = reader.load_state()?;
                    let queue = queue.snapshot();
                    let is_busy =
                        queue.running || !queue.steering.is_empty() || !queue.follow_up.is_empty();
                    let pending_message_count =
                        queue.steering.len().saturating_add(queue.follow_up.len());
                    let model = active_model.or(snapshot.model);
                    let thinking_level =
                        rpc_effective_thinking_level(snapshot.thinking_selection, model.as_ref());
                    Ok(serde_json::to_value(JsonlRpcSessionState {
                        model,
                        thinking_level,
                        is_streaming: queue.streaming,
                        is_compacting,
                        steering_mode: rpc_queue_mode(queue.steering_mode),
                        follow_up_mode: rpc_queue_mode(queue.follow_up_mode),
                        session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
                        session_file,
                        session_name: snapshot.session_name.clone(),
                        auto_compaction_enabled: snapshot.auto_compaction_enabled,
                        message_count: snapshot.message_count,
                        pending_message_count,
                        is_busy,
                        auto_retry_enabled: snapshot.auto_retry_enabled,
                        auto_resize_images: reader.image_auto_resize().enabled(),
                        goal: snapshot.goal,
                        todos: snapshot.todos,
                        permission_preset,
                        permission,
                    })?)
                }),
            )
        }
        _ => {
            return session_history_response(
                command,
                reader,
                context_usage,
                SessionHistoryFormat::PiJsonl,
            );
        }
    };
    Some(match result {
        Ok(data) => RpcResponse::success(id, command_name, Some(data)),
        Err(error) => RpcResponse::failure(id, command_name, format!("{error:#}")),
    })
}

fn session_read_with_handle(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(&SessionReadHandle) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader = reader.ok_or_else(|| anyhow::anyhow!("session history is unavailable"))?;
    build(reader)
}

/// Format Unix milliseconds as JavaScript Date.toISOString() does, which is
/// Pi's SessionEntry timestamp representation. Values outside the JavaScript
/// Date range stay in the original Vanora shape.
pub(super) fn pi_iso_timestamp(timestamp_ms: u64) -> Option<String> {
    vanora_core::pi_iso_timestamp(timestamp_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_protocol::parse_input_record;

    #[test]
    fn permission_preset_rpc_values_map_to_core_presets() {
        for (rpc, core) in [
            (
                vanora_protocol::PermissionPreset::AskForApproval,
                vanora_core::permissions::PermissionPreset::AskForApproval,
            ),
            (
                vanora_protocol::PermissionPreset::ApproveForMe,
                vanora_core::permissions::PermissionPreset::ApproveForMe,
            ),
            (
                vanora_protocol::PermissionPreset::FullAccess,
                vanora_core::permissions::PermissionPreset::FullAccess,
            ),
            (
                vanora_protocol::PermissionPreset::ReadOnly,
                vanora_core::permissions::PermissionPreset::ReadOnly,
            ),
        ] {
            assert_eq!(core_permission_preset(rpc), core);
        }
    }

    #[test]
    fn preset_commands_reject_the_custom_label() {
        let error = permission_preset_from_command(vanora_protocol::PermissionPreset::Custom)
            .expect_err("custom carries no permission bundle");
        assert!(error.to_string().contains("set_permissions"), "{error}");
        assert_eq!(
            permission_preset_from_command(vanora_protocol::PermissionPreset::ReadOnly)
                .expect("a bundle preset maps"),
            vanora_core::permissions::PermissionPreset::ReadOnly
        );
    }

    #[test]
    fn compact_result_usage_uses_pi_token_names() {
        let value = compact_result_value(ManualCompactionResult {
            summary: Some("summary".to_owned()),
            tokens_before: 100,
            estimated_tokens_after: 20,
            first_kept_entry_id: None,
            retained_messages: 1,
            usage: Some(vanora_core::ProviderUsage {
                input_tokens: 100,
                output_tokens: 5,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
                total_tokens: 110,
                ..vanora_core::ProviderUsage::default()
            }),
        })
        .unwrap();
        assert_eq!(value["usage"]["input"], 100);
        assert_eq!(value["usage"]["output"], 5);
        assert_eq!(value["usage"]["cacheRead"], 3);
        assert_eq!(value["usage"]["cacheWrite"], 2);
        assert_eq!(value["usage"]["totalTokens"], 110);
        assert!(value["usage"].get("inputTokens").is_none());
    }

    #[test]
    fn unknown_commands_keep_their_request_id_and_name() {
        let line = br#"{"type": "set_theme", "id": "req-1"}"#;
        assert!(parse_input_record(line).is_err());
        assert_eq!(
            unknown_command_record(line),
            Some((Some("req-1".to_owned()), "set_theme".to_owned()))
        );
        assert!(!is_known_stdio_record_type("set_theme"));
        assert!(is_known_stdio_record_type("switch_session"));
        assert!(is_known_stdio_record_type("get_state"));
        assert!(is_known_stdio_record_type("computer_use_stop"));
        assert_eq!(
            unknown_command_record(br#"{"type": "switch_session", "id": "req-2"}"#),
            None,
            "a known command that fails to decode keeps the parse error"
        );
        assert_eq!(
            unknown_command_record(br#"{"type":"computer_use_stop","id":7}"#),
            None
        );
        assert_eq!(unknown_command_record(b"not json"), None);
    }

    #[test]
    fn switch_session_requires_a_camel_case_path() {
        let record = parse_input_record(
            br#"{"type": "switch_session", "id": "req-1", "sessionPath": "s.jsonl"}"#,
        )
        .unwrap();
        let RpcInputRecord::Command(RpcCommand::SwitchSession { id, session_path }) = record else {
            panic!("expected switch_session command");
        };
        assert_eq!(id.as_deref(), Some("req-1"));
        assert_eq!(session_path, "s.jsonl");

        assert!(
            parse_input_record(br#"{"type": "switch_session", "session_path": "s.jsonl"}"#)
                .is_err()
        );
    }

    #[tokio::test]
    async fn same_workspace_switch_preserves_web_search_settings_in_catalog() -> Result<()> {
        use vanora_core::{
            ProviderApi, ProviderRequestOptions, SessionMetadata,
            workspace_resources::WorkspaceResourceOptions, workspace_trust::WorkspaceTrustStore,
        };

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("workspace");
        let project = workspace.join(".vanora");
        let user = directory.path().join("user");
        std::fs::create_dir_all(&project)?;
        let trust = WorkspaceTrustStore::new(&user);
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let snapshot = store.create(SessionMetadata::new(json!({ "cwd": workspace })))?;
        let target = SwitchTarget {
            store,
            id: snapshot.id,
        };
        let payload = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&payload);
        let mut context = SessionSwitchContext {
            action_review_mode: None,
            config: RunConfig {
                provider: "anthropic".parse()?,
                api: Some(ProviderApi::AnthropicMessages),
                model: "claude-sonnet-4-6".into(),
                api_key: "test-key".into(),
                api_key_override: Some("test-key".into()),
                base_url_override: None,
                base_url: None,
                google_cloud_project: None,
                google_cloud_location: None,
                tool_dir: workspace,
                workspace_trusted: false,
                no_context_files: true,
                system_prompt: None,
                append_system_prompt: Vec::new(),
                agent_user_dir: user.join("agents"),
                agent_project_dir: project.join("agents"),
                request_options: ProviderRequestOptions {
                    on_payload: Some(Arc::new(move |body, _| {
                        *lock(&captured) = Some(body.clone());
                        Box::pin(async { bail!("catalog captured before sending") })
                    })),
                    ..Default::default()
                },
                thinking_selection: ThinkingSelection::Unspecified,
                permission_mode: Default::default(),
                permission_preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: None,
                tool_execution_mode: Default::default(),
                mcp: Default::default(),
                scoped_models: Vec::new(),
                auto_resize_images: true,
            },
            prompt_templates: Arc::default(),
            skill_catalog: Arc::default(),
            plugins: Arc::new(vanora_core::plugins::PluginManager::empty()),
            load_mcp: false,
            task_completion_notification_mode: Default::default(),
            session_search_enabled: false,
            workspace_resources: WorkspaceResourceOptions::new(user.clone()),
        };
        let off = r#"{"webSearch":{"enabled":false}}"#;
        let on = r#"{"webSearch":{"enabled":true}}"#;
        let env_disabled = std::env::var("VANORA_SEARCH_PROVIDER")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("disabled"));
        for (trusted, user_settings, project_settings, enabled) in [
            (true, "{}", off, false),
            (true, off, on, false),
            (false, off, "{}", false),
            (false, "{}", off, true),
        ] {
            trust.set(&context.config.tool_dir, trusted)?;
            context.config.workspace_trusted = trusted;
            std::fs::write(user.join("settings.json"), user_settings)?;
            std::fs::write(project.join("settings.json"), project_settings)?;

            let switched = prepare_switched_agent(&context, &target, Vec::new()).await?;
            // A side question carries the session's model catalog; the payload hook
            // captures it locally and stops before any provider request is sent.
            let error = switched
                .side_question_source()?
                .ask(
                    "What tools are available?",
                    &CancellationToken::new(),
                    &mut |_| {},
                )
                .await
                .expect_err("the payload hook stops the request");
            assert!(format!("{error:#}").contains("catalog captured before sending"));
            let body = lock(&payload).take().context("model request body")?;
            let description = body["tools"]
                .as_array()
                .context("model tools")?
                .iter()
                .find(|tool| tool["name"] == "tool_search")
                .and_then(|tool| tool["description"].as_str())
                .context("compact catalog advertises searchable tools")?;
            assert!(description.contains("web_fetch"));
            assert_eq!(
                description.contains("web_search"),
                enabled && !env_disabled,
                "trusted={trusted}, user settings={user_settings}, project settings={project_settings}"
            );
        }
        Ok(())
    }

    #[test]
    fn unspecified_thinking_uses_the_model_effective_level() {
        assert_eq!(
            rpc_effective_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": false}))
            ),
            RpcThinkingLevel::Off
        );
        assert_eq!(
            rpc_effective_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": true}))
            ),
            RpcThinkingLevel::Medium
        );
    }

    #[test]
    fn a_second_pending_new_session_is_rejected_without_losing_the_first() {
        let mut pending = None;
        reserve_pending_new_session(&mut pending, Some("first".to_owned()), None).unwrap();
        assert!(
            reserve_pending_new_session(&mut pending, Some("second".to_owned()), None).is_err()
        );
        assert_eq!(
            pending.as_ref().and_then(|pending| pending.id.as_deref()),
            Some("first")
        );
    }

    #[test]
    fn deferred_thinking_switch_emits_a_state_change_event() {
        assert_eq!(
            thinking_level_changed_event(RpcThinkingLevel::High),
            json!({"type": "thinking_level_changed", "level": "high"})
        );
    }

    #[tokio::test]
    async fn wrong_kind_leaves_stdio_interaction_pending() {
        let (client, mut receiver) = vanora_core::InteractionClient::channel();
        let waiting = tokio::spawn(async move {
            client
                .request(vanora_protocol::InteractionKind::Question {
                    question: "Continue?".to_owned(),
                    choices: vec!["yes".to_owned()],
                    questions: Vec::new(),
                    target: None,
                })
                .await
        });
        let InteractionEvent::Request(request) = receiver.recv().await.unwrap() else {
            panic!("expected an interaction request");
        };
        let id = request.id();
        let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
        lock(&pending).requests.insert(id, request);
        let output = Arc::new(Mutex::new(io::stdout()));

        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Permission(vanora_protocol::PermissionDecision::Deny),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::WrongKind
        );

        let request = lock(&pending).requests.remove(&id).unwrap();
        let answer = InteractionResponse::Answer("yes".to_owned());
        request.respond(answer.clone()).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap(), answer);
        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Answer("yes".to_owned()),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::NotPending
        );
    }

    #[test]
    fn apply_permission_settings_preserves_axes_for_custom_preset() {
        let initial = vanora_core::permissions::PermissionAxes {
            sandbox_mode: vanora_core::permissions::SandboxMode::ReadOnly,
            approval: vanora_core::permissions::ApprovalPolicy::Never,
            auto_review: false,
        };
        let updated = updated_permission_axes(
            initial,
            Some(vanora_protocol::PermissionPreset::Custom),
            None,
            None,
            Some(true),
        );
        assert_eq!(updated.sandbox_mode, initial.sandbox_mode);
        assert_eq!(updated.approval, initial.approval);
        assert!(updated.auto_review);
    }
}
