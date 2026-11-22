//! `process` tool: background command session control.

use super::{
    ToolOutputEventEmitter, ToolResult, bash::truncate_bash_tail, bash_timeout,
    sandbox_permissions_arg, string_arg, truncation_details, tty_arg, validate_escalation,
};
use crate::{
    AgentEvent, CancellationToken,
    tool_command::{
        ToolCommandExecutor, ToolCommandSessionSnapshot, ToolCommandSessionStart,
        ToolCommandSessionStatus,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const MAX_PROCESS_WAIT: Duration = Duration::from_secs(300);

/// How long `start` waits for initial output before it returns the session id.
const PROCESS_START_WAIT: Duration = Duration::from_secs(10);

/// How long `read` waits for new output. The call returns as soon as there is any.
const PROCESS_READ_WAIT: Duration = Duration::from_secs(5);

pub(super) async fn run_process(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let action = string_arg(input, "action")?;
    match action {
        "start" => {
            validate_process_fields(
                input,
                &[
                    "action",
                    "command",
                    "waitMs",
                    "timeout",
                    "tty",
                    "sandboxPermissions",
                    "justification",
                ],
            )?;
            let command = string_arg(input, "command")?;
            let timeout = bash_timeout(input)?;
            let tty = tty_arg(input)?;
            let sandbox_permissions = sandbox_permissions_arg(input)?;
            validate_escalation(input, sandbox_permissions)?;
            let working_directory = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.working_directory(root) => result?,
            };
            let wait = process_wait(input, PROCESS_START_WAIT)?;
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.start_session(ToolCommandSessionStart {
                    command: command.to_owned(),
                    working_directory,
                    initial_wait: wait,
                    timeout,
                    tty,
                    sandbox_permissions,
                }) => result?,
            };
            if cancellation.is_cancelled() {
                let _ = executor.terminate_session(&snapshot.id).await;
                bail!("Operation aborted");
            }
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "read" => {
            validate_process_fields(input, &["action", "sessionId", "waitMs"])?;
            let session_id = string_arg(input, "sessionId")?;
            let wait = process_wait(input, PROCESS_READ_WAIT)?;
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.read_session(session_id, wait) => result?,
            };
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "write" => {
            validate_process_fields(input, &["action", "sessionId", "input"])?;
            let session_id = string_arg(input, "sessionId")?;
            let text = string_arg(input, "input")?;
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!(
                    "Operation aborted; input may have been partially delivered"
                ),
                result = executor.write_session(session_id, text.as_bytes().to_vec()) => result?,
            };
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "terminate" => {
            validate_process_fields(input, &["action", "sessionId"])?;
            let session_id = string_arg(input, "sessionId")?;
            // Termination settles even when the turn is cancelled so an
            // aborted turn cannot leave the process group running.
            let snapshot = executor.terminate_session(session_id).await?;
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        _ => bail!("process action must be `start`, `read`, `write`, or `terminate`"),
    }
}

fn process_wait(input: &Value, default: Duration) -> Result<Duration> {
    match input.get("waitMs") {
        None => Ok(default),
        Some(value) => {
            let max_milliseconds = MAX_PROCESS_WAIT.as_millis();
            let milliseconds = value.as_u64().with_context(|| {
                format!("process field `waitMs` must be an integer from 0 to {max_milliseconds}")
            })?;
            if u128::from(milliseconds) > max_milliseconds {
                bail!("process field `waitMs` must be from 0 to {max_milliseconds}");
            }
            Ok(Duration::from_millis(milliseconds))
        }
    }
}

fn validate_process_fields(input: &Value, allowed: &[&str]) -> Result<()> {
    let object = input
        .as_object()
        .context("process input must be a JSON object")?;
    if let Some(field) = object
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        bail!("unknown process field {field:?}");
    }
    Ok(())
}

fn process_snapshot_result(
    snapshot: ToolCommandSessionSnapshot,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let (content, output, details) = format_process_snapshot(snapshot);
    if let Some(output) = output {
        let mut output_events = ToolOutputEventEmitter::new(call_id);
        output_events.push(&output, emit_event)?;
        output_events.finish(emit_event)?;
    }
    Ok(ToolResult {
        content,
        is_error: false,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    })
}

pub(super) fn format_process_snapshot(
    mut snapshot: ToolCommandSessionSnapshot,
) -> (String, Option<String>, Option<Value>) {
    let session_id = snapshot.id.clone();
    let (status, exit_code) = match snapshot.status {
        ToolCommandSessionStatus::Running => ("running", None),
        ToolCommandSessionStatus::Exited { exit_code } => ("exited", exit_code),
    };
    let combined = snapshot.combined_output_text.take().unwrap_or_else(|| {
        let bytes = snapshot.combined_output.take().unwrap_or_else(|| {
            let mut bytes = snapshot.stdout;
            bytes.extend_from_slice(&snapshot.stderr);
            bytes
        });
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let (mut output, truncation) = truncate_bash_tail(&combined);
    if let Some(notice) = truncation.notice(None) {
        output.push_str("\n\n");
        output.push_str(&notice);
    }
    let discarded_bytes = snapshot
        .stdout_truncated_bytes
        .saturating_add(snapshot.stderr_truncated_bytes);
    if discarded_bytes > 0 {
        output.push_str(&format!(
            "\n[{discarded_bytes} earlier output bytes discarded]"
        ));
    }
    let output_for_event = if output.is_empty() {
        None
    } else {
        Some(output.clone())
    };
    if output.is_empty() {
        output.push_str("(no new output)");
    }
    output.push_str("\n\n");
    match snapshot.status {
        ToolCommandSessionStatus::Running if snapshot.timed_out => output.push_str(&format!(
            "Process session `{}` reached its timeout and is being terminated.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Running => output.push_str(&format!(
            "Process session `{}` is running. Use `process` with this sessionId to read output, write input, or terminate it.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Exited { exit_code } if snapshot.timed_out => {
            output.push_str(&format!(
                "Process session `{}` was terminated after reaching its timeout.",
                snapshot.id
            ));
            if let Some(code) = exit_code {
                output.push_str(&format!(" Exit code: {code}."));
            }
        }
        ToolCommandSessionStatus::Exited { exit_code: Some(code) } => output.push_str(&format!(
            "Process session `{}` exited with code {code}.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Exited { exit_code: None } => output.push_str(&format!(
            "Process session `{}` exited without a normal exit code.",
            snapshot.id
        )),
    }
    let mut details = if truncation.truncated || discarded_bytes > 0 {
        truncation_details(
            usize::try_from(truncation.total_bytes)
                .unwrap_or(usize::MAX)
                .saturating_sub(truncation.output_bytes)
                .saturating_add(discarded_bytes),
            (discarded_bytes == 0).then(|| {
                truncation
                    .total_lines
                    .saturating_sub(truncation.output_lines)
            }),
            "Process sessions retain only bounded recent output; discarded output was not saved.",
        )
        .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    details["sessionId"] = json!(session_id);
    details["status"] = json!(status);
    details["exitCode"] = match exit_code {
        Some(code) => json!(code),
        None => Value::Null,
    };
    (output, output_for_event, Some(details))
}
