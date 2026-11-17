//! Pi-style stdio JSONL frontend for the shared Vanora session runtime.

use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use tokio::sync::mpsc;
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentQueueSnapshot, AgentSession, BashControlHandle,
    BashExecutionResult, ImageContent, InteractionIdAllocator,
    InteractionKind as CoreInteractionKind, InteractionReceiver, InteractionRequest,
    InteractionResponse as CoreInteractionResponse, ManualCompactionResult, PromptBehavior,
    QueueMode, RawImageContent, RetryControlHandle, SessionForkPosition, SessionNameHandle,
    SessionReadHandle, SessionReadSnapshot, ThinkingLevel, ThinkingSelection, parse_image_contents,
};
use vanora_protocol::{
    CompactResult, ForkMessage, GetEntriesResult, GetForkMessagesResult,
    GetLastAssistantTextResult, GetMessagesResult, GetSessionStatsResult, GetTreeResult,
    InteractionKind, InteractionRequestMessage, InteractionRequestType, InteractionResolvedMessage,
    InteractionResolvedType, InteractionResponseMessage, RpcBashExecutionHandle, RpcCommand,
    RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse, RpcThinkingLevel,
    SessionStatsTokens, StreamingBehavior, parse_input_record, serialize_jsonl_record,
};

use crate::json_events::PiJsonEventMapper;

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
    #[serde(skip_serializing_if = "Option::is_none")]
    session_name: Option<String>,
    auto_compaction_enabled: bool,
    message_count: usize,
    pending_message_count: usize,
    // Vanora-specific state extensions retained for existing clients.
    is_busy: bool,
    auto_retry_enabled: bool,
    goal: serde_json::Value,
    todos: serde_json::Value,
}

#[derive(Default)]
struct PendingInteractionState {
    closed: bool,
    requests: HashMap<u64, InteractionRequest>,
}

enum InputRecord {
    Record(RpcInputRecord),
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

fn write_failure(
    output: &Output,
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> Result<()> {
    write_response(output, RpcResponse::failure(id, command, error))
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

fn spawn_input_reader(sender: mpsc::UnboundedSender<InputRecord>) {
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
                Ok(LimitedLine::Complete) => match parse_input_record(&line) {
                    Ok(record) => {
                        if sender.send(InputRecord::Record(record)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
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

fn to_protocol_interaction(kind: &CoreInteractionKind) -> InteractionKind {
    match kind {
        CoreInteractionKind::Question { question, choices } => InteractionKind::Question {
            question: question.clone(),
            choices: choices.clone(),
        },
        CoreInteractionKind::Permission { tool_name, input } => InteractionKind::Permission {
            tool_name: tool_name.clone(),
            input: input.clone(),
        },
    }
}

fn spawn_interaction_writer(
    mut receiver: InteractionReceiver,
    output: Output,
    pending: PendingInteractions,
) {
    tokio::spawn(async move {
        while let Some(request) = receiver.recv().await {
            let id = request.id();
            let kind = to_protocol_interaction(request.kind());
            let mut state = lock(&pending);
            if state.closed {
                continue;
            }
            state.requests.insert(id, request);
            let record = RpcOutputRecord::InteractionRequest(InteractionRequestMessage {
                message_type: InteractionRequestType::Request,
                id,
                kind,
            });
            if let Err(error) = write_record(&output, &record) {
                state.requests.remove(&id);
                eprintln!("vanora: could not write RPC interaction: {error:#}");
                return;
            }
        }
    });
}

fn handle_interaction_response(
    message: InteractionResponseMessage,
    pending: &PendingInteractions,
    output: &Output,
) -> Result<()> {
    let request = lock(pending).requests.remove(&message.id);
    if let Some(request) = request {
        let response = match message.response {
            vanora_protocol::InteractionResponse::Answer(answer) => {
                CoreInteractionResponse::Answer(answer)
            }
            vanora_protocol::InteractionResponse::Permission(decision) => {
                CoreInteractionResponse::Permission(match decision {
                    vanora_protocol::PermissionDecision::AllowOnce => {
                        vanora_core::PermissionDecision::AllowOnce
                    }
                    vanora_protocol::PermissionDecision::AllowSession => {
                        vanora_core::PermissionDecision::AllowSession
                    }
                    vanora_protocol::PermissionDecision::Deny => {
                        vanora_core::PermissionDecision::Deny
                    }
                })
            }
        };
        if let Err(error) = request.respond(response) {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
        }
        write_record(
            output,
            &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id: message.id,
            }),
        )?;
    }
    Ok(())
}

fn close_pending_interactions(pending: &PendingInteractions, output: &Output) -> Result<()> {
    let ids = {
        let mut state = lock(pending);
        state.closed = true;
        let ids = state.requests.keys().copied().collect::<Vec<_>>();
        state.requests.clear();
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

fn rpc_thinking_level(selection: ThinkingSelection) -> Option<RpcThinkingLevel> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some(RpcThinkingLevel::Off),
        ThinkingSelection::Level(ThinkingLevel::Minimal) => Some(RpcThinkingLevel::Minimal),
        ThinkingSelection::Level(ThinkingLevel::Low) => Some(RpcThinkingLevel::Low),
        ThinkingSelection::Level(ThinkingLevel::Medium) => Some(RpcThinkingLevel::Medium),
        ThinkingSelection::Level(ThinkingLevel::High) => Some(RpcThinkingLevel::High),
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => Some(RpcThinkingLevel::Xhigh),
        ThinkingSelection::Level(ThinkingLevel::Max) => Some(RpcThinkingLevel::Max),
    }
}

fn respond_new_session(
    agent: &mut AgentSession,
    output: &Output,
    id: Option<String>,
    parent_session: Option<String>,
) -> Result<()> {
    match agent.new_session(parent_session.as_deref()) {
        Ok(_) => write_response(
            output,
            RpcResponse::success(
                id,
                "new_session",
                Some(serde_json::to_value(vanora_protocol::NewSessionResult {
                    cancelled: false,
                    session_id: agent.session_id().map(|session_id| session_id.to_string()),
                })?),
            ),
        ),
        Err(error) => write_failure(output, id, "new_session", format!("{error:#}")),
    }
}

/// Run one headless JSONL RPC process over stdin/stdout.
pub async fn run(agent: &mut AgentSession) -> Result<()> {
    let queue = agent.queue_handle();
    let retry_control = agent.retry_control_handle();
    let bash_control = agent.bash_control_handle();
    let bash_executor = agent.rpc_bash_execution_handle();
    let session_name = agent.session_name_control_handle();
    let mut session_reader = agent.session_read_handle();
    let output = Arc::new(Mutex::new(io::stdout()));
    let (input_sender, mut input_receiver) = mpsc::unbounded_channel();
    spawn_input_reader(input_sender.clone());
    // Keep IDs unique across prompts so a delayed reply cannot target a newer request.
    let interaction_ids = InteractionIdAllocator::new();

    loop {
        match input_receiver.recv().await {
            Some(InputRecord::Record(RpcInputRecord::InteractionResponse(_))) => {}
            Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                if let RpcCommand::Compact {
                    id,
                    custom_instructions,
                } = command
                {
                    if run_compact(
                        agent,
                        &queue,
                        id,
                        custom_instructions,
                        &output,
                        session_reader.as_ref(),
                        &session_name,
                        &bash_control,
                        bash_executor.clone(),
                        input_sender.clone(),
                        &mut input_receiver,
                    )
                    .await?
                    {
                        break;
                    }
                    session_reader = agent.session_read_handle();
                    flush_rpc_bash_results(agent, &output)?;
                } else if let RpcCommand::Bash {
                    id,
                    command,
                    exclude_from_context,
                } = command
                {
                    spawn_rpc_bash(
                        bash_executor.clone(),
                        input_sender.clone(),
                        Arc::clone(&output),
                        id,
                        command,
                        exclude_from_context,
                    );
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
                    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
                    let (interaction_client, interaction_receiver) =
                        vanora_core::InteractionClient::channel_with_allocator(
                            interaction_ids.clone(),
                        );
                    agent.set_interaction_client(interaction_client);
                    spawn_interaction_writer(
                        interaction_receiver,
                        Arc::clone(&output),
                        Arc::clone(&pending),
                    );
                    let prompt_result = run_prompt(
                        agent,
                        queue.clone(),
                        message,
                        images,
                        id,
                        Arc::clone(&output),
                        Arc::clone(&pending),
                        session_reader.clone(),
                        retry_control.clone(),
                        session_name.clone(),
                        bash_control.clone(),
                        bash_executor.clone(),
                        input_sender.clone(),
                        &mut input_receiver,
                    )
                    .await;
                    close_pending_interactions(&pending, &output)?;
                    agent.clear_interaction_client();
                    let (eof, new_session) = prompt_result?;
                    if let Some(new_session) = new_session {
                        respond_new_session(
                            agent,
                            &output,
                            new_session.id,
                            new_session.parent_session,
                        )?;
                    }
                    if eof {
                        break;
                    }
                    flush_rpc_bash_results(agent, &output)?;
                    session_reader = agent.session_read_handle();
                } else {
                    handle_idle_command(command, agent, &queue, &output).await?;
                    session_reader = agent.session_read_handle();
                }
            }
            Some(InputRecord::BashFinished { id, result }) => {
                flush_rpc_bash_results(agent, &output)?;
                write_bash_result(&output, id, result)?;
                session_reader = agent.session_read_handle();
            }
            Some(InputRecord::ParseError(error)) => {
                write_failure(
                    &output,
                    None,
                    "parse",
                    format!("failed to parse command: {error}"),
                )?;
            }
            Some(InputRecord::ReadError(error)) => {
                write_failure(
                    &output,
                    None,
                    "input",
                    format!("could not read stdin: {error}"),
                )?;
                break;
            }
            Some(InputRecord::Eof) | None => break,
        }
    }

    queue.abort();
    queue.wait_for_idle().await;
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
    flush_rpc_bash_results(agent, &output)?;
    while let Ok(record) = input_receiver.try_recv() {
        if let InputRecord::BashFinished { id, result } = record {
            write_bash_result(&output, id, result)?;
        }
    }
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

fn flush_rpc_bash_results(agent: &mut AgentSession, output: &Output) -> Result<()> {
    let mut event_mapper = PiJsonEventMapper::default();
    let mut sink = |event: AgentEvent| -> Result<()> {
        for value in event_mapper.map(event)? {
            write_record(output, &RpcOutputRecord::Event(value))?;
        }
        Ok(())
    };
    agent.flush_rpc_bash_results(&mut sink)?;
    Ok(())
}

async fn run_compact(
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    id: Option<String>,
    custom_instructions: Option<String>,
    output: &Output,
    session_reader: Option<&SessionReadHandle>,
    session_name: &SessionNameHandle,
    bash_control: &BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &mut mpsc::UnboundedReceiver<InputRecord>,
) -> Result<bool> {
    let compact_future = agent.compact(custom_instructions.as_deref());
    tokio::pin!(compact_future);
    let mut abort_ids = Vec::new();
    let mut eof = false;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut compact_future => break result,
            input_record = input.recv(), if !eof => {
                match input_record {
                    Some(InputRecord::Record(RpcInputRecord::InteractionResponse(_))) => {}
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
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::SetSessionName { id, name }))) => {
                        match session_name.set(&name) {
                            Ok(()) => write_response(output, RpcResponse::success(id, "set_session_name", None))?,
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
                        | RpcCommand::GetLastAssistantText { .. }
                        | RpcCommand::GetSessionStats { .. }
                        | RpcCommand::GetCommands { .. }
                    )))) => {
                        let response = session_read_response(
                            &command,
                            session_reader,
                            Some(&queue.snapshot()),
                            true,
                        ).expect("matched session read command");
                        write_response(output, response)?;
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
    let usage = result.usage.map(|usage| {
        json!({
            "inputTokens": usage.input_tokens,
            "outputTokens": usage.output_tokens,
            "cacheReadTokens": usage.cache_read_tokens,
            "cacheWriteTokens": usage.cache_write_tokens,
            "totalTokens": usage.total_tokens,
            "cost": usage.cost,
            "cacheWrite1hTokens": usage.cache_write_1h_tokens,
            "reasoningTokens": usage.reasoning_tokens,
        })
    });
    Ok(serde_json::to_value(CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        retained_messages: result.retained_messages,
        usage,
    })?)
}

async fn handle_idle_command(
    command: RpcCommand,
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    output: &Output,
) -> Result<()> {
    match command {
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
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "steer", Some(data)))
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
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
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "follow_up", Some(data)))
        }
        RpcCommand::Abort { id } => {
            queue.abort();
            write_response(output, RpcResponse::success(id, "abort", None))
        }
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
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
            match agent.set_thinking_selection(core_thinking_selection(level)) {
                Ok(()) => {
                    write_response(output, RpcResponse::success(id, "set_thinking_level", None))
                }
                Err(error) => write_failure(output, id, "set_thinking_level", format!("{error:#}")),
            }
        }
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
        } => match agent.set_model(&provider, &model_id).await {
            Ok(model) => write_response(output, RpcResponse::success(id, "set_model", Some(model))),
            Err(error) => write_failure(output, id, "set_model", format!("{error:#}")),
        },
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
            Ok(()) => write_response(output, RpcResponse::success(id, "set_session_name", None)),
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            let reader = agent.session_read_handle();
            write_export_html_response(output, id, output_path.as_deref(), reader.as_ref())
        }
        RpcCommand::GetCommands { id } => write_response(
            output,
            RpcResponse::success(id, "get_commands", Some(json!({ "commands": [] }))),
        ),
        RpcCommand::NewSession { id, parent_session } => {
            respond_new_session(agent, output, id, parent_session)
        }
        RpcCommand::Fork { id, entry_id } => {
            let entry_id = match entry_id.parse::<vanora_core::EntryId>() {
                Ok(entry_id) => entry_id,
                Err(error) => return write_failure(output, id, "fork", error.to_string()),
            };
            match agent.fork_session(Some(entry_id), SessionForkPosition::Before) {
                Ok(result) => {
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
        RpcCommand::Clone { id } => match agent.fork_session(None, SessionForkPosition::At) {
            Ok(result) => write_response(
                output,
                RpcResponse::success(
                    id,
                    "clone",
                    Some(json!({
                        "cancelled": false,
                        "sessionId": result.session_id.to_string(),
                    })),
                ),
            ),
            Err(error) => write_failure(output, id, "clone", format!("{error:#}")),
        },
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }) => write_response(
            output,
            session_read_response(
                &command,
                agent.session_read_handle().as_ref(),
                Some(&queue.snapshot()),
                false,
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

async fn run_prompt(
    agent: &mut AgentSession,
    queue: AgentQueueHandle,
    prompt: String,
    images: Vec<RawImageContent>,
    id: Option<String>,
    output: Output,
    pending: PendingInteractions,
    session_reader: Option<SessionReadHandle>,
    retry_control: RetryControlHandle,
    session_name: SessionNameHandle,
    bash_control: BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &mut mpsc::UnboundedReceiver<InputRecord>,
) -> Result<(bool, Option<PendingNewSession>)> {
    let (result, accepted, eof, new_session) = {
        let mut accepted = false;
        let mut eof = false;
        let mut new_session = None;
        let prompt_id = id.clone();
        let mut event_mapper = PiJsonEventMapper::default();
        let mut sink = |event: AgentEvent| -> Result<()> {
            if !accepted && matches!(&event, AgentEvent::AgentStart) {
                write_response(
                    &output,
                    RpcResponse::success(
                        prompt_id.clone(),
                        "prompt",
                        Some(json!({ "disposition": "started" })),
                    ),
                )?;
                accepted = true;
            }
            for value in event_mapper.map(event)? {
                write_record(&output, &RpcOutputRecord::Event(value))?;
            }
            Ok(())
        };

        let result = {
            let prompt_future = agent.prompt_with_raw_images(prompt, images, &mut sink);
            tokio::pin!(prompt_future);
            let mut input_closed = false;
            loop {
                tokio::select! {
                    biased;
                    result = &mut prompt_future => break result,
                    next = input.recv(), if !input_closed => {
                        match next {
                            Some(InputRecord::Record(RpcInputRecord::InteractionResponse(message))) => {
                                handle_interaction_response(message, &pending, &output)?;
                            }
                            Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                                let is_new_session = matches!(&command, RpcCommand::NewSession { .. });
                                handle_running_command(
                                    command,
                                    &queue,
                                    &output,
                                    &pending,
                                    session_reader.as_ref(),
                                    &retry_control,
                                    &session_name,
                                    &bash_control,
                                    &bash_executor,
                                    &input_sender,
                                    &mut new_session,
                                ).await?;
                                if is_new_session {
                                    queue.abort();
                                    close_pending_interactions(&pending, &output)?;
                                    input_closed = true;
                                }
                            }
                            Some(InputRecord::BashFinished { id, result }) => {
                                write_bash_result(&output, id, result)?;
                            }
                            Some(InputRecord::ParseError(error)) => {
                                write_failure(&output, None, "parse", format!("failed to parse command: {error}"))?;
                            }
                            Some(InputRecord::ReadError(error)) => {
                                queue.abort();
                                close_pending_interactions(&pending, &output)?;
                                write_failure(&output, None, "input", format!("could not read stdin: {error}"))?;
                                eof = true;
                                input_closed = true;
                            }
                            Some(InputRecord::Eof) | None => {
                                queue.abort();
                                close_pending_interactions(&pending, &output)?;
                                eof = true;
                                input_closed = true;
                            }
                        }
                    }
                }
            }
        };
        drop(sink);
        (result, accepted, eof, new_session)
    };

    if !accepted {
        match &result {
            Ok(()) => write_response(
                &output,
                RpcResponse::success(id, "prompt", Some(json!({ "disposition": "started" }))),
            )?,
            Err(error) => write_failure(&output, id, "prompt", format!("{error:#}"))?,
        }
    }
    Ok((eof, new_session))
}

async fn handle_running_command(
    command: RpcCommand,
    queue: &AgentQueueHandle,
    output: &Output,
    pending: &PendingInteractions,
    session_reader: Option<&SessionReadHandle>,
    retry_control: &RetryControlHandle,
    session_name: &SessionNameHandle,
    bash_control: &BashControlHandle,
    bash_executor: &RpcBashExecutionHandle,
    input_sender: &mpsc::UnboundedSender<InputRecord>,
    pending_new_session: &mut Option<PendingNewSession>,
) -> Result<()> {
    match command {
        RpcCommand::Prompt {
            id,
            message,
            images,
            streaming_behavior,
        } => {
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
                Ok(disposition) => write_response(
                    output,
                    RpcResponse::success(id, "prompt", Some(json!({ "disposition": disposition }))),
                ),
                Err(error) => write_failure(output, id, "prompt", format!("{error:#}")),
            }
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
            write_response(
                output,
                RpcResponse::success(id, "steer", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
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
            write_response(
                output,
                RpcResponse::success(id, "follow_up", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::Abort { id } => {
            queue.abort();
            close_pending_interactions(pending, output)?;
            let queue = queue.clone();
            let output = Arc::clone(output);
            tokio::spawn(async move {
                queue.wait_for_idle().await;
                if let Err(error) = write_response(&output, RpcResponse::success(id, "abort", None))
                {
                    eprintln!("vanora: could not write abort response: {error:#}");
                }
            });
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
            Ok(()) => write_response(output, RpcResponse::success(id, "set_session_name", None)),
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            write_export_html_response(output, id, output_path.as_deref(), session_reader)
        }
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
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
        RpcCommand::SetThinkingLevel { id, .. } => write_failure(
            output,
            id,
            "set_thinking_level",
            "cannot set thinking level while the session is running; retry after it settles",
        ),
        RpcCommand::SetModel { id, .. } => write_failure(
            output,
            id,
            "set_model",
            "cannot set model while the session is running; retry after it settles",
        ),
        RpcCommand::SetAutoCompaction { id, .. } => write_failure(
            output,
            id,
            "set_auto_compaction",
            "cannot set auto compaction while the session is running; retry after it settles",
        ),
        RpcCommand::SetAutoRetry { id, .. } => write_failure(
            output,
            id,
            "set_auto_retry",
            "cannot set auto retry while the session is running; retry after it settles",
        ),
        RpcCommand::Compact { id, .. } => write_failure(
            output,
            id,
            "compact",
            "cannot compact while the session is running; retry after it settles",
        ),
        RpcCommand::NewSession { id, parent_session } => {
            *pending_new_session = Some(PendingNewSession { id, parent_session });
            Ok(())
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
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => write_response(
            output,
            session_read_response(&command, session_reader, Some(&queue.snapshot()), false)
                .expect("matched session read command"),
        ),
        unsupported => write_failure(
            output,
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ),
    }
}

fn session_read_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    queue: Option<&AgentQueueSnapshot>,
    is_compacting: bool,
) -> Option<RpcResponse> {
    let (id, command_name, result) = match command {
        RpcCommand::GetCommands { id } => {
            (id.clone(), "get_commands", Ok(json!({ "commands": [] })))
        }
        RpcCommand::GetState { id } => (
            id.clone(),
            "get_state",
            session_read_value(reader, |snapshot| {
                let is_busy = queue.is_some_and(|queue| {
                    queue.running || !queue.steering.is_empty() || !queue.follow_up.is_empty()
                });
                let pending_message_count = queue.map_or(0, |queue| {
                    queue.steering.len().saturating_add(queue.follow_up.len())
                });
                Ok(serde_json::to_value(JsonlRpcSessionState {
                    model: snapshot.model,
                    thinking_level: rpc_thinking_level(snapshot.thinking_selection)
                        .unwrap_or(RpcThinkingLevel::Medium),
                    is_streaming: queue.is_some_and(|queue| queue.running) && !is_compacting,
                    is_compacting,
                    steering_mode: queue
                        .map(|queue| rpc_queue_mode(queue.steering_mode))
                        .unwrap_or(RpcQueueMode::OneAtATime),
                    follow_up_mode: queue
                        .map(|queue| rpc_queue_mode(queue.follow_up_mode))
                        .unwrap_or(RpcQueueMode::OneAtATime),
                    session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
                    session_name: snapshot.session_name.clone(),
                    auto_compaction_enabled: snapshot.auto_compaction_enabled,
                    message_count: snapshot.message_count,
                    pending_message_count,
                    is_busy,
                    auto_retry_enabled: snapshot.auto_retry_enabled,
                    goal: snapshot.goal,
                    todos: snapshot.todos,
                })?)
            }),
        ),
        RpcCommand::GetMessages { id } => (
            id.clone(),
            "get_messages",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetMessagesResult {
                    messages: snapshot.messages,
                })?)
            }),
        ),
        RpcCommand::GetForkMessages { id } => (
            id.clone(),
            "get_fork_messages",
            session_read_value(reader, |snapshot| {
                let messages = snapshot
                    .fork_messages
                    .into_iter()
                    .map(serde_json::from_value::<ForkMessage>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(serde_json::to_value(GetForkMessagesResult { messages })?)
            }),
        ),
        RpcCommand::GetEntries { id, since } => (
            id.clone(),
            "get_entries",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetEntriesResult {
                    entries: snapshot.entries_since(since.as_deref())?,
                    leaf_id: snapshot.active_leaf,
                })?)
            }),
        ),
        RpcCommand::GetTree { id } => (
            id.clone(),
            "get_tree",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetTreeResult {
                    tree: snapshot.tree,
                    leaf_id: snapshot.active_leaf,
                })?)
            }),
        ),
        RpcCommand::GetLastAssistantText { id } => (
            id.clone(),
            "get_last_assistant_text",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetLastAssistantTextResult {
                    text: snapshot.last_assistant_text,
                })?)
            }),
        ),
        RpcCommand::GetSessionStats { id } => (
            id.clone(),
            "get_session_stats",
            session_read_value(reader, |snapshot| {
                let stats = snapshot.stats;
                Ok(serde_json::to_value(GetSessionStatsResult {
                    session_file: stats.session_file,
                    session_id: stats.session_id,
                    user_messages: stats.user_messages,
                    assistant_messages: stats.assistant_messages,
                    tool_calls: stats.tool_calls,
                    tool_results: stats.tool_results,
                    total_messages: stats.total_messages,
                    tokens: SessionStatsTokens {
                        input: stats.tokens.input,
                        output: stats.tokens.output,
                        cache_read: stats.tokens.cache_read,
                        cache_write: stats.tokens.cache_write,
                        total: stats.tokens.total,
                    },
                    cost: stats.cost,
                    context_usage: stats.context_usage,
                })?)
            }),
        ),
        _ => return None,
    };
    Some(match result {
        Ok(data) => RpcResponse::success(id, command_name, Some(data)),
        Err(error) => RpcResponse::failure(id, command_name, format!("{error:#}")),
    })
}

fn session_read_value(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(SessionReadSnapshot) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader = reader.ok_or_else(|| anyhow::anyhow!("session history is unavailable"))?;
    build(reader.load()?)
}
