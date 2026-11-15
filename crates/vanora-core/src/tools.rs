//! Fixed built-in tool set used by the headless agent runtime.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{fs, process::Command, time::timeout};

use crate::model::{ToolCall, ToolSpec};

const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_READ_LINES: usize = 2_000;
const BASH_TIMEOUT: Duration = Duration::from_secs(120);

/// Result returned to the model after a built-in tool call.
pub(crate) struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

pub(crate) fn definitions() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read",
            description: "Read a text file in the working directory. Optionally choose a 1-based starting line and line limit.",
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1}},"required":["path"],"additionalProperties":false}),
        },
        ToolSpec {
            name: "bash",
            description: "Run a shell command with the working directory as its current directory.",
            input_schema: json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false}),
        },
        ToolSpec {
            name: "edit",
            description: "Replace one exact occurrence of text in an existing file.",
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"],"additionalProperties":false}),
        },
        ToolSpec {
            name: "write",
            description: "Create or overwrite a text file in the working directory. Its parent directory must already exist.",
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false}),
        },
    ]
}

pub(crate) async fn execute(call: &ToolCall, root: &Path) -> ToolResult {
    let result = match call.name.as_str() {
        "read" => read_file(&call.input, root).await,
        "write" => write_file(&call.input, root).await,
        "edit" => edit_file(&call.input, root).await,
        "bash" => run_shell(&call.input, root).await,
        name => Err(anyhow::anyhow!("unknown tool: {name}")),
    };
    match result {
        Ok(content) => ToolResult {
            content: limit_output(content),
            is_error: false,
        },
        Err(error) => ToolResult {
            content: limit_output(format!("tool error: {error:#}")),
            is_error: true,
        },
    }
}

async fn read_file(input: &Value, root: &Path) -> Result<String> {
    let path = existing_path(root, string_arg(input, "path")?)?;
    let size = fs::metadata(&path)
        .await
        .with_context(|| format!("inspect {}", path.display()))?
        .len();
    if size > MAX_READ_BYTES as u64 {
        bail!("file is larger than {MAX_READ_BYTES} bytes; use bash with a narrower command");
    }
    let content = fs::read_to_string(&path)
        .await
        .with_context(|| format!("read {} as UTF-8 text", path.display()))?;
    if content.len() > MAX_READ_BYTES {
        bail!("file is larger than {MAX_READ_BYTES} bytes; use bash with a narrower command");
    }
    let offset = integer_arg(input, "offset")?.unwrap_or(1).max(1) as usize;
    let limit = integer_arg(input, "limit")?
        .unwrap_or(MAX_READ_LINES as u64)
        .max(1)
        .min(MAX_READ_LINES as u64) as usize;
    let mut lines = content
        .lines()
        .enumerate()
        .skip(offset - 1)
        .take(limit + 1)
        .peekable();
    let mut output = String::new();
    for (index, line) in lines.by_ref().take(limit) {
        output.push_str(&format!("{}\t{}\n", index + 1, line));
    }
    if lines.peek().is_some() {
        output.push_str("[read output truncated at the requested line limit]\n");
    }
    Ok(output)
}

async fn write_file(input: &Value, root: &Path) -> Result<String> {
    let path = writable_path(root, string_arg(input, "path")?)?;
    let content = string_arg(input, "content")?;
    fs::write(&path, content)
        .await
        .with_context(|| format!("write {}", path.display()))?;
    Ok(format!(
        "Wrote {} bytes to {}.",
        content.len(),
        display_path(root, &path)
    ))
}

async fn edit_file(input: &Value, root: &Path) -> Result<String> {
    let path = existing_path(root, string_arg(input, "path")?)?;
    let old_text = string_arg(input, "old_text")?;
    if old_text.is_empty() {
        bail!("old_text must not be empty");
    }
    let new_text = string_arg(input, "new_text")?;
    let mut content = fs::read_to_string(&path)
        .await
        .with_context(|| format!("read {} as UTF-8 text", path.display()))?;
    let mut matches = content.match_indices(old_text);
    let first = matches
        .next()
        .map(|(index, _)| index)
        .context("old_text was not found")?;
    if matches.next().is_some() {
        bail!("old_text matched more than once; provide a larger unique snippet");
    }
    content.replace_range(first..first + old_text.len(), new_text);
    fs::write(&path, content)
        .await
        .with_context(|| format!("write {}", path.display()))?;
    Ok(format!("Edited {}.", display_path(root, &path)))
}

async fn run_shell(input: &Value, root: &Path) -> Result<String> {
    let command_text = string_arg(input, "command")?;
    let mut command = shell_command(command_text);
    command
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = timeout(BASH_TIMEOUT, command.output())
        .await
        .context("shell command exceeded the 120 second timeout")?
        .context("start shell command")?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("stderr:\n");
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        let status = output.status.code().map_or_else(
            || "terminated by signal".to_owned(),
            |code| format!("exit code {code}"),
        );
        combined.push_str(&format!("\ncommand failed with {status}"));
        bail!("{combined}");
    }
    if combined.is_empty() {
        combined.push_str("(no output)");
    }
    Ok(combined)
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("bash");
    process.arg("-lc").arg(command);
    process
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("powershell");
    process.arg("-NoProfile").arg("-Command").arg(command);
    process
}

fn existing_path(root: &Path, raw_path: &str) -> Result<PathBuf> {
    let candidate = resolve_path(root, raw_path);
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("resolve {}", candidate.display()))?;
    if !canonical.starts_with(root) {
        bail!("path escapes the working directory: {raw_path}");
    }
    Ok(canonical)
}

fn writable_path(root: &Path, raw_path: &str) -> Result<PathBuf> {
    let candidate = resolve_path(root, raw_path);
    let parent = candidate
        .parent()
        .context("file path has no parent directory")?;
    let canonical_parent = parent
        .canonicalize()
        .with_context(|| format!("resolve parent directory {}", parent.display()))?;
    if !canonical_parent.starts_with(root) {
        bail!("path escapes the working directory: {raw_path}");
    }
    let file_name = candidate
        .file_name()
        .context("file path has no file name")?;
    let target = canonical_parent.join(file_name);
    match std::fs::symlink_metadata(&target) {
        Ok(_) => {
            let canonical_target = target
                .canonicalize()
                .with_context(|| format!("resolve {}", target.display()))?;
            if !canonical_target.starts_with(root) {
                bail!("path escapes the working directory: {raw_path}");
            }
            Ok(canonical_target)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(target),
        Err(error) => Err(error).with_context(|| format!("inspect {}", target.display())),
    }
}

fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn string_arg<'a>(input: &'a Value, name: &str) -> Result<&'a str> {
    input
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("tool input requires string field {name:?}"))
}

fn integer_arg(input: &Value, name: &str) -> Result<Option<u64>> {
    match input.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .with_context(|| format!("tool input field {name:?} must be a positive integer")),
    }
}

fn limit_output(output: String) -> String {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return output;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[tool output truncated]", &output[..end])
}
