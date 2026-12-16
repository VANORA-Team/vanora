//! Terminal frontend for the headless Vanora runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.
//!
//! The Vanora CLI hands interactive invocations to [`run`].

// Production paths must surface recoverable failures instead of panicking on them; the test
// suites still use `unwrap` for fixtures and assertions.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod app;
mod bug_report;
mod checkpoint;
mod commands;
mod conversation;
mod draw;
mod events;
mod feedback;
mod history_search;
mod host_tasks;
mod hosts;
mod html_preview;
mod hyperlinks;
mod im_setup;
pub(crate) mod image_protocol;
mod input;
mod keymap;
#[cfg(test)]
mod legacy_wrap;
mod login;
mod mcp_picker;
mod options;
mod paint;
mod panels;
mod paste;
mod pickers;
mod plugin_panel;
mod preferences;
mod program_status;
mod prompt;
mod remote_access;
mod remote_events;
mod role_models;
mod run;
mod selection;
mod session;
mod session_info;
mod session_picker;
mod session_share;
mod session_transcript;
mod slash_commands;
mod status_band;
mod tabs;
mod terminal_colors;
mod terminal_io;
mod text_util;
mod theme;
mod transcript;
mod transcript_view;
mod trust_prompt;
mod tui_plugins;
mod widgets;
mod workers;

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env,
    ffi::OsString,
    fs::File,
    io::{self, Cursor, IsTerminal, Read, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use app::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, ValueEnum};
use commands::*;
use crossterm::{
    event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    terminal,
};
use events::*;
use hyperlinks::{HyperlinkHit, hit_at, line_hyperlink_hits, open_url};
use image::{GenericImageView, ImageFormat, ImageReader, Limits};
use image_protocol::{ImageCellSize, ImagePainter, ImagePlacement, ImageProtocol, ImageRaster};
use input::*;
#[cfg(test)]
use legacy_wrap::*;
use options::*;
use panels::*;
use paste::*;
use pickers::*;
use program_status::{BlockedKind, ProgramOutcome, ProgramStatus, ProgramStatusReporter};
use prompt::*;
use ratatui::{
    Frame, Terminal,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use remote_access::*;
use serde_json::{Value, json};
use session::*;
use session_info::*;
use session_picker::*;
use tabs::*;
use terminal_io::*;
use text_util::*;
use tokio::{sync::mpsc, task::JoinHandle, time};
use transcript::*;
use transcript_view::*;
use unicode_segmentation::UnicodeSegmentation;
use vanora_core::protocol::{
    CompactResult, InteractionResponse as RpcInteractionResponse, InteractionResponseMessage,
    InteractionResponseType, MAX_SESSION_HISTORY_PAGE_ENTRIES, MAX_WEBSOCKET_MESSAGE_BYTES,
    PermissionPreset as RpcPermissionPreset, PermissionSettings as RpcPermissionSettings,
    QueuedInputResult, RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord,
    RpcQueueMode, RpcThinkingLevel,
};
use vanora_core::remote::{
    RemoteAccess, RemoteCreatedGrant, RemoteDurableEntriesPage, RemoteDurableEntry,
    RemoteDurableTask, RemoteGrantPermission, RemoteModel, RemotePeer, RemoteSessionConnection,
    RemoteSessionGrant, RemoteSessionReader, RemoteSessionWriter, serialized_record_size,
};
use vanora_core::runtime::{
    AgentEvent, AgentQueueHandle, AgentSession, AssistantStreamEvent, BRANCH_SUMMARY_ENTRY_KIND,
    BackgroundProcessSnapshot, BackgroundProcessStatus, BackgroundSubagentSnapshot,
    BackgroundSubagentStatus, BashControlHandle, BashExecutionResult, BranchSummaryData,
    COMPACTION_ENTRY_KIND, CancellationToken, CompactionEntryData, ConfiguredProviderModels,
    DEFAULT_HTTP_IDLE_TIMEOUT_MS, EntryId, Goal, GoalState, GoalStatus, ModelConfig,
    ModelCycleDirection, ModelRecord, ModelSpeed, NavigateTreeOptions, PermissionMode,
    PreferredTransport, PromptTemplateCommand, PromptTemplates, ProviderApi, ProviderKind,
    ProviderRequestOptions, QueueMode, RawImageContent, RunConfig, ScopedModel, SessionDefaults,
    SessionId, SessionReadHandle, SessionStore, Skill, SkillCatalog,
    TaskCompletionNotificationMode, TaskCompletionOutcome, TeamSession, TeamTask, ThinkingLevel,
    ThinkingSelection, TodoItem, TodoState, TodoStatus, ToolExecutionMode, VanoraSettings,
    WorkflowRunSnapshot, format_http_idle_timeout,
    interaction::{
        InteractionClient, InteractionEvent, InteractionKind, InteractionReceiver,
        InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
    },
    permissions::PermissionPreset,
    plugins::{PluginCommandSpec, PluginLoadConfig, PluginManager, load_plugins},
};
use vanora_tui_sdk::{FrameClock, main_screen};
use widgets::{markdown::MarkdownLayout, status::SearchButton, text};

pub(crate) use draw::*;
pub use history_search::{HistoryPick, run_history_search};
pub use hosts::{
    CoreRestartPrompt, HostTransport, LocalPairingAdmin, PairingInvite, SetRemoteSwitches,
    StartHost,
};
pub(crate) use pickers::{permission_settings, permission_settings_description};
pub use run::{RemoteCallbacks, resume_local_session, run};
/// Whether `grapheme` is one of the characters that keep a double-click selection in one word.
pub(crate) use selection::*;
pub(crate) use session_transcript::*;
pub(crate) use text_util::sanitize_terminal_text;
pub use trust_prompt::manager::run_workspace_manager;
use vanora_core::remote::PairingQr;
pub(crate) use workers::*;

/// Whether this argv opens the interactive frontend instead of the headless CLI.
///
/// Help and version requests stay with the CLI parser, and a positional prompt
/// keeps the headless path. `vanora` with no arguments is the TUI; TUI-only
/// options route here as well.
pub fn is_interactive_invocation(argv: impl IntoIterator<Item = OsString>) -> bool {
    Args::try_parse_from(argv)
        .map(|args| args.prompt.is_empty())
        .unwrap_or(false)
}

/// Whether the agents sidebar takes the right of the screen: on a terminal wide enough for it,
/// while a subagent or workflow is active or the reader keeps it open, and while no page takes
/// the whole screen. The agent page shows beside it, so it stays with that page open.
pub(crate) fn subagent_sidebar_visible(app: &App, width: u16) -> bool {
    width >= 100
        && !app.sidebar_dismissed
        && (app.sidebar_forced
            || app.sidebar_focused
            || app.agent_view.is_some()
            || app.has_active_workflows()
            || app
                .subagent_runs
                .iter()
                .any(|run| !subagent_run_terminal(run.status)))
        && app.durable_panel.is_none()
        && app.access_panel.is_none()
        && !app.show_todos
        && !app.show_info_page
        && !app.show_team
}

pub(crate) fn subagent_run_terminal(status: BackgroundSubagentStatus) -> bool {
    matches!(
        status,
        BackgroundSubagentStatus::Completed
            | BackgroundSubagentStatus::Failed
            | BackgroundSubagentStatus::Cancelled
            | BackgroundSubagentStatus::Interrupted
    )
}

pub(crate) fn run_status_label(status: BackgroundSubagentStatus) -> &'static str {
    match status {
        BackgroundSubagentStatus::Running => "running",
        BackgroundSubagentStatus::Cancelling => "cancelling",
        BackgroundSubagentStatus::Completed => "completed",
        BackgroundSubagentStatus::Failed => "failed",
        BackgroundSubagentStatus::Cancelled => "cancelled",
        BackgroundSubagentStatus::Interrupted => "interrupted",
    }
}

pub(crate) fn task_label(prompt: &str) -> String {
    let line = prompt.lines().next().unwrap_or_default().trim();
    let mut label = line.chars().take(64).collect::<String>();
    if line.chars().count() > 64 {
        label.push('…');
    }
    label
}

pub(crate) fn render_team_panel(app: &App) -> Vec<Line<'static>> {
    let mut lines = vec![text::line(vec![
        text::span(theme::fg("dim"), "•"),
        text::plain(" "),
        text::span(theme::fg("text"), "Team"),
        text::plain(format!(
            "  {} session(s) · {} task(s)",
            app.team_sessions.len(),
            app.team_tasks.len()
        )),
    ])];
    lines.push(text::line(vec![text::span(
        theme::fg("accent"),
        "Sessions",
    )]));
    if app.team_sessions.is_empty() {
        lines.push(text::line(vec![
            text::plain("  "),
            text::span(theme::fg("dim"), "└ (no registered sessions)"),
        ]));
    }
    for session in &app.team_sessions {
        let state = if session.status == vanora_core::runtime::TeamSessionStatus::Working {
            "working"
        } else {
            "idle"
        };
        let mut spans = vec![
            text::plain("  "),
            text::span(
                theme::fg("text"),
                sanitize_single_line(&team_session_label(session)),
            ),
            text::span(theme::fg("muted"), format!(" · {state}")),
        ];
        if team_session_has_name_or_title(session)
            && let Some(dir) = session.workspace.as_deref().and_then(workspace_dir_name)
        {
            spans.push(text::span(
                theme::fg("dim"),
                format!(" · in {}", sanitize_single_line(&dir)),
            ));
        }
        lines.push(text::line(spans));
    }
    lines.push(text::line(vec![text::span(theme::fg("accent"), "Tasks")]));
    if app.team_tasks.is_empty() {
        lines.push(text::line(vec![
            text::plain("  "),
            text::span(theme::fg("dim"), "└ (no shared tasks)"),
        ]));
    }
    for task in &app.team_tasks {
        let mut spans = vec![
            text::plain("  "),
            text::span(theme::fg("text"), task.status.replace('_', " ")),
            text::plain(format!("  {}", sanitize_single_line(&task.title))),
        ];
        if let Some(owner) = task.owner.as_deref() {
            spans.push(text::span(
                theme::fg("muted"),
                format!(" · {}", team_task_owner_label(app, owner)),
            ));
        }
        lines.push(text::line(spans));
        if !task.depends_on.is_empty() {
            lines.push(text::line(vec![
                text::plain("    "),
                text::span(
                    theme::fg("dim"),
                    team_task_dependency_label(&app.team_tasks, &task.depends_on),
                ),
            ]));
        }
    }
    lines
}

#[cfg(test)]
mod perf_bench;
#[cfg(test)]
#[path = "lib_tests/mod.rs"]
mod tests;
