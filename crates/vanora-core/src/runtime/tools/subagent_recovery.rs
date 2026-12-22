//! Recover direct delegations on the first turn of a reopened parent session.

use super::*;
use crate::runtime::{
    model::Message,
    subagent_runtime::{SubagentRunCheckpoint, SubagentStepStatus},
};

// Foreground, workflow and background runs share a store. Only a successful
// background delegation on this branch authorizes automatic continuation.
fn background_assignment(messages: &[Message], reference: &str) -> Option<Value> {
    let (dispatch, _) = subagent_target(reference).ok()?;
    let mut assignment = None;
    let mut calls = &[][..];
    for message in messages {
        match message {
            Message::Assistant { tool_calls, .. } => calls = tool_calls,
            Message::ToolResult {
                id,
                replay: Some(result),
                is_error,
                ..
            } if matches!(result.tool_name.as_str(), "agent" | "tool_call") => {
                let Some(target) = result.details.as_ref().and_then(|d| d["taskId"].as_str())
                else {
                    continue;
                };
                if target != reference && target != dispatch {
                    continue;
                }
                // The transcript pairs both sides under the provider's original name.
                // Only an envelope targeting agent can establish a delegation.
                let call = calls
                    .iter()
                    .find(|call| call.id == *id && call.name == result.tool_name)?;
                let input = match call.name.as_str() {
                    "agent" => call.input.clone(),
                    "tool_call" if call.input["name"] == "agent" => {
                        crate::runtime::agent::deferred_tools::forwarded_arguments(&call.input)?
                    }
                    _ => continue,
                };
                if *is_error || input["background"] == false {
                    assignment = None;
                } else if input.get("resume").is_none() {
                    assignment = Some(input);
                }
            }
            _ => {}
        }
    }
    assignment
}

fn check_assignment(
    input: &Value,
    saved: &SubagentRunCheckpoint,
    selected: Option<usize>,
) -> Result<()> {
    let original = parse_subagent_invocation(input)?;
    if saved.invocation() != original.invocation {
        bail!("checkpoint differs from the original assignment");
    }
    for (index, step) in saved.steps.iter().enumerate() {
        if selected.is_some_and(|i| i != index)
            || saved.step_snapshots[index].status == SubagentStepStatus::Completed
        {
            continue;
        }
        if step.messages.is_empty() && saved.step_snapshots[index].started_at_ms.is_some() {
            bail!("missing saved conversation");
        }
        // An interrupted tool may already have produced external side effects.
        let mut pending = HashSet::new();
        for message in &step.messages {
            match message {
                Message::Assistant { tool_calls, .. } => {
                    pending.extend(tool_calls.iter().map(|call| &call.id))
                }
                Message::ToolResult { id, content, .. } => {
                    pending.remove(id);
                    if content.starts_with("tool execution interrupted") {
                        bail!("check interrupted tool effects");
                    }
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            bail!("check unfinished tool effects");
        }
        if matches!(step.messages.last(), Some(Message::Assistant {tool_calls, stop_reason: Some(reason), ..}) if tool_calls.is_empty() && reason != "aborted")
        {
            bail!("check the last response before repeating work");
        }
        if let Some(container) = step
            .worktree_container
            .as_ref()
            .or(saved.shared_worktree_container.as_ref())
            && (!container.join("worktree").is_dir() || !container.join("manifest.json").is_file())
        {
            bail!("check retained worktree");
        }
    }
    Ok(())
}

pub(crate) struct SubagentRecovery<'a> {
    pub manager: &'a BackgroundSubagentManager,
    pub root: &'a Path,
    pub workspace: &'a ToolWorkspace,
    pub executor: &'a Arc<dyn ToolCommandExecutor>,
    pub permissions: &'a SessionPermissions,
    pub grants: &'a mut HashSet<String>,
    pub interaction: Option<&'a InteractionClient>,
    pub config: &'a SubagentConfig,
    pub queue: &'a AgentQueueHandle,
    pub cancellation: &'a CancellationToken,
    pub steering: &'a SteeringSignal,
    pub enabled: bool,
    pub via_tool_call: bool,
}

impl SubagentRecovery<'_> {
    async fn resume(
        &mut self,
        run: &BackgroundSubagentSnapshot,
        reference: &str,
        input: &Value,
    ) -> Result<()> {
        if !self.enabled || self.queue.background_sender().is_none() || self.steering.is_steered() {
            bail!("background execution unavailable");
        }
        let (_, selected) = subagent_target(reference)?;
        if selected.is_none()
            && run.steps.iter().any(|s| {
                !matches!(
                    s.status,
                    SubagentStepStatus::Interrupted | SubagentStepStatus::Completed
                )
            })
        {
            bail!("check other chain steps before resuming");
        }
        let saved = self
            .manager
            .recovery_checkpoint(&run.task_id)
            .context("missing checkpoint")?;
        check_assignment(input, &saved, selected)?;
        let call = ToolCall {
            id: format!("recover-{reference}"),
            name: "agent".to_owned(),
            input: json!({"resume":reference,"agentScope":input["agentScope"].as_str().unwrap_or("user")}),
            arguments_error: None,
        };
        // Apply the current wrapper policy even if the original delegation was direct.
        if self.via_tool_call {
            let wrapper = ToolCall {
                id: call.id.clone(),
                name: "tool_call".into(),
                input: json!({"name":"agent", "arguments":call.input}),
                arguments_error: None,
            };
            authorize_without_wait(&wrapper, self.root, self.permissions, self.grants)?
                .context("tool_call approval required")?;
        }
        let authorized = authorize_without_wait(&call, self.root, self.permissions, self.grants)?
            .context("approval required")?;
        authorized
            .review_action(self.workspace, Some(self.manager), self.cancellation)
            .await
            .map_err(|_| anyhow::anyhow!("action review required"))?;
        if self.steering.is_steered() {
            bail!("background execution unavailable");
        }
        Box::pin(run_task_tool(
            "recover",
            &call.input,
            self.root,
            self.workspace,
            self.executor,
            ChildPermission::inherit(self.permissions),
            self.interaction,
            self.grants,
            self.config,
            Some(self.manager),
            Some(self.queue),
            self.cancellation,
        ))
        .await?;
        Ok(())
    }

    pub(crate) async fn run(&mut self, messages: &[Message]) -> Option<String> {
        let session = self.config.request_options.session_id.as_deref()?;
        // This also notices runs of this session whose process died.
        let missed = subagent_follow_up::list_missed_results(self.manager, session).await;
        let mut report = Vec::new();
        for run in self
            .manager
            .runs()
            .into_iter()
            .filter(|run| run.parent_session_id.as_deref() == Some(session))
        {
            if !run.status.is_terminal() {
                report.push(format!(
                    "{} is still active. Do not duplicate its work.",
                    run.task_id
                ));
                continue;
            }
            let parallel = run.kind == BackgroundSubagentKind::Parallel;
            for (index, step) in run.steps.iter().enumerate() {
                if step.status != SubagentStepStatus::Interrupted {
                    continue;
                }
                let reference = if parallel {
                    run.subagent_ref(index)
                } else {
                    run.task_id.clone()
                };
                let Some(input) = background_assignment(messages, &reference) else {
                    continue;
                };
                let result = self.resume(&run, &reference, &input).await;
                report.push(match result {
                Ok(()) => format!("{reference} resumed. Do not duplicate its work."),
                Err(error) => format!("{reference} deferred ({error}). Inspect with task_get before resuming or taking over."),
            });
                if !parallel {
                    break;
                }
            }
        }
        let recovered = (!report.is_empty())
            .then(|| format!("Background subagent recovery:\n{}", report.join("\n")));
        // An agent that was just resumed has its worktree in use again, so its
        // changes are not listed as open.
        let open = list_open_changes(self.config, self.manager, true).await;
        let sections = [recovered, missed, open]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }
}
