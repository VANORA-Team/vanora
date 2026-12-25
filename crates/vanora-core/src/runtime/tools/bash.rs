//! `bash` tool: command execution, streaming output, and background sessions.

mod wait;

use super::{
    BashPermissionRequest, ToolOutputEventEmitter, ToolResult, bash_timeout, format_size,
    sandbox_permissions_arg, string_arg, truncation_details, tty_arg, validate_escalation,
};
use crate::runtime::{
    AgentEvent, BashExecutionResult, CancellationToken, DesktopLaunch,
    computer_use::DesktopProcessGrant,
    model::{PiInputContent, PiTextContent},
    queue::SteeringSignal,
    tool_command::{
        FailureNote, SandboxPermissions, ToolCommandExecutor, ToolCommandOutputCallback,
        ToolCommandRequest, ToolCommandSessionSnapshot, ToolCommandSessionStart,
        ToolCommandSessionStatus,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tempfile::{Builder as TempFileBuilder, NamedTempFile};

const MAX_BASH_OUTPUT_LINES: usize = 2_000;

const MAX_BASH_OUTPUT_BYTES: usize = 50 * 1024;

/// Maximum number of retained bash overflow log files kept in temp storage per
/// process. Older overflow files are unlinked as newer ones are created so
/// long-lived sessions do not leak unbounded `/tmp` files.
const MAX_RETAINED_OVERFLOW_FILES: usize = 32;

static RETAINED_OVERFLOW_FILES: LazyLock<Mutex<VecDeque<PathBuf>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

fn register_retained_overflow_file(path: PathBuf) {
    let mut retained = RETAINED_OVERFLOW_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_overflow_path(&mut retained, path, MAX_RETAINED_OVERFLOW_FILES);
}

fn retain_overflow_path(retained: &mut VecDeque<PathBuf>, path: PathBuf, max_retained: usize) {
    retained.push_back(path);
    while retained.len() > max_retained {
        if let Some(evicted) = retained.pop_front() {
            let _ = std::fs::remove_file(evicted);
        }
    }
}

const BASH_YIELD_DEFAULT: Duration = Duration::from_secs(10);

const BASH_YIELD_MAX_MS: u64 = 30_000;

const BASH_YIELD_MIN_MS: u64 = 250;

const BASH_YIELD_POLL: Duration = Duration::from_millis(100);

const BASH_EXPECTED_MIN_MS: u64 = 1_000;

const BASH_EXPECTED_MAX_MS: u64 = 10 * 60 * 1_000;

pub(crate) fn bash_desktop_session_id(input: &Value) -> Result<Option<&str>> {
    match input.get("desktopSessionId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.trim().is_empty() => Ok(Some(id)),
        Some(_) => bail!("bash field `desktopSessionId` must be a non-empty string or null"),
    }
}

/// Parse the same arguments before approval and at the shell entry point.
/// A scoped request is not an executable permission until the owner approves it.
pub(super) struct BashArguments<'a> {
    pub(super) command: &'a str,
    desktop_session: Option<&'a str>,
    timeout: Option<Duration>,
    yield_wait: Duration,
    tty: bool,
    pub(super) permissions: BashPermissionRequest,
}

pub(super) fn validate_arguments(input: &Value) -> Result<BashArguments<'_>> {
    let command = string_arg(input, "command")?;
    for key in input
        .as_object()
        .context("bash arguments must be an object")?
        .keys()
    {
        if !matches!(
            key.as_str(),
            "command"
                | "desktopSessionId"
                | "timeout"
                | "yieldMs"
                | "expectedMs"
                | "tty"
                | "sandboxPermissions"
                | "justification"
                | "prefixRule"
                | "additionalPermissions"
        ) {
            bail!("unknown bash field {key}");
        }
    }
    if command.trim().is_empty() || command.contains('\0') {
        bail!("command must be a non-empty string without NUL bytes");
    }
    let desktop_session = bash_desktop_session_id(input)?;
    let _expected_wait = bash_expected_wait(input)?;
    if let Some(prefix) = input.get("prefixRule").filter(|value| !value.is_null())
        && !prefix.as_array().is_some_and(|words| {
            (2..=8).contains(&words.len()) && words.iter().all(Value::is_string)
        })
    {
        bail!("prefixRule must be an array of 2 to 8 literal command words");
    }
    let permissions = sandbox_permissions_arg(input)?;
    validate_escalation(input, &permissions)?;
    Ok(BashArguments {
        command,
        desktop_session,
        timeout: bash_timeout(input)?,
        yield_wait: bash_yield(input)?,
        tty: tty_arg(input)?,
        permissions,
    })
}

pub(super) fn validate_model_command(
    command: &str,
    confinement: crate::runtime::tool_command::CommandConfinement,
) -> Result<()> {
    let shell = crate::runtime::tool_shell::ToolShell::for_confinement(confinement);
    if let Some(program) = wait::explicit_wait(command, shell.kind()) {
        bail!(
            "Explicit waiting with `{program}` is disabled. Take a useful action or return control."
        );
    }
    Ok(())
}

pub(super) struct BashTruncation {
    pub(super) truncated: bool,
    pub(super) truncated_by_lines: bool,
    pub(super) total_lines: usize,
    pub(super) output_lines: usize,
    pub(super) total_bytes: u64,
    pub(super) output_bytes: usize,
    pub(super) last_line_partial: bool,
    pub(super) last_line_bytes: usize,
}

impl BashTruncation {
    pub(super) fn notice(&self, full_output_path: Option<&str>) -> Option<String> {
        if !self.truncated {
            return None;
        }
        let start_line = self.total_lines - self.output_lines + 1;
        let end_line = self.total_lines;
        let full_output = full_output_path
            .map(|path| format!(" Full output: {path}"))
            .unwrap_or_default();
        if self.last_line_partial {
            Some(format!(
                "[Showing last {} of line {end_line} (line is {}).{full_output}]",
                format_size(self.output_bytes),
                format_size(self.last_line_bytes)
            ))
        } else if self.truncated_by_lines {
            Some(format!(
                "[Showing lines {start_line}-{end_line} of {}.{full_output}]",
                self.total_lines
            ))
        } else {
            Some(format!(
                "[Showing lines {start_line}-{end_line} of {} ({} limit).{full_output}]",
                self.total_lines,
                format_size(MAX_BASH_OUTPUT_BYTES)
            ))
        }
    }
}

pub(super) fn truncate_bash_tail(content: &str) -> (String, BashTruncation) {
    // Pi counts lines without the trailing empty item, but returns the original text if it fits.
    let mut lines = if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').collect::<Vec<_>>()
    };
    if content.ends_with('\n') {
        lines.pop();
    }
    let total_bytes = content.len();
    let total_lines = lines.len();
    if total_lines <= MAX_BASH_OUTPUT_LINES && total_bytes <= MAX_BASH_OUTPUT_BYTES {
        return (
            content.to_owned(),
            BashTruncation {
                truncated: false,
                truncated_by_lines: false,
                total_lines,
                output_lines: total_lines,
                total_bytes: total_bytes as u64,
                output_bytes: total_bytes,
                last_line_partial: false,
                last_line_bytes: 0,
            },
        );
    }

    let mut output_lines = Vec::new();
    let mut output_bytes = 0usize;
    let mut truncated_by_lines = true;
    let mut last_line_partial = false;
    let mut last_line_bytes = 0usize;
    for index in (0..lines.len()).rev().take(MAX_BASH_OUTPUT_LINES) {
        let line = lines[index];
        let line_bytes = line.len() + usize::from(!output_lines.is_empty());
        if output_bytes + line_bytes > MAX_BASH_OUTPUT_BYTES {
            truncated_by_lines = false;
            if output_lines.is_empty() {
                last_line_bytes = line.len();
                let mut start = line.len().saturating_sub(MAX_BASH_OUTPUT_BYTES);
                while !line.is_char_boundary(start) {
                    start += 1;
                }
                let truncated_line = &line[start..];
                output_lines.push(truncated_line);
                last_line_partial = true;
            }
            break;
        }
        output_lines.push(line);
        output_bytes += line_bytes;
    }
    output_lines.reverse();

    let output = output_lines.join("\n");
    let truncation = BashTruncation {
        truncated: true,
        truncated_by_lines,
        total_lines,
        output_lines: output_lines.len(),
        total_bytes: total_bytes as u64,
        output_bytes: output.len(),
        last_line_partial,
        last_line_bytes,
    };
    (output, truncation)
}

#[cfg(test)]
pub(super) async fn run_shell(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    desktop_launch: Option<DesktopProcessGrant<'_>>,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    run_authorized_shell(
        input,
        None,
        root,
        executor,
        desktop_launch,
        cancellation,
        &SteeringSignal::default(),
        call_id,
        emit_event,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_authorized_shell(
    input: &Value,
    scoped_grant: Option<std::sync::Arc<crate::runtime::sandbox::resources::ScopedGrant>>,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    desktop_launch: Option<DesktopProcessGrant<'_>>,
    cancellation: &CancellationToken,
    steering: &SteeringSignal,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let args = validate_arguments(input)?;
    let sandbox_permissions = match (args.permissions, scoped_grant) {
        (BashPermissionRequest::Default, None) => SandboxPermissions::UseDefault,
        (BashPermissionRequest::Escalated, None) => SandboxPermissions::RequireEscalated,
        (BashPermissionRequest::Scoped(_) | BashPermissionRequest::Default, Some(grant)) => {
            SandboxPermissions::WithAdditionalPermissions(grant)
        }
        _ => bail!("grant_expired: sandbox permissions do not match the approved scope"),
    };
    let desktop = if let Some(desktop_session) = args.desktop_session {
        let grant = desktop_launch
            .as_ref()
            .context("no test desktop launch granted for this run")?;
        if desktop_session != grant.id {
            bail!("the requested test desktop is not active in this run");
        }
        if grant.lifetime.is_cancelled() {
            bail!("Desktop launch grant was revoked");
        }
        if grant.launch_cancellation.is_cancelled() {
            bail!("Desktop launch was interrupted by user takeover");
        }
        let launch = match &grant.launch {
            Ok(launch) => *launch,
            Err(error) => {
                let details = json!({"error": error});
                return Ok(tool_error_result(
                    format!("tool error: {details}"),
                    Some(details),
                ));
            }
        };
        Some((launch, grant.lifetime, &grant.launch_cancellation))
    } else {
        None
    };
    validate_model_command(args.command, executor.confinement())?;
    let started_at = Instant::now();
    let working_directory = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        _ = desktop_revoked(desktop) => bail!("Desktop launch grant was revoked"),
        _ = desktop_taken_over(desktop) => bail!("Desktop launch was interrupted by user takeover"),
        result = executor.working_directory(root) => result?,
    };
    run_shell_with_session(
        args.command,
        working_directory,
        args.timeout,
        args.yield_wait,
        args.tty,
        sandbox_permissions,
        started_at,
        executor,
        desktop,
        cancellation,
        steering,
        call_id,
        emit_event,
    )
    .await
}

/// Run a command in a persistent session and yield its session ID when it is
/// still running after `yield_wait`. This keeps a long command from holding the
/// conversation: the model can keep working and use `write_stdin` to read
/// output, write stdin, or terminate the process.
#[allow(clippy::too_many_arguments)]
async fn run_shell_with_session(
    command_text: &str,
    working_directory: crate::runtime::tool_fs::ToolPath,
    timeout: Option<Duration>,
    yield_wait: Duration,
    tty: bool,
    sandbox_permissions: SandboxPermissions,
    started_at: Instant,
    executor: &dyn ToolCommandExecutor,
    desktop: Option<(&DesktopLaunch, &CancellationToken, &CancellationToken)>,
    cancellation: &CancellationToken,
    steering: &SteeringSignal,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let mut output = BashOutputAccumulator::default();
    let mut decoder = LossyUtf8Stream::default();
    let mut output_events = ToolOutputEventEmitter::new(call_id);
    let mut discarded_bytes = 0usize;

    // Steering can yield the output read once launch returns a session ID.
    let mut snapshot = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            // The model never received a session ID, so report the same abort
            // result as the running path instead of a permission-style error.
            return Ok(tool_error_result("Command aborted".to_owned(), None));
        }
        _ = desktop_revoked(desktop) => bail!("Desktop launch grant was revoked"),
        result = executor.start_session_with_desktop(ToolCommandSessionStart {
            command: command_text.to_owned(),
            working_directory,
            initial_wait: Duration::ZERO,
            timeout,
            tty,
            sandbox_permissions,
        }, desktop.map(|(launch, lifetime, _)| (launch, lifetime))) => result?,
    };
    let session_id = snapshot.id.clone();
    struct ForegroundSessionGuard<'a> {
        executor: &'a dyn ToolCommandExecutor,
        session_id: Option<String>,
    }
    impl ForegroundSessionGuard<'_> {
        fn disarm(&mut self) {
            self.session_id = None;
        }
    }
    impl Drop for ForegroundSessionGuard<'_> {
        fn drop(&mut self) {
            if let Some(session_id) = self.session_id.take() {
                self.executor.discard_foreground_session(&session_id);
            }
        }
    }
    let mut foreground_guard = ForegroundSessionGuard {
        executor,
        session_id: Some(session_id.clone()),
    };
    // A launch that raced user takeover still returns its ID so we can settle it.
    if desktop.is_some_and(|(_, _, takeover)| takeover.is_cancelled()) {
        let terminated = executor.terminate_session(&session_id).await;
        foreground_guard.disarm();
        executor.discard_foreground_session(&session_id);
        return match terminated {
            Ok(_) => Err(anyhow::anyhow!(
                "Desktop launch was interrupted by user takeover"
            )),
            Err(error) => {
                Err(error.context("Could not terminate launch interrupted by user takeover"))
            }
        };
    }
    push_session_output(
        &mut snapshot,
        &mut decoder,
        &mut output,
        &mut output_events,
        &mut discarded_bytes,
        emit_event,
    )?;

    let yield_deadline = Instant::now() + yield_wait;
    let mut aborted = false;
    while matches!(snapshot.status, ToolCommandSessionStatus::Running) {
        let remaining = yield_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = remaining.min(BASH_YIELD_POLL);
        snapshot = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                aborted = true;
                break;
            }
            _ = desktop_revoked(desktop) => {
                aborted = true;
                break;
            }
            result = read_until_steered(executor, &session_id, wait, steering) => result?,
        };
        push_session_output(
            &mut snapshot,
            &mut decoder,
            &mut output,
            &mut output_events,
            &mut discarded_bytes,
            emit_event,
        )?;
        if steering.is_steered() {
            break;
        }
    }

    if aborted || desktop.is_some_and(|(_, lease, _)| lease.is_cancelled()) {
        // The model never received this session ID, so terminate the process
        // group instead of leaving an unreachable background process.
        if let Ok(mut final_snapshot) = executor.terminate_session(&session_id).await {
            push_session_output(
                &mut final_snapshot,
                &mut decoder,
                &mut output,
                &mut output_events,
                &mut discarded_bytes,
                emit_event,
            )?;
        }
        foreground_guard.disarm();
        executor.discard_foreground_session(&session_id);
        let final_chunk = decoder.finish();
        output.push(&final_chunk);
        output_events.push(&final_chunk, emit_event)?;
        output_events.finish(emit_event)?;
        let (mut combined, truncation, full_output_path, full_output_error) = output.finish(true);
        if let Some(notice) = truncation.notice(full_output_path.as_deref()) {
            combined.push_str("\n\n");
            combined.push_str(&notice);
        }
        if truncation.truncated && full_output_path.is_none() {
            let full_output_notice = match full_output_error.as_deref() {
                Some(error) => format!("[Full output unavailable: {error}]"),
                None => "[Full output unavailable]".to_owned(),
            };
            combined.push_str(&format!("\n\n{full_output_notice}"));
        }
        append_bash_status(&mut combined, "Command aborted");
        let unavailable_reason = full_output_error
            .as_deref()
            .map(|error| format!("Full output could not be saved: {error}"))
            .unwrap_or_else(|| "Bash output is retained as a bounded tail.".to_owned());
        let structured_full_output_error = if truncation.truncated && full_output_path.is_none() {
            full_output_error.as_deref()
        } else {
            None
        };
        return Ok(tool_error_result(
            combined,
            bash_output_truncation_details(
                &truncation,
                full_output_path.as_deref(),
                structured_full_output_error,
                &unavailable_reason,
            ),
        ));
    }

    let running = matches!(snapshot.status, ToolCommandSessionStatus::Running);
    if !running {
        let final_chunk = decoder.finish();
        output.push(&final_chunk);
        output_events.push(&final_chunk, emit_event)?;
    }
    output_events.finish(emit_event)?;

    let (mut combined, truncation, full_output_path, full_output_error) = output.finish(true);
    let raw_display_output = combined.clone();
    if let Some(notice) = truncation.notice(full_output_path.as_deref()) {
        combined.push_str("\n\n");
        combined.push_str(&notice);
    }
    if truncation.truncated && full_output_path.is_none() {
        let full_output_notice = match full_output_error.as_deref() {
            Some(error) => format!("[Full output unavailable: {error}]"),
            None => "[Full output unavailable]".to_owned(),
        };
        combined.push_str(&format!("\n\n{full_output_notice}"));
    }
    if discarded_bytes > 0 {
        combined.push_str(&format!(
            "\n[{discarded_bytes} earlier output bytes were dropped by the process session buffer]"
        ));
    }
    let unavailable_reason = if running {
        "The command is still running; the file contains output received before the process session handoff.".to_owned()
    } else {
        full_output_error
            .as_deref()
            .map(|error| format!("Full output could not be saved: {error}"))
            .unwrap_or_else(|| "Bash output is retained as a bounded tail.".to_owned())
    };
    let structured_full_output_error = if truncation.truncated && full_output_path.is_none() {
        full_output_error.as_deref()
    } else {
        None
    };
    let mut details = bash_output_truncation_details(
        &truncation,
        full_output_path.as_deref(),
        structured_full_output_error,
        &unavailable_reason,
    );

    match snapshot.status {
        ToolCommandSessionStatus::Running => {
            foreground_guard.disarm();
            executor.mark_session_backgrounded(&session_id);
            if combined.is_empty() {
                combined.push_str("(no output yet)");
            }
            combined.push_str(&format!("\n\nProcess running with session ID {session_id}"));
            let mut structured_output = json!({
                "output": raw_display_output,
                "truncated": truncation.truncated,
                "session_id": session_id,
                "wall_time_seconds": (started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            });
            if truncation.truncated {
                if let Some(path) = full_output_path.as_deref() {
                    structured_output["full_output_path"] = json!(path);
                } else if let Some(error) = structured_full_output_error {
                    structured_output["full_output_error"] = json!(error);
                }
            }
            let details = details.get_or_insert_with(|| json!({}));
            details["sessionId"] = structured_output["session_id"].clone();
            details["status"] = json!("running");
            Ok(ToolResult {
                content: combined,
                is_error: false,
                content_blocks: Vec::new(),
                details: Some(details.clone()),
                usage: None,
                ordered_content: None,
                codemode_value: Some(structured_output),
            })
        }
        ToolCommandSessionStatus::Exited { exit_code } => {
            foreground_guard.disarm();
            executor.discard_foreground_session(&session_id);
            if snapshot.timed_out {
                if combined.is_empty() {
                    combined.push_str("(no output)");
                }
                append_bash_status(&mut combined, &bash_timeout_status(timeout));
                return Ok(tool_error_result(combined, details));
            }
            let structured_output = match exit_code {
                Some(exit_code) => Some(
                    build_bash_structured_output(
                        raw_display_output,
                        full_output_path.as_deref(),
                        structured_full_output_error,
                        truncation.truncated,
                        exit_code,
                        started_at.elapsed(),
                    )
                    .await,
                ),
                None => None,
            };
            if exit_code != Some(0) {
                let status = exit_code.map_or_else(
                    || "Command terminated without an exit code".to_owned(),
                    |code| format!("Command exited with code {code}"),
                );
                if combined.is_empty() {
                    combined.push_str("(no output)");
                }
                append_bash_status(&mut combined, &status);
                return Ok(match structured_output {
                    Some(value) => tool_error_result_with_codemode(combined, details, value),
                    None => tool_error_result(combined, details),
                });
            }
            if combined.is_empty() {
                combined.push_str("(no output)");
            }
            Ok(ToolResult {
                content: combined,
                is_error: false,
                content_blocks: Vec::new(),
                details,
                usage: None,
                ordered_content: None,
                codemode_value: structured_output,
            })
        }
    }
}

/// Add a command's sandbox note to the result that first reports its failure.
///
/// A command that ends as intended, or that the model terminates, leaves
/// nothing for a later report of the same exit to explain.
pub(super) fn explain_exit(result: &mut ToolResult, note: &FailureNote) {
    let field = |value: &Option<Value>, name: &str| {
        value
            .as_ref()
            .and_then(|value| value[name].as_i64())
            .and_then(|code| i32::try_from(code).ok())
    };
    let exit_code =
        field(&result.codemode_value, "exit_code").or_else(|| field(&result.details, "exitCode"));
    if !result.is_error {
        if exit_code.is_some() {
            note.take();
        }
        return;
    }
    let timed_out = result
        .details
        .as_ref()
        .is_some_and(|details| details["timedOut"] == true);
    if let Some(note) = note.take_for_exit(exit_code, timed_out) {
        attach_note(result, note);
    }
}

/// Put a note for the model beside a command's result. It has a content block
/// and a script field of its own: frontends, hooks and scripts read `content`
/// and `output` as what the command printed.
pub(super) fn attach_note(result: &mut ToolResult, note: String) {
    result
        .content_blocks
        .push(PiInputContent::Text(PiTextContent {
            text: format!("[{note}]"),
            text_signature: None,
        }));
    if let Some(value) = &mut result.codemode_value {
        value["sandbox_note"] = note.into();
    }
}

/// Interrupt only the read wait. A zero-wait snapshot still reports buffered
/// output and an exit that raced the steer, exactly as on a normal yield.
pub(super) async fn read_until_steered(
    executor: &dyn ToolCommandExecutor,
    session: &str,
    wait: Duration,
    steering: &SteeringSignal,
) -> Result<ToolCommandSessionSnapshot> {
    tokio::select! {
        biased;
        () = steering.wait() => executor.read_session(session, Duration::ZERO).await,
        snapshot = executor.read_session(session, wait) => snapshot,
    }
}

async fn desktop_revoked(
    desktop: Option<(&DesktopLaunch, &CancellationToken, &CancellationToken)>,
) {
    if let Some((_, lease, _)) = desktop {
        lease.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn desktop_taken_over(
    desktop: Option<(&DesktopLaunch, &CancellationToken, &CancellationToken)>,
) {
    if let Some((_, _, takeover)) = desktop {
        takeover.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Feed one drained session snapshot into the bounded bash accumulator and the
/// running-output event stream. Snapshots only contain output produced since
/// the previous read, so every byte reaches the model exactly once.
fn push_session_output(
    snapshot: &mut ToolCommandSessionSnapshot,
    decoder: &mut LossyUtf8Stream,
    output: &mut BashOutputAccumulator,
    output_events: &mut ToolOutputEventEmitter,
    discarded_bytes: &mut usize,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<()> {
    *discarded_bytes = discarded_bytes
        .saturating_add(snapshot.stdout_truncated_bytes)
        .saturating_add(snapshot.stderr_truncated_bytes);
    snapshot.stdout_truncated_bytes = 0;
    snapshot.stderr_truncated_bytes = 0;
    if let Some(decoded) = snapshot.combined_output_text.take() {
        output.push(&decoded);
        return output_events.push(&decoded, emit_event);
    }
    let bytes = snapshot.combined_output.take().unwrap_or_else(|| {
        let mut bytes = std::mem::take(&mut snapshot.stdout);
        bytes.append(&mut snapshot.stderr);
        bytes
    });
    if bytes.is_empty() {
        return Ok(());
    }
    let decoded = decoder.push(&bytes);
    output.push(&decoded);
    output_events.push(&decoded, emit_event)
}

fn bash_yield(input: &Value) -> Result<Duration> {
    match input.get("yieldMs") {
        None | Some(Value::Null) => Ok(BASH_YIELD_DEFAULT),
        Some(value) => {
            let milliseconds = value.as_u64().with_context(|| {
                format!(
                    "bash field `yieldMs` must be an integer from {BASH_YIELD_MIN_MS} to {BASH_YIELD_MAX_MS}"
                )
            })?;
            if !(BASH_YIELD_MIN_MS..=BASH_YIELD_MAX_MS).contains(&milliseconds) {
                bail!(
                    "bash field `yieldMs` must be from {BASH_YIELD_MIN_MS} to {BASH_YIELD_MAX_MS}"
                );
            }
            Ok(Duration::from_millis(milliseconds))
        }
    }
}

/// When the caller expects the command to finish, in milliseconds. A
/// backgrounded command's first check-in uses this; it is capped at ten minutes.
pub(super) fn bash_expected_wait(input: &Value) -> Result<Option<Duration>> {
    match input.get("expectedMs") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let milliseconds = value.as_u64().with_context(|| {
                format!(
                    "bash field `expectedMs` must be an integer from {BASH_EXPECTED_MIN_MS} to {BASH_EXPECTED_MAX_MS}"
                )
            })?;
            if !(BASH_EXPECTED_MIN_MS..=BASH_EXPECTED_MAX_MS).contains(&milliseconds) {
                bail!(
                    "bash field `expectedMs` must be from {BASH_EXPECTED_MIN_MS} to {BASH_EXPECTED_MAX_MS}"
                );
            }
            Ok(Some(Duration::from_millis(milliseconds)))
        }
    }
}

fn tool_error_result(content: String, details: Option<Value>) -> ToolResult {
    ToolResult {
        content,
        is_error: true,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn tool_error_result_with_codemode(
    content: String,
    details: Option<Value>,
    codemode_value: Value,
) -> ToolResult {
    ToolResult {
        content,
        is_error: true,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: Some(codemode_value),
    }
}

fn append_bash_status(output: &mut String, status: &str) {
    if output.is_empty() {
        output.push_str(status);
    } else {
        output.push_str("\n\n");
        output.push_str(status);
    }
}

pub(super) fn bash_timeout_status(timeout: Option<Duration>) -> String {
    match timeout {
        Some(timeout) => format!(
            "Command timed out after {} seconds",
            format_timeout_seconds(timeout)
        ),
        None => "Command timed out".to_owned(),
    }
}

fn format_timeout_seconds(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds.fract() == 0.0 {
        format!("{}", seconds as u64)
    } else {
        format!("{seconds}")
    }
}

const STRUCTURED_BASH_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

async fn build_bash_structured_output(
    display_output: String,
    full_output_path: Option<&str>,
    full_output_error: Option<&str>,
    display_truncated: bool,
    exit_code: i32,
    wall_time: Duration,
) -> Value {
    let (output, truncated) = match full_output_path {
        Some(path) if display_truncated => {
            // The spilled log can be very large, so its head and tail are read
            // on the blocking pool instead of stalling an async worker.
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                read_structured_output(&path, STRUCTURED_BASH_OUTPUT_MAX_BYTES)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or((display_output, true))
        }
        _ => (display_output, display_truncated),
    };
    let mut value = json!({
        "output": output,
        "truncated": truncated,
        "exit_code": exit_code,
        "wall_time_seconds": (wall_time.as_secs_f64() * 10.0).round() / 10.0,
    });
    if truncated {
        if let Some(path) = full_output_path {
            value["full_output_path"] = json!(path);
        } else if let Some(error) = full_output_error {
            value["full_output_error"] = json!(error);
        }
    }
    value
}

/// Read a spilled bash log for the structured result: the whole log when it
/// fits in `max_bytes`, otherwise its head and tail around an omission marker.
/// Only the retained bytes are read, because the log can be gigabytes.
fn read_structured_output(path: &str, max_bytes: usize) -> std::io::Result<(String, bool)> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len <= max_bytes as u64 {
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes)?;
        return Ok((String::from_utf8_lossy(&bytes).into_owned(), false));
    }
    let head_bytes = max_bytes / 2;
    let tail_bytes = max_bytes - head_bytes;
    let mut head = vec![0; head_bytes];
    file.read_exact(&mut head)?;
    let mut tail = vec![0; tail_bytes];
    file.seek(SeekFrom::Start(len - tail_bytes as u64))?;
    file.read_exact(&mut tail)?;
    let head = String::from_utf8_lossy(&head);
    let mut tail_start = 0;
    while tail_start < tail.len() && (tail[tail_start] & 0xc0) == 0x80 {
        tail_start += 1;
    }
    let tail = String::from_utf8_lossy(&tail[tail_start..]);
    let omitted = len - head_bytes as u64 - tail_bytes as u64;
    Ok((
        format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
        true,
    ))
}

fn bash_output_truncation_details(
    truncation: &BashTruncation,
    full_output_path: Option<&str>,
    full_output_error: Option<&str>,
    reason: &str,
) -> Option<Value> {
    let mut details = truncation_details(
        usize::try_from(truncation.total_bytes)
            .unwrap_or(usize::MAX)
            .saturating_sub(truncation.output_bytes),
        Some(
            truncation
                .total_lines
                .saturating_sub(truncation.output_lines),
        ),
        reason,
    )?;
    if let Some(path) = full_output_path {
        details["truncation"]["fullOutput"] = json!({"available": true, "path": path});
    } else if let Some(error) = full_output_error {
        details["fullOutputError"] = json!(error);
    }
    Some(details)
}

/// Run a user-requested RPC bash command, streaming every observed output
/// chunk to the client while retaining a Pi-sized tail in session context.
pub(crate) async fn run_rpc_bash<F>(
    command: &str,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    on_output: &mut F,
) -> Result<BashExecutionResult>
where
    F: FnMut(&str) -> Result<()> + Send,
{
    let working_directory = executor.working_directory(root).await?;
    let mut output = BashOutputAccumulator::default();
    let mut decoder = LossyUtf8Stream::default();
    let execution = {
        let mut stream_output = |bytes: &[u8]| -> Result<()> {
            let decoded = decoder.push(bytes);
            output.push(&decoded);
            if !decoded.is_empty() {
                on_output(&decoded)?;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = executor.execute_combined_stream(
                ToolCommandRequest {
                    command: command.to_owned(),
                    working_directory,
                    timeout: None,
                    sandbox_permissions: SandboxPermissions::UseDefault,
                },
                &mut stream_output as &mut ToolCommandOutputCallback<'_>,
            ) => Some(result),
        }
    };
    let final_chunk = decoder.finish();
    output.push(&final_chunk);
    if !final_chunk.is_empty() {
        on_output(&final_chunk)?;
    }

    let (exit_code, cancelled) = match execution {
        None => (None, true),
        Some(Ok(exit_code)) => (exit_code, false),
        Some(Err(error)) => return Err(error),
    };
    let (output, truncation, full_output_path, full_output_error) = output.finish(true);
    let full_output_error = if truncation.truncated && full_output_path.is_none() {
        full_output_error
    } else {
        None
    };
    Ok(BashExecutionResult {
        output,
        exit_code,
        cancelled,
        truncated: truncation.truncated,
        full_output_path,
        full_output_error,
    })
}

#[derive(Default)]
struct BashOutputAccumulator {
    /// Rolling output buffer; the retained tail is `tail[tail_start..]`.
    tail: String,
    /// Byte offset where the retained tail starts. Bytes before it have rolled
    /// out and are dropped in bulk once they outgrow the retained tail, so each
    /// push costs time proportional to its own length instead of moving the
    /// whole tail.
    tail_start: usize,
    full_output_prefix: String,
    full_output_file: Option<NamedTempFile>,
    full_output_error: Option<String>,
    total_bytes: u64,
    newlines: u64,
    ends_with_newline: bool,
    tail_starts_mid_line: bool,
    current_line_bytes: u64,
    last_completed_line_bytes: u64,
}

impl BashOutputAccumulator {
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(text.len() as u64);
        self.newlines = self
            .newlines
            .saturating_add(text.bytes().filter(|byte| *byte == b'\n').count() as u64);
        if let Some(last_newline) = text.rfind('\n') {
            let previous_newline = text[..last_newline].rfind('\n');
            let bytes_before_last_newline = previous_newline.map_or_else(
                || self.current_line_bytes.saturating_add(last_newline as u64),
                |previous| (last_newline - previous - 1) as u64,
            );
            self.last_completed_line_bytes = bytes_before_last_newline;
            self.current_line_bytes = (text.len() - last_newline - 1) as u64;
        } else {
            self.current_line_bytes = self.current_line_bytes.saturating_add(text.len() as u64);
        }
        self.ends_with_newline = text.ends_with('\n');
        self.append_full_output(text);
        self.tail.push_str(text);
        if self.tail.len() - self.tail_start > MAX_BASH_OUTPUT_BYTES {
            let mut start = self.tail.len() - MAX_BASH_OUTPUT_BYTES;
            while !self.tail.is_char_boundary(start) {
                start += 1;
            }
            self.tail_starts_mid_line = self.tail.as_bytes()[start - 1] != b'\n';
            self.tail_start = start;
            if self.tail_start >= MAX_BASH_OUTPUT_BYTES {
                self.tail.drain(..self.tail_start);
                self.tail_start = 0;
            }
        }
    }

    fn total_lines(&self) -> u64 {
        if self.total_bytes == 0 {
            0
        } else if self.ends_with_newline {
            self.newlines
        } else {
            self.newlines.saturating_add(1)
        }
    }

    fn append_full_output(&mut self, text: &str) {
        if self.full_output_error.is_some() {
            return;
        }
        if self.full_output_file.is_some() {
            let result = self
                .full_output_file
                .as_mut()
                .expect("full-output file was checked")
                .as_file_mut()
                .write_all(text.as_bytes());
            if let Err(error) = result {
                self.full_output_file = None;
                self.full_output_error = Some(error.to_string());
            }
            return;
        }

        if self.total_bytes > MAX_BASH_OUTPUT_BYTES as u64
            || self.total_lines() > MAX_BASH_OUTPUT_LINES as u64
        {
            let mut file = match TempFileBuilder::new()
                .prefix("vanora-bash-")
                .suffix(".log")
                .tempfile()
            {
                Ok(file) => file,
                Err(error) => {
                    self.full_output_prefix.clear();
                    self.full_output_error = Some(error.to_string());
                    return;
                }
            };
            let write_result = file
                .as_file_mut()
                .write_all(self.full_output_prefix.as_bytes());
            let write_result =
                write_result.and_then(|()| file.as_file_mut().write_all(text.as_bytes()));
            self.full_output_prefix.clear();
            match write_result {
                Ok(()) => self.full_output_file = Some(file),
                Err(error) => self.full_output_error = Some(error.to_string()),
            }
        } else {
            self.full_output_prefix.push_str(text);
        }
    }

    fn keep_full_output_file(&mut self) -> Option<String> {
        let mut file = self.full_output_file.take()?;
        if let Err(error) = file.as_file_mut().flush() {
            self.full_output_error = Some(error.to_string());
            return None;
        }
        match file.keep() {
            Ok((file, path)) => {
                drop(file);
                let rendered = path.to_string_lossy().into_owned();
                register_retained_overflow_file(path);
                Some(rendered)
            }
            Err(error) => {
                self.full_output_error = Some(error.error.to_string());
                None
            }
        }
    }

    fn finish(
        mut self,
        keep_full_output: bool,
    ) -> (String, BashTruncation, Option<String>, Option<String>) {
        let total_lines = self.total_lines();
        let full_output_path = if keep_full_output {
            self.keep_full_output_file()
        } else {
            None
        };
        let full_output_error = if keep_full_output {
            self.full_output_error.clone()
        } else {
            None
        };
        let was_truncated = self.total_bytes > MAX_BASH_OUTPUT_BYTES as u64
            || total_lines > MAX_BASH_OUTPUT_LINES as u64;
        let mut tail = self.tail;
        tail.drain(..self.tail_start);
        let mut last_line_partial = false;
        if self.tail_starts_mid_line {
            let newline_count = tail.bytes().filter(|byte| *byte == b'\n').count();
            if newline_count == 0 || (newline_count == 1 && tail.ends_with('\n')) {
                // The buffer contains only the suffix of an oversized final line.
                if tail.ends_with('\n') {
                    tail.pop();
                }
                last_line_partial = true;
            } else if let Some(first_newline) = tail.find('\n') {
                // The initial fragment is from a line whose beginning fell out
                // of the rolling buffer. Keep only complete lines after it.
                tail.drain(..=first_newline);
            }
        }

        let (mut output, mut truncation) = truncate_bash_tail(&tail);
        truncation.total_bytes = self.total_bytes;
        if was_truncated && !last_line_partial && output.ends_with('\n') {
            output.pop();
        }
        let output_lines = bash_line_count(&output);
        let output_bytes = output.len();
        let truncated = was_truncated || truncation.truncated || last_line_partial;
        let truncated_by_lines = if last_line_partial {
            false
        } else if truncation.truncated {
            truncation.truncated_by_lines
        } else {
            total_lines > output_lines as u64 && output_lines >= MAX_BASH_OUTPUT_LINES
        };
        let last_line_bytes = if self.ends_with_newline {
            self.last_completed_line_bytes
        } else {
            self.current_line_bytes
        };
        truncation.truncated = truncated;
        truncation.truncated_by_lines = truncated_by_lines;
        truncation.total_lines = total_lines.min(usize::MAX as u64) as usize;
        truncation.output_lines = output_lines;
        truncation.output_bytes = output_bytes;
        truncation.last_line_partial = last_line_partial;
        truncation.last_line_bytes = last_line_bytes.min(usize::MAX as u64) as usize;
        (output, truncation, full_output_path, full_output_error)
    }
}

fn bash_line_count(output: &str) -> usize {
    if output.is_empty() {
        0
    } else if output.ends_with('\n') {
        output.bytes().filter(|byte| *byte == b'\n').count()
    } else {
        output.bytes().filter(|byte| *byte == b'\n').count() + 1
    }
}

#[derive(Default)]
struct LossyUtf8Stream {
    pending: Vec<u8>,
}

impl LossyUtf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut output = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    output.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        output.push_str(
                            std::str::from_utf8(&self.pending[..valid])
                                .expect("valid UTF-8 prefix"),
                        );
                    }
                    if let Some(invalid_len) = error.error_len() {
                        output.push('\u{fffd}');
                        self.pending.drain(..valid + invalid_len);
                    } else {
                        self.pending.drain(..valid);
                        break;
                    }
                }
            }
        }
        output
    }

    fn finish(&mut self) -> String {
        let output = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_wait_is_bounded_and_optional() {
        assert_eq!(
            bash_expected_wait(&json!({"command":"true"})).unwrap(),
            None
        );
        assert_eq!(
            bash_expected_wait(&json!({"command":"true","expectedMs":1000})).unwrap(),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            bash_expected_wait(&json!({"command":"true","expectedMs":600000})).unwrap(),
            Some(Duration::from_secs(600))
        );
        assert!(bash_expected_wait(&json!({"command":"true","expectedMs":999})).is_err());
        assert!(bash_expected_wait(&json!({"command":"true","expectedMs":600001})).is_err());
        assert!(validate_arguments(&json!({"command":"true","expectedMs":120000})).is_ok());
    }

    #[test]
    fn structured_output_keeps_the_head_and_a_char_aligned_tail() {
        let mut file = NamedTempFile::new().unwrap();
        // 14 bytes: the 3-byte head ends inside `é`, and the 3-byte tail starts
        // with a continuation byte that is skipped.
        file.write_all("abécdefghéé".as_bytes()).unwrap();

        let output = read_structured_output(file.path().to_str().unwrap(), 6).unwrap();

        assert!(output.1);
        assert!(output.0.starts_with("ab"), "{:?}", output.0);
        assert!(output.0.ends_with('é'), "{:?}", output.0);
        assert!(output.0.contains('\u{fffd}'), "{:?}", output.0);
    }

    #[tokio::test]
    async fn structured_output_and_details_expose_full_output_error_when_truncated_without_file() {
        let truncation = BashTruncation {
            truncated: true,
            truncated_by_lines: false,
            total_lines: 100,
            output_lines: 20,
            total_bytes: 120_000,
            output_bytes: 50_000,
            last_line_partial: false,
            last_line_bytes: 0,
        };
        let details = bash_output_truncation_details(
            &truncation,
            None,
            Some("read-only filesystem"),
            "Full output could not be saved: read-only filesystem",
        )
        .expect("truncation details");
        assert_eq!(details["fullOutputError"], json!("read-only filesystem"));

        let structured = build_bash_structured_output(
            "tail".to_owned(),
            None,
            Some("read-only filesystem"),
            true,
            0,
            Duration::from_millis(250),
        )
        .await;
        assert_eq!(structured["truncated"], json!(true));
        assert_eq!(
            structured["full_output_error"],
            json!("read-only filesystem")
        );
        assert!(structured.get("full_output_path").is_none());
    }
}

#[cfg(test)]
mod desktop_tests {
    use super::*;
    use crate::protocol::computer_use::{ErrorCode, Failure};
    use crate::runtime::tool_command::{ToolCommandFuture, ToolCommandOutput};
    #[cfg(target_os = "linux")]
    use std::sync::Mutex;

    #[tokio::test]
    async fn registered_windows_launch_reports_unavailable_without_starting_a_process() -> Result<()>
    {
        struct Executor;
        impl ToolCommandExecutor for Executor {
            fn execute(&self, _: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
                panic!("an unavailable launch must not execute a command");
            }

            fn start_session_with_desktop<'a>(
                &'a self,
                _: ToolCommandSessionStart,
                _: Option<(&'a crate::runtime::DesktopLaunch, &'a CancellationToken)>,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                panic!("an unavailable launch must not start a process session");
            }
        }

        let workspace = tempfile::tempdir()?;
        let cancellation = CancellationToken::new();
        let lifetime = CancellationToken::new();
        let grant = || DesktopProcessGrant {
            id: "registered",
            launch: Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "No verified launcher is available in the graphical login.",
            )),
            lifetime: &lifetime,
            launch_cancellation: CancellationToken::new(),
        };
        let input = |id| json!({"desktopSessionId":id,"command":"fixture"});
        let denied = run_shell(
            &input("registered"),
            workspace.path(),
            &Executor,
            Some(grant()),
            &cancellation,
            "unavailable",
            &mut |_| panic!("an unavailable launch must not emit process output"),
        )
        .await?;
        assert!(denied.is_error);
        assert!(denied.content.contains("capability_unavailable"));
        assert_eq!(
            denied.details.context("structured launch error")?["error"]["code"],
            "capability_unavailable"
        );
        for (id, grant) in [
            ("", None),
            ("unrelated", Some(grant())),
            ("registered", None),
        ] {
            assert!(
                run_shell(
                    &input(id),
                    workspace.path(),
                    &Executor,
                    grant,
                    &cancellation,
                    "invalid",
                    &mut |_| panic!("an invalid launch must not emit process output"),
                )
                .await
                .is_err(),
                "launch {id:?} should be rejected without a matching grant"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_desktop_launch_rechecks_revocation_and_applies_only_the_granted_display()
    -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let executor = crate::runtime::LocalToolCommandExecutor::default();
        let lease = CancellationToken::new();
        let cancelled = CancellationToken::new();
        let launch = DesktopLaunch::X11 {
            display: ":91".to_owned(),
            xauthority: workspace.path().join("Xauthority"),
            accessibility_bus: Some("unix:path=/tmp/fixture-a11y-bus".into()),
        };
        let input = json!({
            "desktopSessionId": "granted",
            "command": "printf '%s|%s|%s' \"$DISPLAY\" \"$XAUTHORITY\" \"$AT_SPI_BUS_ADDRESS\""
        });
        let grant = || DesktopProcessGrant {
            id: "granted",
            launch: Ok(&launch),
            lifetime: &lease,
            launch_cancellation: CancellationToken::new(),
        };
        let result = run_shell(
            &input,
            workspace.path(),
            &executor,
            Some(grant()),
            &cancelled,
            "launch",
            &mut |_| Ok(()),
        )
        .await?;
        assert!(result.content.contains(&format!(
            ":91|{}|unix:path=/tmp/fixture-a11y-bus",
            workspace.path().join("Xauthority").display()
        )));

        lease.cancel();
        let denied = run_shell(
            &input,
            workspace.path(),
            &executor,
            Some(grant()),
            &cancelled,
            "revoked",
            &mut |_| Ok(()),
        )
        .await;
        assert!(denied.is_err_and(|error| error.to_string().contains("grant was revoked")));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_desktop_takeover_terminates_only_a_launch_that_raced_pause() -> Result<()> {
        struct Executor {
            pause: CancellationToken,
            terminated: Mutex<Vec<String>>,
        }

        fn snapshot() -> ToolCommandSessionSnapshot {
            ToolCommandSessionSnapshot {
                id: "new-process".into(),
                stdout: Vec::new(),
                stderr: Vec::new(),
                combined_output: None,
                combined_output_text: None,
                stdout_truncated_bytes: 0,
                stderr_truncated_bytes: 0,
                status: ToolCommandSessionStatus::Running,
                timed_out: false,
            }
        }

        impl ToolCommandExecutor for Executor {
            fn execute(&self, _: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
                Box::pin(async { unreachable!("fixture only starts process sessions") })
            }

            fn start_session_with_desktop<'a>(
                &'a self,
                _: ToolCommandSessionStart,
                desktop: Option<(&'a DesktopLaunch, &'a CancellationToken)>,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                Box::pin(async move {
                    let (_, lifetime) = desktop.context("expected desktop launch")?;
                    self.pause.cancel();
                    assert!(!lifetime.is_cancelled());
                    tokio::task::yield_now().await;
                    Ok(snapshot())
                })
            }

            fn terminate_session<'a>(
                &'a self,
                id: &'a str,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                Box::pin(async move {
                    self.terminated.lock().unwrap().push(id.into());
                    Ok(snapshot())
                })
            }
        }

        let workspace = tempfile::tempdir()?;
        let pause = CancellationToken::new();
        let lease = CancellationToken::new();
        let executor = Executor {
            pause: pause.clone(),
            terminated: Mutex::new(Vec::new()),
        };
        let launch = DesktopLaunch::X11 {
            display: ":91".into(),
            xauthority: workspace.path().join("Xauthority"),
            accessibility_bus: None,
        };
        let result = run_shell(
            &json!({ "desktopSessionId":"granted", "command":"fixture"}),
            workspace.path(),
            &executor,
            Some(DesktopProcessGrant {
                id: "granted",
                launch: Ok(&launch),
                lifetime: &lease,
                launch_cancellation: pause,
            }),
            &CancellationToken::new(),
            "paused-process",
            &mut |_| panic!("interrupted start must not publish process output"),
        )
        .await;
        assert!(result.is_err_and(|error| error.to_string().contains("user takeover")));
        assert_eq!(*executor.terminated.lock().unwrap(), ["new-process"]);
        assert!(!lease.is_cancelled());
        Ok(())
    }

    #[test]
    fn overflow_file_retention_evicts_oldest_temp_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut retained = VecDeque::new();
        let mut paths = Vec::new();
        for index in 0..4 {
            let path = dir.path().join(format!("vanora-bash-{index}.log"));
            std::fs::write(&path, format!("log {index}"))?;
            retain_overflow_path(&mut retained, path.clone(), 2);
            paths.push(path);
        }
        assert!(!paths[0].exists(), "oldest overflow file must be removed");
        assert!(
            !paths[1].exists(),
            "second oldest overflow file must be removed"
        );
        assert!(paths[2].exists(), "recent overflow file must remain");
        assert!(paths[3].exists(), "newest overflow file must remain");
        Ok(())
    }

    /// A server that a command starts with `&` has to outlive the call, or the
    /// next command cannot use it. Ending the command's Windows job once broke
    /// that on Windows only.
    #[tokio::test]
    async fn a_finished_command_leaves_its_background_processes_running() -> Result<()> {
        if crate::runtime::tool_shell::tool_shell().kind()
            == crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
        {
            return Ok(());
        }
        let workspace = tempfile::tempdir()?;
        let executor = crate::runtime::tool_command::LocalToolCommandExecutor::default();
        // The first command's child does its work only after that command is over.
        for (script, text) in [
            (
                "server",
                "until [ -e go ]; do sleep 0.1; done; echo served > answer",
            ),
            (
                "client",
                "touch go; until [ -s answer ]; do sleep 0.1; done",
            ),
        ] {
            std::fs::write(workspace.path().join(script), text)?;
        }
        for command in ["bash server > /dev/null 2>&1 &", "bash client"] {
            let result = run_shell(
                &json!({ "command": command, "timeout": 20, "yieldMs": 30_000 }),
                workspace.path(),
                &executor,
                None,
                &CancellationToken::new(),
                "background-test",
                &mut |_| Ok(()),
            )
            .await?;
            assert!(!result.is_error, "{command}: {}", result.content);
        }
        Ok(())
    }

    #[tokio::test]
    async fn dropping_foreground_bash_mid_poll_discards_unyielded_session() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let executor = crate::runtime::tool_command::LocalToolCommandExecutor::default();
        let started_id = std::sync::Arc::new(Mutex::new(None::<String>));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());

        struct TrackingExecutor {
            inner: crate::runtime::tool_command::LocalToolCommandExecutor,
            started_id: std::sync::Arc<Mutex<Option<String>>>,
            started: std::sync::Arc<tokio::sync::Notify>,
        }

        impl ToolCommandExecutor for TrackingExecutor {
            fn execute<'a>(
                &'a self,
                request: crate::runtime::tool_command::ToolCommandRequest,
            ) -> ToolCommandFuture<'a, ToolCommandOutput> {
                self.inner.execute(request)
            }

            fn start_session<'a>(
                &'a self,
                request: ToolCommandSessionStart,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                Box::pin(async move {
                    let snapshot = self.inner.start_session(request).await?;
                    *self.started_id.lock().unwrap() = Some(snapshot.id.clone());
                    self.started.notify_one();
                    Ok(snapshot)
                })
            }

            fn read_session<'a>(
                &'a self,
                id: &'a str,
                wait: Duration,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                self.inner.read_session(id, wait)
            }

            fn terminate_session<'a>(
                &'a self,
                id: &'a str,
            ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
                self.inner.terminate_session(id)
            }

            fn session_available(&self, id: &str) -> bool {
                self.inner.session_available(id)
            }

            fn discard_foreground_session(&self, id: &str) {
                self.inner.discard_foreground_session(id);
            }
        }

        let tracked = TrackingExecutor {
            inner: executor,
            started_id: std::sync::Arc::clone(&started_id),
            started: std::sync::Arc::clone(&started),
        };
        let cancel = CancellationToken::new();
        let command = match crate::runtime::tool_shell::tool_shell().kind() {
            crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell => "[Console]::ReadLine()",
            _ => "IFS= read -r line",
        };
        let input = json!({ "command": command, "yieldMs": 5000 });
        let mut emit = |_| Ok(());
        let mut fut = Box::pin(run_shell(
            &input,
            workspace.path(),
            &tracked,
            None,
            &cancel,
            "drop-test",
            &mut emit,
        ));
        tokio::select! {
            () = started.notified() => {}
            _ = &mut fut => panic!("bash future should still be running when dropped"),
        }
        drop(fut);
        let session_id = started_id
            .lock()
            .unwrap()
            .clone()
            .expect("session should have started before the future was dropped");
        assert!(
            !tracked.session_available(&session_id),
            "dropped foreground session must be removed from active sessions"
        );
        Ok(())
    }
}
