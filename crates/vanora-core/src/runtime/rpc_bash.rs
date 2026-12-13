//! Direct JSONL RPC bash execution: abort control, the cloneable execution
//! handle, and recording completed results in the conversation.

use super::*;

#[derive(Default)]
pub(crate) struct BashControlState {
    pub(crate) next_id: u64,
    pub(crate) active: HashMap<u64, CancellationToken>,
    pub(crate) completed: VecDeque<PendingRpcBashResult>,
}

/// Cloneable control for aborting direct RPC bash commands.
#[derive(Clone)]
pub struct BashControlHandle {
    pub(crate) state: Arc<Mutex<BashControlState>>,
    pub(crate) active_count: watch::Sender<usize>,
}

impl BashControlHandle {
    pub(crate) fn begin_bash(&self) -> (u64, CancellationToken) {
        let token = CancellationToken::new();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = loop {
            state.next_id = state.next_id.wrapping_add(1).max(1);
            if !state.active.contains_key(&state.next_id) {
                break state.next_id;
            }
        };
        state.active.insert(id, token.clone());
        self.active_count.send_replace(state.active.len());
        (id, token)
    }

    pub(crate) fn clear_bash(&self, id: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.remove(&id);
        self.active_count.send_replace(state.active.len());
    }

    pub(crate) fn queue_completed(
        &self,
        command: String,
        exclude_from_context: bool,
        result: BashExecutionResult,
    ) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .push_back(PendingRpcBashResult {
                command,
                exclude_from_context,
                result,
            });
    }

    pub(crate) fn take_completed(&self) -> Vec<PendingRpcBashResult> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .drain(..)
            .collect()
    }

    /// Abort every currently running direct bash command.
    pub fn abort_bash(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for token in state.active.values() {
            token.cancel();
        }
    }

    /// Wait until all direct bash commands have stopped.
    pub async fn wait_for_idle(&self) {
        let mut active_count = self.active_count.subscribe();
        loop {
            if *active_count.borrow_and_update() == 0 {
                return;
            }
            if active_count.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for BashControlHandle {
    fn default() -> Self {
        let (active_count, _) = watch::channel(0);
        Self {
            state: Arc::new(Mutex::new(BashControlState::default())),
            active_count,
        }
    }
}

pub(crate) struct BashControlGuard(pub(crate) BashControlHandle, pub(crate) u64);

impl Drop for BashControlGuard {
    fn drop(&mut self) {
        self.0.clear_bash(self.1);
    }
}

/// Output returned by a direct headless RPC bash command.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionResult {
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_error: Option<String>,
}

pub(crate) struct PendingRpcBashResult {
    pub(crate) command: String,
    pub(crate) exclude_from_context: bool,
    pub(crate) result: BashExecutionResult,
}

/// Cloneable executor for direct JSONL RPC bash commands. It can run shell
/// work while an agent request holds the mutable session, then queues the
/// completed result for the session's next safe transcript boundary.
#[derive(Clone)]
pub struct RpcBashExecutionHandle {
    pub(crate) tool_dir: PathBuf,
    pub(crate) command_executor: Arc<dyn ToolCommandExecutor>,
    pub(crate) control: BashControlHandle,
    pub(crate) permissions: SessionPermissions,
    pub(crate) allowed_tools: std::collections::HashSet<String>,
}

impl RpcBashExecutionHandle {
    /// Reserve a command synchronously before spawning it so shutdown and
    /// abort can observe it even if its future has not been polled yet.
    pub fn start(
        &self,
        command: impl Into<String>,
        exclude_from_context: bool,
    ) -> RpcBashExecutionTask {
        let (id, cancellation) = self.control.begin_bash();
        RpcBashExecutionTask {
            command: command.into(),
            exclude_from_context,
            tool_dir: self.tool_dir.clone(),
            command_executor: Arc::clone(&self.command_executor),
            control: self.control.clone(),
            permissions: self.permissions.clone(),
            allowed_tools: self.allowed_tools.clone(),
            cancellation,
            _guard: BashControlGuard(self.control.clone(), id),
        }
    }
}

/// One registered direct RPC bash command.
pub struct RpcBashExecutionTask {
    pub(crate) command: String,
    pub(crate) exclude_from_context: bool,
    pub(crate) tool_dir: PathBuf,
    pub(crate) command_executor: Arc<dyn ToolCommandExecutor>,
    pub(crate) control: BashControlHandle,
    pub(crate) permissions: SessionPermissions,
    pub(crate) allowed_tools: std::collections::HashSet<String>,
    pub(crate) cancellation: CancellationToken,
    pub(crate) _guard: BashControlGuard,
}

impl RpcBashExecutionTask {
    pub(crate) async fn run<F>(&self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        let call = crate::runtime::model::ToolCall {
            id: "rpc-bash".to_owned(),
            name: "bash".to_owned(),
            input: serde_json::json!({"command": self.command}),
            arguments_error: None,
        };
        let mut permissions = self.permissions.clone();
        let mut allowed_tools = self.allowed_tools.clone();
        // Direct Bash has no interactive approval exchange. Use the shared
        // rules and grants without silently accepting any new approval.
        tools::authorize(
            &call,
            &self.tool_dir,
            &mut permissions,
            None,
            &mut allowed_tools,
            &self.cancellation,
            None,
        )
        .await
        .map_err(|error| anyhow::anyhow!("direct bash is not permitted: {error:#}"))?;

        permissions
            .action_review
            .with_origin(crate::runtime::action_review::Origin::User)
            .preflight(&call, None, false, &self.cancellation)
            .await;

        tokio::select! {
            biased;
            _ = permissions.approval_lifetime.cancelled() => {
                bail!("the session's permission settings changed")
            }
            result = tools::run_rpc_bash(
                &self.command,
                &self.tool_dir,
                self.command_executor.as_ref(),
                &self.cancellation,
                on_output,
            ) => result,
        }
    }

    /// Execute a command, stream each observed output delta, and queue its
    /// result to be appended to the conversation at a safe boundary.
    pub async fn execute_and_record<F>(&self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        let result = self.run(on_output).await?;
        self.control.queue_completed(
            self.command.clone(),
            self.exclude_from_context,
            result.clone(),
        );
        Ok(result)
    }

    pub(crate) async fn execute<F>(self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        self.run(on_output).await
    }
}

pub(crate) fn persist_rpc_bash_result<F>(
    completed: PendingRpcBashResult,
    messages: &mut Vec<model::Message>,
    retry_excluded_messages: &mut std::collections::HashSet<usize>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let context_output = if completed.result.output.is_empty() {
        "(no output)"
    } else {
        &completed.result.output
    };
    let context_output = if let Some(path) = completed.result.full_output_path.as_deref() {
        format!("{context_output}\n\n[Full output: {path}]")
    } else if completed.result.truncated {
        match completed.result.full_output_error.as_deref() {
            Some(error) => {
                format!("{context_output}\n\n[Output truncated. Full output unavailable: {error}]")
            }
            None => format!("{context_output}\n\n[Output truncated. Full output unavailable]"),
        }
    } else {
        context_output.to_owned()
    };
    let message = model::Message::User(format!(
        "Ran `{}`\n```\n{context_output}\n```",
        completed.command
    ));
    let message_index = messages.len();
    let mut entry_data = serde_json::to_value(&message)?;
    if let Some(object) = entry_data.as_object_mut() {
        object.insert(model::RPC_BASH_ENTRY_FIELD.to_owned(), Value::Bool(true));
        // The model-facing text stays the synthetic user message; the TUI replays this block
        // instead of painting a user band when the session is restored.
        object.insert(
            RPC_BASH_DATA_FIELD.to_owned(),
            serde_json::json!({
                "command": completed.command,
                "output": completed.result.output,
                "exitCode": completed.result.exit_code,
                "cancelled": completed.result.cancelled,
                "truncated": completed.result.truncated,
                "fullOutputPath": completed.result.full_output_path,
                "fullOutputError": completed.result.full_output_error,
                "excludeFromContext": completed.exclude_from_context,
            }),
        );
    }
    let message_entry =
        append_session_entry_with_trigger(persistence, read_snapshot, "message", entry_data, true)?;
    messages.push(message.clone());
    if completed.exclude_from_context {
        append_session_entry(
            persistence,
            read_snapshot,
            "context_edit",
            serde_json::json!({
                "excludeEntryIds": [message_entry.id.to_string()],
                "reason": "rpc_bash_excluded",
            }),
        )?;
        retry_excluded_messages.insert(message_index);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    sink(AgentEvent::MessageEnd {
        message: message.pi_event_value(timestamp)?,
    })?;
    Ok(())
}

pub(crate) fn persist_completed_rpc_bash_results<F>(
    control: &BashControlHandle,
    messages: &mut Vec<model::Message>,
    retry_excluded_messages: &mut std::collections::HashSet<usize>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    sink: &mut F,
) -> Result<usize>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let completed = control.take_completed();
    let count = completed.len();
    for result in completed {
        persist_rpc_bash_result(
            result,
            messages,
            retry_excluded_messages,
            persistence,
            read_snapshot,
            sink,
        )?;
    }
    Ok(count)
}

impl AgentSession {
    /// Return cloneable control for aborting a currently running direct RPC
    /// bash command.
    pub fn bash_control_handle(&self) -> BashControlHandle {
        self.bash_control.clone()
    }

    /// Return a cloneable executor for direct RPC bash commands. Unlike the
    /// session methods, this handle can run while a prompt owns `&mut self`.
    pub fn rpc_bash_execution_handle(&self) -> RpcBashExecutionHandle {
        RpcBashExecutionHandle {
            tool_dir: self.tool_dir.clone(),
            command_executor: Arc::clone(&self.command_executor),
            control: self.bash_control.clone(),
            permissions: self.permission.clone(),
            allowed_tools: self.session_allowed_tools.clone(),
        }
    }

    /// Persist completed direct RPC bash results that finished while a
    /// frontend was using a cloneable execution handle.
    pub fn flush_rpc_bash_results<F>(&mut self, sink: &mut F) -> Result<usize>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let completed = self.bash_control.take_completed();
        let count = completed.len();
        for result in completed {
            self.record_rpc_bash_result(result, sink)?;
        }
        Ok(count)
    }

    pub(crate) fn record_rpc_bash_result<F>(
        &mut self,
        completed: PendingRpcBashResult,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        persist_rpc_bash_result(
            completed,
            &mut self.messages,
            &mut self.retry_excluded_messages,
            self.persistence.as_ref(),
            &self.read_snapshot,
            sink,
        )
    }

    /// Execute one direct RPC bash command, persist its result in the active
    /// conversation, and stream output chunks to the caller.
    pub async fn execute_bash_rpc<F, E>(
        &mut self,
        command: &str,
        exclude_from_context: bool,
        on_output: &mut F,
        sink: &mut E,
    ) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
        E: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let execution = self.rpc_bash_execution_handle();
        let result = execution
            .start(command.to_owned(), exclude_from_context)
            .execute(on_output)
            .await?;
        self.record_rpc_bash_result(
            PendingRpcBashResult {
                command: command.to_owned(),
                exclude_from_context,
                result: result.clone(),
            },
            sink,
        )?;
        Ok(result)
    }
}
