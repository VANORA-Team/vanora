//! `ps` tool: list the background shell sessions owned by the active executor.

use super::ToolResult;
use crate::runtime::{
    BackgroundProcessSnapshot, BackgroundProcessStatus,
    tool_command::{ToolCommandExecutor, now_epoch_ms},
};
use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Keep a command readable on one line in the listing.
const MAX_LABEL_CHARS: usize = 160;

pub(super) fn run_ps(input: &Value, executor: &dyn ToolCommandExecutor) -> Result<ToolResult> {
    let empty = match input {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    if !empty {
        bail!("ps does not take arguments");
    }
    let processes = executor.background_processes();
    Ok(format_processes(processes, now_epoch_ms()))
}

fn format_processes(mut processes: Vec<BackgroundProcessSnapshot>, now_ms: u64) -> ToolResult {
    let running = processes
        .iter()
        .filter(|process| process.is_running())
        .count();
    let exited = processes.len() - running;
    let structured = |processes: &[BackgroundProcessSnapshot]| {
        json!({
            "processes": processes
                .iter()
                .map(|process| json!({
                    "sessionId": &process.session_id,
                    "command": &process.command,
                    "workingDirectory": &process.working_directory,
                    "status": process.status,
                    "exitCode": process.exit_code,
                    "timedOut": process.timed_out,
                    "startedAtMs": process.started_at_ms,
                    "endedAtMs": process.ended_at_ms,
                    "elapsedMs": process.elapsed_ms(now_ms),
                }))
                .collect::<Vec<_>>(),
            "running": running,
            "exited": exited,
        })
    };
    if processes.is_empty() {
        let structured = structured(&processes);
        let mut result = ToolResult::text(
            "No background shell processes in this session.".to_owned(),
            false,
        );
        result.codemode_value = Some(structured);
        return result;
    }
    // Running sessions first, then exited ones, each newest first.
    processes.sort_by(|left, right| {
        let latest = |process: &BackgroundProcessSnapshot| {
            if process.is_running() {
                process.started_at_ms
            } else {
                process.ended_at_ms.unwrap_or(process.started_at_ms)
            }
        };
        right
            .is_running()
            .cmp(&left.is_running())
            .then_with(|| latest(right).cmp(&latest(left)))
    });
    let mut output = format!("Background shell processes ({running} running, {exited} exited):");
    for process in &processes {
        output.push_str("\n- ");
        output.push_str(&process.session_id);
        output.push_str("  ");
        output.push_str(&status_label(process));
        output.push_str("  ");
        output.push_str(&format_elapsed(process.elapsed_ms(now_ms)));
        output.push_str("  ");
        output.push_str(&single_line(&process.command));
        let directory = single_line(&process.working_directory);
        if !directory.is_empty() {
            output.push_str("  (cwd: ");
            output.push_str(&directory);
            output.push(')');
        }
    }
    output.push_str(
        "\nUse write_stdin with a session ID to read output, send input, or stop a running process.",
    );
    let structured = structured(&processes);
    let mut result = ToolResult::text(output, false);
    result.codemode_value = Some(structured);
    result
}

fn status_label(process: &BackgroundProcessSnapshot) -> String {
    match process.status {
        BackgroundProcessStatus::Running if process.timed_out => "running (timed out)".to_owned(),
        BackgroundProcessStatus::Running => "running".to_owned(),
        BackgroundProcessStatus::Exited => match (process.exit_code, process.timed_out) {
            (Some(code), true) => format!("exited (timed out, code {code})"),
            (None, true) => "exited (timed out)".to_owned(),
            (Some(code), false) => format!("exited (code {code})"),
            (None, false) => "exited (no exit code)".to_owned(),
        },
    }
}

fn format_elapsed(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

fn single_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_LABEL_CHARS {
        return line;
    }
    let mut cut = line.chars().take(MAX_LABEL_CHARS).collect::<String>();
    cut.push('…');
    cut
}
