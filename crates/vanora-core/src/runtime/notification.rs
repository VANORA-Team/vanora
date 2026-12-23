//! Cross-platform task completion notifications.
//!
//! Native notification commands are intentionally launched as best-effort
//! child processes. A desktop notification must never change the result of an
//! agent run, and keeping the adapter command-based avoids platform-specific
//! GUI dependencies in the core runtime.

use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

use super::AgentEvent;

const MAX_SUMMARY_LENGTH: usize = 180;
const PROGRAM_NAME: &str = "Vanora";

/// Controls when Vanora reports a settled task to the desktop.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TaskCompletionNotificationMode {
    /// Report every settled task.
    Always,
    /// Report only while the terminal window is unfocused.
    #[default]
    Background,
    /// Never report task completion.
    Off,
}

impl TaskCompletionNotificationMode {
    /// Parse the value used by notifications.taskCompletion in settings.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "always" => Some(Self::Always),
            "background" => Some(Self::Background),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Return the settings-file representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Background => "background",
            Self::Off => "off",
        }
    }

    /// Cycle through the values shown in the TUI settings picker.
    pub const fn next(self) -> Self {
        match self {
            Self::Always => Self::Background,
            Self::Background => Self::Off,
            Self::Off => Self::Always,
        }
    }
}

/// The result category used in a task completion notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskCompletionOutcome {
    Completed,
    Aborted,
    Failed,
    Incomplete,
}

impl TaskCompletionOutcome {
    /// The wire name used in Relay task reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Aborted => "aborted",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
        }
    }
}

/// Content sent to a native or terminal notification backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskCompletionNotification {
    pub title: String,
    pub message: String,
}

/// The bounded task and result lines of a notification, before any fallback
/// text is added. A remote device adds its own localized labels.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskCompletionSummary {
    pub task: Option<String>,
    pub result: Option<String>,
}

/// Summarize the submitted task and the final answer, or the error of a run
/// that failed or was stopped. An incomplete reply has no meaningful result.
pub fn task_completion_summary(
    prompt: Option<&str>,
    assistant_text: Option<&str>,
    error: Option<&str>,
    outcome: TaskCompletionOutcome,
) -> TaskCompletionSummary {
    let result = match outcome {
        TaskCompletionOutcome::Aborted | TaskCompletionOutcome::Failed => {
            summarize(error).or_else(|| summarize(assistant_text))
        }
        TaskCompletionOutcome::Incomplete => None,
        TaskCompletionOutcome::Completed => summarize(assistant_text),
    };
    TaskCompletionSummary {
        task: summarize(prompt),
        result,
    }
}

/// Follows a run's events to describe its result once it settles.
#[derive(Debug, Default)]
pub struct TaskCompletionTracker {
    assistant_text: Option<String>,
    error: Option<String>,
    stop_reason: Option<String>,
}

impl TaskCompletionTracker {
    pub fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.assistant_text = None;
                self.error = None;
                self.stop_reason = None;
            }
            AgentEvent::TextDelta { text } => {
                self.assistant_text
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            AgentEvent::MessageEnd { message }
                if message.get("role").and_then(serde_json::Value::as_str) == Some("assistant") =>
            {
                if let Some(text) = assistant_message_text(message) {
                    self.assistant_text = Some(text);
                }
            }
            AgentEvent::TurnEnd {
                stop_reason,
                error_message,
                message,
                ..
            } => {
                self.stop_reason = stop_reason.clone();
                self.error = error_message.clone();
                if self.assistant_text.is_none()
                    && let Some(message) = message
                    && let Some(text) = assistant_message_text(message)
                {
                    self.assistant_text = Some(text);
                }
            }
            AgentEvent::AgentError { message } => {
                self.error = Some(message.clone());
            }
            _ => {}
        }
    }

    /// Classify the settled run. `aborted` comes from `AgentSettled`.
    pub fn outcome(&self, aborted: bool) -> TaskCompletionOutcome {
        if aborted || self.stop_reason.as_deref() == Some("aborted") {
            TaskCompletionOutcome::Aborted
        } else if self.stop_reason.as_deref() == Some("error") || self.error.is_some() {
            TaskCompletionOutcome::Failed
        } else if self.stopped_at_output_limit() {
            TaskCompletionOutcome::Incomplete
        } else {
            TaskCompletionOutcome::Completed
        }
    }

    /// The last turn ended because the reply reached the output limit.
    pub fn stopped_at_output_limit(&self) -> bool {
        self.stop_reason.as_deref() == Some("length")
    }

    pub fn assistant_text(&self) -> Option<&str> {
        self.assistant_text.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Send the desktop notification for a settled run.
    pub fn notify(
        &self,
        prompt: Option<&str>,
        mode: TaskCompletionNotificationMode,
        aborted: bool,
        background: bool,
    ) {
        notify_task_completion(
            mode,
            background,
            prompt,
            self.assistant_text(),
            self.error(),
            self.outcome(aborted),
            false,
        );
    }
}

fn assistant_message_text(message: &serde_json::Value) -> Option<String> {
    let text = message
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                })
                .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })?;
    (!text.trim().is_empty()).then_some(text)
}

/// Build a compact notification from the submitted task and the final answer.
pub fn task_completion_notification(
    prompt: Option<&str>,
    assistant_text: Option<&str>,
    error: Option<&str>,
    outcome: TaskCompletionOutcome,
) -> TaskCompletionNotification {
    let summary = task_completion_summary(prompt, assistant_text, error, outcome);
    let task = summary.task.unwrap_or_else(|| "Agent run".to_owned());
    let (label, fallback) = match outcome {
        TaskCompletionOutcome::Completed => (
            "Task completed",
            "The task finished without a text response.",
        ),
        TaskCompletionOutcome::Aborted => {
            ("Task aborted", "The run was stopped before completion.")
        }
        TaskCompletionOutcome::Failed => ("Task failed", "The model returned an error."),
        TaskCompletionOutcome::Incomplete => (
            "Task incomplete",
            "The response was truncated at the model output limit.",
        ),
    };
    let result = summary.result.unwrap_or_else(|| fallback.to_owned());

    TaskCompletionNotification {
        title: format!("{PROGRAM_NAME} · {label}"),
        message: format!("Task: {task}\nResult: {result}"),
    }
}

/// Notify after a task has settled.
///
/// background is true when the terminal is not focused. The optional terminal
/// fallback is used by the interactive TUI only, because writing an OSC
/// sequence to a JSON or text stream would corrupt its output.
pub fn notify_task_completion(
    mode: TaskCompletionNotificationMode,
    background: bool,
    prompt: Option<&str>,
    assistant_text: Option<&str>,
    error: Option<&str>,
    outcome: TaskCompletionOutcome,
    terminal_fallback: bool,
) {
    if mode == TaskCompletionNotificationMode::Off
        || (mode == TaskCompletionNotificationMode::Background && !background)
    {
        return;
    }

    let notification = task_completion_notification(prompt, assistant_text, error, outcome);
    if send_native_notification(&notification) || !terminal_fallback {
        return;
    }
    send_terminal_notification(&notification);
}

/// Collapse whitespace and bound the text to the notification summary length.
pub(crate) fn summarize(text: Option<&str>) -> Option<String> {
    let text = text?;
    let normalized = text
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return None;
    }
    Some(truncate_utf8(normalized, MAX_SUMMARY_LENGTH))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "…";
    if max_bytes <= ELLIPSIS.len() {
        return ELLIPSIS.chars().take(max_bytes).collect::<String>();
    }
    let content_limit = max_bytes - ELLIPSIS.len();
    let mut end = 0;
    for (index, character) in text.char_indices() {
        if index + character.len_utf8() > content_limit {
            break;
        }
        end = index + character.len_utf8();
    }
    let mut result = text[..end].to_owned();
    result.push_str(ELLIPSIS);
    result
}

fn spawn_silent(program: &str, args: &[String]) -> bool {
    Command::new(program)
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(target_os = "linux")]
fn send_native_notification(notification: &TaskCompletionNotification) -> bool {
    if spawn_silent(
        "notify-send",
        &[notification.title.clone(), notification.message.clone()],
    ) {
        return true;
    }
    if spawn_silent(
        "kdialog",
        &[
            "--title".to_owned(),
            notification.title.clone(),
            "--passivepopup".to_owned(),
            notification.message.clone(),
            "5".to_owned(),
        ],
    ) {
        return true;
    }
    spawn_silent(
        "zenity",
        &[
            "--notification".to_owned(),
            format!("--text={}: {}", notification.title, notification.message),
        ],
    )
}

#[cfg(target_os = "android")]
fn send_native_notification(notification: &TaskCompletionNotification) -> bool {
    if !super::termux::is_termux() {
        return false;
    }
    spawn_silent(
        "termux-notification",
        &[
            "--title".to_owned(),
            notification.title.clone(),
            "--content".to_owned(),
            notification.message.clone(),
        ],
    ) || spawn_silent(
        "termux-toast",
        &[format!(
            "{}: {}",
            notification.title,
            notification.message.replace('\n', " ")
        )],
    )
}

#[cfg(target_os = "macos")]
fn send_native_notification(notification: &TaskCompletionNotification) -> bool {
    let title = apple_script_string(&notification.title);
    let body = apple_script_string(&notification.message);
    let script = format!("display notification {body} with title {title}");
    spawn_silent("osascript", &["-e".to_owned(), script])
}

#[cfg(target_os = "windows")]
fn send_native_notification(notification: &TaskCompletionNotification) -> bool {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let title = STANDARD.encode(notification.title.as_bytes());
    let message = STANDARD.encode(notification.message.as_bytes());
    // Windows PowerShell finds a WinRT type only after its assembly was named
    // once. PowerShell 7 cannot load them at all, which is why it comes second.
    let script = format!(
        r#"[Windows.Data.Xml.Dom.XmlDocument,Windows.Data.Xml.Dom.XmlDocument,ContentType=WindowsRuntime] > $null; [Windows.UI.Notifications.ToastNotificationManager,Windows.UI.Notifications,ContentType=WindowsRuntime] > $null; $title=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{title}')); $message=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{message}')); $xml=[Windows.Data.Xml.Dom.XmlDocument]::new(); $xml.LoadXml('<toast><visual><binding template="ToastText02"><text id="1"></text><text id="2"></text></binding></visual></toast>'); $xml.GetElementsByTagName('text')[0].AppendChild($xml.CreateTextNode($title)) > $null; $xml.GetElementsByTagName('text')[1].AppendChild($xml.CreateTextNode($message)) > $null; $toast=[Windows.UI.Notifications.ToastNotification]::new($xml); [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Vanora').Show($toast)"#,
    );
    spawn_silent(
        "powershell.exe",
        &[
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            script.clone(),
        ],
    ) || spawn_silent(
        "pwsh",
        &[
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            script,
        ],
    )
}

#[cfg(not(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
)))]
fn send_native_notification(_notification: &TaskCompletionNotification) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn apple_script_string(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace(['\r', '\n'], " ")
    )
}

fn send_terminal_notification(notification: &TaskCompletionNotification) {
    let title = terminal_text(&notification.title);
    let body = terminal_text(&notification.message);
    let mut stdout = io::stdout();
    if std::env::var_os("KITTY_WINDOW_ID").is_some() {
        let _ = write!(
            stdout,
            "\x1b]99;i=vanora:d=0;{title}\x1b\\\x1b]99;i=vanora:p=body;{body}\x1b\\"
        );
    } else {
        let _ = write!(stdout, "\x1b]777;notify;{title};{body}\x07");
    }
    let _ = stdout.flush();
}

fn terminal_text(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_modes_parse_and_cycle() {
        assert_eq!(
            TaskCompletionNotificationMode::parse("always"),
            Some(TaskCompletionNotificationMode::Always)
        );
        assert_eq!(
            TaskCompletionNotificationMode::Background.next(),
            TaskCompletionNotificationMode::Off
        );
        assert_eq!(TaskCompletionNotificationMode::parse("unknown"), None);
    }

    #[test]
    fn completion_content_contains_task_and_result() {
        let notification = task_completion_notification(
            Some("Fix the login flow"),
            Some("Implemented the OAuth callback and added tests."),
            None,
            TaskCompletionOutcome::Completed,
        );
        assert_eq!(notification.title, "Vanora · Task completed");
        assert_eq!(
            notification.message,
            "Task: Fix the login flow\nResult: Implemented the OAuth callback and added tests."
        );
    }

    #[test]
    fn error_and_abort_content_use_the_error_message() {
        let failed = task_completion_notification(
            Some("Run tests"),
            None,
            Some("provider unavailable\nstack trace"),
            TaskCompletionOutcome::Failed,
        );
        assert_eq!(failed.title, "Vanora · Task failed");
        assert_eq!(
            failed.message,
            "Task: Run tests\nResult: provider unavailable stack trace"
        );

        let aborted =
            task_completion_notification(None, None, None, TaskCompletionOutcome::Aborted);
        assert_eq!(
            aborted.message,
            "Task: Agent run\nResult: The run was stopped before completion."
        );
    }

    #[test]
    fn summaries_are_bounded_without_splitting_utf8() {
        let notification = task_completion_notification(
            Some(&"é".repeat(200)),
            Some("done"),
            None,
            TaskCompletionOutcome::Completed,
        );
        let task = notification
            .message
            .strip_prefix("Task: ")
            .and_then(|message| message.split_once("\nResult:"))
            .map(|(task, _)| task)
            .expect("task summary");
        assert!(task.len() <= MAX_SUMMARY_LENGTH);
        assert!(task.ends_with('…'));
    }
}
