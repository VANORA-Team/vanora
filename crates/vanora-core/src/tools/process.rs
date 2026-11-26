//! `process` tool: background command session control.

use super::{
    ToolOutputEventEmitter, ToolResult, bash::truncate_bash_tail, bash_timeout,
    sandbox_permissions_arg, string_arg, truncation_details, tty_arg, validate_escalation,
};
use crate::{
    AgentEvent, CancellationToken,
    computer_use::DesktopProcessGrant,
    tool_command::{
        ToolCommandExecutor, ToolCommandSessionSnapshot, ToolCommandSessionStart,
        ToolCommandSessionStatus,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// Keep old wait values valid while bounding a model's tool call latency.
const MAX_OUTPUT_WAIT_MS: u64 = 1_000;

const START_WAIT: WaitRange = WaitRange {
    default_ms: 250,
    min_ms: 250,
    max_ms: 30_000,
};

const READ_WAIT: WaitRange = WaitRange {
    default_ms: 0,
    min_ms: 0,
    max_ms: 300_000,
};

struct WaitRange {
    default_ms: u64,
    min_ms: u64,
    max_ms: u64,
}

impl WaitRange {
    fn default_duration(&self) -> Duration {
        Duration::from_millis(self.default_ms)
    }
}

pub(super) async fn run_process(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    run_process_with_desktop(
        input,
        root,
        executor,
        None,
        cancellation,
        call_id,
        emit_event,
    )
    .await
}

pub(super) async fn run_process_with_desktop(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    desktop: Option<DesktopProcessGrant<'_>>,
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
                    "prefixRule",
                    "desktopSessionId",
                ],
            )?;
            let desktop = if input.get("desktopSessionId").is_some() {
                let desktop_session = string_arg(input, "desktopSessionId")?;
                let grant = desktop.context("no test desktop launch granted for this run")?;
                if desktop_session != grant.id {
                    bail!("the requested test desktop is not active in this run");
                }
                Some(grant)
            } else {
                None
            };
            let command = string_arg(input, "command")?;
            let timeout = bash_timeout(input)?;
            let tty = tty_arg(input)?;
            let sandbox_permissions = sandbox_permissions_arg(input)?;
            validate_escalation(input, sandbox_permissions)?;
            let desktop = desktop.as_ref();
            let launch = match desktop.map(|grant| grant.launch.as_ref()).transpose() {
                Ok(launch) => launch.copied(),
                Err(error) => {
                    check_launch_cancellation(cancellation, desktop)?;
                    let details = json!({"error": error});
                    let mut result = ToolResult::text(format!("tool error: {details}"), true);
                    result.details = Some(details);
                    return Ok(result);
                }
            };
            let lifetime = desktop.map(|grant| grant.lifetime);
            let launch_cancellation = desktop.map(|grant| &grant.launch_cancellation);
            let working_directory = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                _ = token_cancelled(lifetime) => bail!("Desktop launch grant was revoked"),
                _ = token_cancelled(launch_cancellation) => bail!("Desktop launch was interrupted by user takeover"),
                result = executor.working_directory(root) => result?,
            };
            let wait = process_wait(input, &START_WAIT)?;
            check_launch_cancellation(cancellation, desktop)?;
            // Settle a launch already in progress on pause so even custom executors
            // that spawn before returning an ID can be asked to terminate it.
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                _ = token_cancelled(lifetime) => bail!("Desktop launch grant was revoked"),
                result = executor.start_session_with_desktop(ToolCommandSessionStart {
                    command: command.to_owned(),
                    working_directory,
                    initial_wait: wait,
                    timeout,
                    tty,
                    sandbox_permissions,
                }, launch.zip(lifetime)) => result?,
            };
            if let Err(error) = check_launch_cancellation(cancellation, desktop) {
                return match executor.terminate_session(&snapshot.id).await {
                    Ok(_) => Err(error),
                    Err(cleanup) => Err(error.context(format!(
                        "Could not terminate interrupted process {}: {cleanup:#}",
                        snapshot.id
                    ))),
                };
            }
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "read" => {
            validate_process_fields(input, &["action", "sessionId", "waitMs"])?;
            let session_id = string_arg(input, "sessionId")?;
            let wait = process_wait(input, &READ_WAIT)?;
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

async fn token_cancelled(token: Option<&CancellationToken>) {
    if let Some(token) = token {
        token.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn check_launch_cancellation(
    cancellation: &CancellationToken,
    desktop: Option<&DesktopProcessGrant<'_>>,
) -> Result<()> {
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    if let Some(grant) = desktop {
        if grant.lifetime.is_cancelled() {
            bail!("Desktop launch grant was revoked");
        }
        if grant.launch_cancellation.is_cancelled() {
            bail!("Desktop launch was interrupted by user takeover");
        }
    }
    Ok(())
}

fn process_wait(input: &Value, range: &WaitRange) -> Result<Duration> {
    let (min, max) = (range.min_ms, range.max_ms);
    let Some(value) = input.get("waitMs") else {
        return Ok(range.default_duration());
    };
    let milliseconds = value.as_u64().with_context(|| {
        format!("process field `waitMs` must be an integer from {min} to {max}")
    })?;
    if !(min..=max).contains(&milliseconds) {
        bail!("process field `waitMs` must be from {min} to {max}");
    }
    Ok(Duration::from_millis(milliseconds.min(MAX_OUTPUT_WAIT_MS)))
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
    (output, output_for_event, Some(details))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::DesktopLaunch;
    use crate::tool_command::{ToolCommandFuture, ToolCommandOutput, ToolCommandRequest};
    #[cfg(target_os = "linux")]
    use std::sync::Mutex;
    use vanora_protocol::computer_use::{ErrorCode, Failure};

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
                _: Option<(&'a crate::DesktopLaunch, &'a CancellationToken)>,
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
        let input = |id| json!({"action":"start","desktopSessionId":id,"command":"fixture"});
        let denied = run_process_with_desktop(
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
        for (id, grant, message) in [
            (
                "unrelated",
                Some(grant()),
                "the requested test desktop is not active in this run",
            ),
            (
                "registered",
                None,
                "no test desktop launch granted for this run",
            ),
        ] {
            assert!(
                run_process_with_desktop(
                    &input(id),
                    workspace.path(),
                    &Executor,
                    grant,
                    &cancellation,
                    "invalid",
                    &mut |_| panic!("an invalid launch must not emit process output"),
                )
                .await
                .is_err_and(|error| error.to_string() == message)
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn desktop_launch_rechecks_revocation_and_applies_only_the_granted_display() -> Result<()>
    {
        let workspace = tempfile::tempdir()?;
        let executor = crate::LocalToolCommandExecutor::default();
        let lease = CancellationToken::new();
        let cancelled = CancellationToken::new();
        let launch = DesktopLaunch::X11 {
            display: ":91".to_owned(),
            xauthority: workspace.path().join("Xauthority"),
            accessibility_bus: Some("unix:path=/tmp/fixture-a11y-bus".into()),
        };
        let input = json!({
            "action": "start",
            "desktopSessionId": "granted",
            "command": "printf '%s|%s|%s' \"$DISPLAY\" \"$XAUTHORITY\" \"$AT_SPI_BUS_ADDRESS\""
        });
        let grant = || DesktopProcessGrant {
            id: "granted",
            launch: Ok(&launch),
            lifetime: &lease,
            launch_cancellation: CancellationToken::new(),
        };
        let result = run_process_with_desktop(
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
        let denied = run_process_with_desktop(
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
    async fn desktop_takeover_terminates_only_a_launch_that_raced_pause() -> Result<()> {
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
        let result = run_process_with_desktop(
            &json!({"action":"start", "desktopSessionId":"granted", "command":"fixture"}),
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
}
