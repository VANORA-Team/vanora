//! Terminal frontend for the headless Vanora runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.

mod app;
mod cli;
mod commands;
mod draw;
mod events;
mod frame;
mod hyperlinks;
mod im_setup;
pub(crate) mod image_protocol;
mod input;
mod keymap;
#[cfg(test)]
mod legacy_wrap;
mod login;
mod main_screen;
mod paint;
mod panels;
mod paste;
mod pickers;
mod preferences;
mod program_status;
mod prompt;
mod remote_access;
mod run;
mod selection;
mod session;
mod session_info;
mod session_picker;
mod session_transcript;
mod tabs;
mod terminal_colors;
mod terminal_io;
mod text_util;
mod theme;
mod transcript;
mod transcript_view;
mod trust_prompt;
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
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use app::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, ValueEnum};
use cli::*;
use commands::*;
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    style::{Print, ResetColor},
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use events::*;
use frame::FrameClock;
use hyperlinks::{HyperlinkHit, hit_at, line_hyperlink_hits, open_url};
use image::{GenericImageView, ImageFormat, ImageReader, Limits};
use image_protocol::{ImagePainter, ImagePlacement, ImageProtocol, PreviewCell};
use input::*;
#[cfg(test)]
use legacy_wrap::*;
use panels::*;
use paste::*;
use pickers::*;
use program_status::{BlockedKind, ProgramOutcome, ProgramStatus, ProgramStatusReporter};
use prompt::*;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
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
use unicode_width::UnicodeWidthStr;
use vanora_client::{
    RemoteAccess, RemoteCreatedGrant, RemoteDurableEntriesPage, RemoteDurableEntry,
    RemoteDurableTask, RemoteGrantPermission, RemoteModel, RemoteServerClient,
    RemoteSessionConnection, RemoteSessionGrant, RemoteSessionReader, RemoteSessionWriter,
    serialized_record_size,
};
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentSession, AssistantStreamEvent, BRANCH_SUMMARY_ENTRY_KIND,
    BashControlHandle, BashExecutionResult, BranchSummaryData, COMPACTION_ENTRY_KIND,
    CancellationToken, CompactionEntryData, ConfiguredProviderModels, DEFAULT_HTTP_IDLE_TIMEOUT_MS,
    EntryId, GoalState, GoalStatus, LocalToolFileSystem, ModelConfig, ModelCycleDirection,
    ModelRecord, NavigateTreeOptions, PermissionMode, PreferredTransport, PromptTemplateCommand,
    PromptTemplates, ProviderApi, ProviderKind, ProviderRequestOptions, QueueMode, RawImageContent,
    RunConfig, ScopedModel, SessionDefaults, SessionId, SessionReadHandle, SessionStore, Skill,
    SkillCatalog, TaskCompletionNotificationMode, TaskCompletionOutcome, ThinkingLevel,
    ThinkingSelection, TodoItem, TodoState, TodoStatus, ToolExecutionMode, ToolFileSystem,
    ToolPath, VanoraSettings, format_http_idle_timeout,
    interaction::{
        InteractionClient, InteractionEvent, InteractionKind, InteractionReceiver,
        InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
    },
    permissions::PermissionPreset,
    plugins::{PluginCommandSpec, PluginLoadConfig, PluginManager, load_plugins},
};
use vanora_protocol::{
    CompactResult, InteractionKind as RpcInteractionKind,
    InteractionResponse as RpcInteractionResponse, InteractionResponseMessage,
    InteractionResponseType, MAX_SESSION_HISTORY_PAGE_ENTRIES, MAX_WEBSOCKET_MESSAGE_BYTES,
    PermissionDecision as RpcPermissionDecision, PermissionPreset as RpcPermissionPreset,
    PlanDecision as RpcPlanDecision, QueuedInputResult, RpcCommand, RpcCycleDirection,
    RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcThinkingLevel,
};
use widgets::{markdown::MarkdownLayout, status::SearchButton, text};

pub(crate) use draw::*;
pub use run::run;
/// Whether `grapheme` is one of the characters that keep a double-click selection in one word.
pub(crate) use selection::*;
pub(crate) use session_transcript::*;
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

#[cfg(test)]
mod perf_bench;
#[cfg(test)]
#[path = "lib_tests/mod.rs"]
mod tests;
