//! Input, output, and termination for a running shell session.

use super::{
    ToolOutputEventEmitter, ToolResult,
    bash::{attach_note, expected_wait, read_until_steered, truncate_bash_tail},
    report_process_check_in, string_arg, truncation_details,
};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, CancellationToken,
    queue::SteeringSignal,
    tool_command::{ToolCommandExecutor, ToolCommandSessionSnapshot, ToolCommandSessionStatus},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;

const WRITE_STDIN_WRITE_DEFAULT_MS: u64 = 250;
const WRITE_STDIN_POLL_DEFAULT_MS: u64 = 1_000;
const WRITE_STDIN_MAX_YIELD_MS: u64 = 30_000;

pub(super) async fn run_write_stdin(
    input: &Value,
    executor: &dyn ToolCommandExecutor,
    queue: Option<&AgentQueueHandle>,
    cancellation: &CancellationToken,
    steering: &SteeringSignal,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let session = string_arg(input, "sessionId")?;
    let chars = input
        .get("chars")
        .filter(|value| !value.is_null())
        .map(|value| value.as_str().context("write_stdin chars must be a string"))
        .transpose()?
        .unwrap_or_default();
    let terminate = input
        .get("terminate")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_bool()
                .context("write_stdin terminate must be a boolean")
        })
        .transpose()?
        .unwrap_or_default();
    let explicit_yield = input
        .get("yieldMs")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_u64()
                .filter(|value| *value <= 300_000)
                .context("write_stdin yieldMs must be an integer from 0 to 300000")
        })
        .transpose()?;
    let exit_wait = input
        .get("waitMs")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_u64()
                .filter(|ms| *ms <= WRITE_STDIN_MAX_YIELD_MS)
                .map(Duration::from_millis)
                .context("write_stdin waitMs must be an integer from 0 to 30000")
        })
        .transpose()?;
    let next_check = expected_wait(input)?;
    let snapshot = if terminate {
        if !chars.is_empty()
            || explicit_yield.is_some_and(|ms| ms != 0)
            || exit_wait.is_some()
            || next_check.is_some()
        {
            bail!("write_stdin termination cannot send input, wait, or schedule a check-in");
        }
        executor.terminate_session(session).await?
    } else if let Some(wait) = exit_wait {
        if !chars.is_empty() || explicit_yield.is_some() {
            bail!("write_stdin waitMs cannot be combined with non-empty chars or yieldMs");
        }
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            () = steering.wait() => executor.read_session(session, Duration::ZERO).await?,
            result = executor.wait_session(session, wait) => result?,
        }
    } else {
        let default_ms = if chars.is_empty() {
            if next_check.is_some() {
                0
            } else {
                WRITE_STDIN_POLL_DEFAULT_MS
            }
        } else {
            WRITE_STDIN_WRITE_DEFAULT_MS
        };
        let wait = Duration::from_millis(
            explicit_yield
                .unwrap_or(default_ms)
                .min(WRITE_STDIN_MAX_YIELD_MS),
        );
        if chars.is_empty() {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = read_until_steered(executor, session, wait, steering) => result?,
            }
        } else {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted; input may have been partially delivered"),
                result = write_and_read(executor, session, chars, wait, steering) => result?,
            }
        }
    };
    let completion_watched = !terminate
        && !snapshot.timed_out
        && matches!(snapshot.status, ToolCommandSessionStatus::Running)
        && executor.has_completion_watcher(&snapshot.id);
    let status = snapshot.status;
    let mut result =
        process_snapshot_result(snapshot, terminate, completion_watched, call_id, emit_event)?;
    let target = queue.and_then(AgentQueueHandle::background_sender);
    let checking = exit_wait.is_some() || next_check.is_some();
    if checking && matches!(status, ToolCommandSessionStatus::Exited { .. }) {
        if let Some(note) = target.and_then(|target| target.consume_process_completion(session)) {
            attach_note(&mut result, note);
        }
    } else if let Some(wait) = next_check {
        if completion_watched
            && target.is_some_and(|target| target.rearm_process_check(session, wait))
        {
            report_process_check_in(&mut result, wait);
        } else if status == ToolCommandSessionStatus::Running {
            result
                .content
                .push_str("\nA check-in could not be scheduled for this process.");
        }
    }
    Ok(result)
}

async fn write_and_read(
    executor: &dyn ToolCommandExecutor,
    session: &str,
    chars: &str,
    wait: Duration,
    steering: &SteeringSignal,
) -> Result<ToolCommandSessionSnapshot> {
    // The write may already have delivered input and drained output. Only its
    // subsequent read can yield to steering without losing either.
    let mut written = executor
        .write_session(session, chars.as_bytes().to_vec())
        .await?;
    if wait.is_zero() || written.status != ToolCommandSessionStatus::Running {
        return Ok(written);
    }
    let mut result = read_until_steered(executor, session, wait, steering).await?;
    let mut output = take_output_text(&mut written);
    output.push_str(&take_output_text(&mut result));
    result.combined_output_text = Some(output);
    result.stdout_truncated_bytes = result
        .stdout_truncated_bytes
        .saturating_add(written.stdout_truncated_bytes);
    result.stderr_truncated_bytes = result
        .stderr_truncated_bytes
        .saturating_add(written.stderr_truncated_bytes);
    Ok(result)
}

fn take_output_text(snapshot: &mut ToolCommandSessionSnapshot) -> String {
    snapshot.combined_output_text.take().unwrap_or_else(|| {
        let bytes = snapshot.combined_output.take().unwrap_or_else(|| {
            snapshot.stdout.append(&mut snapshot.stderr);
            std::mem::take(&mut snapshot.stdout)
        });
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn process_snapshot_result(
    snapshot: ToolCommandSessionSnapshot,
    terminate: bool,
    completion_watched: bool,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let is_error = !terminate
        && (snapshot.timed_out
            || matches!(
                snapshot.status,
                ToolCommandSessionStatus::Exited { exit_code } if exit_code != Some(0)
            ));
    let (mut content, output, mut details) = format_process_snapshot(snapshot);
    if completion_watched {
        details.get_or_insert_with(|| json!({}))["completionNotification"] = json!(true);
        content.push('\n');
        content.push_str(super::BACKGROUND_COMPLETION_GUIDANCE);
    }
    if let Some(output) = output {
        let mut output_events = ToolOutputEventEmitter::new(call_id);
        output_events.push(&output, emit_event)?;
        output_events.finish(emit_event)?;
    }
    Ok(ToolResult {
        content,
        is_error,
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
    let combined = take_output_text(&mut snapshot);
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
            "Process running with session ID {}; it reached its timeout and is being terminated",
            snapshot.id
        )),
        ToolCommandSessionStatus::Running => {
            output.push_str(&format!("Process running with session ID {}", snapshot.id))
        }
        ToolCommandSessionStatus::Exited { exit_code } if snapshot.timed_out => {
            output.push_str("Process exited after reaching its timeout");
            if let Some(code) = exit_code {
                output.push_str(&format!(" Exit code: {code}."));
            }
        }
        ToolCommandSessionStatus::Exited {
            exit_code: Some(code),
        } => output.push_str(&format!("Process exited with code {code}")),
        ToolCommandSessionStatus::Exited { exit_code: None } => {
            output.push_str("Process exited without a normal exit code")
        }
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
    if snapshot.timed_out {
        details["timedOut"] = json!(true);
    }
    (output, output_for_event, Some(details))
}
