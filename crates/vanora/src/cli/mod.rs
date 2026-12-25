//! Command-line frontend for the shared Vanora runtime.
//!
//! [`main()`] parses the `vanora` command line, runs the headless modes, and
//! hands interactive invocations to the product TUI when enabled.

use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    thread,
};

use crate::runtime::{
    ActionReviewMode, AgentEvent, AgentSession, DEFAULT_SESSION_SEARCH_LIMIT, InteractionKind,
    InteractionResponse, McpConfig, ModelConfig, PermissionDecision, PermissionMode, PlanDecision,
    PromptTemplates, ProviderApi, RawImageContent, RunConfig, SessionId, SessionStore,
    SkillCatalog, TaskCompletionTracker, ThinkingLevel, ThinkingSelection, ToolExecutionMode,
    VanoraSettings, authenticated_provider_ids, environment_limit_from, login_providers,
    plugins::{PluginLoadConfig, PluginManager, load_plugins},
    search_session_history,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{ArgAction, ArgGroup, Args as ClapArgs, Parser, ValueEnum};
use vanora_core::sanitize_terminal_text;

mod acp;
mod computer_use;
mod daemon;
mod diagnostics;
mod headless_core;
mod headless_prompts;
mod json_admin;
mod json_events;
mod mcp;
mod plugin_cmd;
pub(crate) mod remote_control;
mod rpc;
mod serve;
mod update;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum RunMode {
    Text,
    Json,
    Rpc,
    Acp,
    Mcp,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "kebab-case")]
enum ThinkingArg {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    /// Keep the model's reasoning effort across tool calls within a turn.
    Persistent,
}

impl ThinkingArg {
    fn selection(self) -> ThinkingSelection {
        match self {
            Self::Off => ThinkingSelection::Off,
            Self::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
            Self::Low => ThinkingSelection::Level(ThinkingLevel::Low),
            Self::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
            Self::High => ThinkingSelection::Level(ThinkingLevel::High),
            Self::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
            Self::Max => ThinkingSelection::Level(ThinkingLevel::Max),
            Self::Persistent => ThinkingSelection::Level(ThinkingLevel::Persistent),
        }
    }
}

#[derive(Clone, Debug, ClapArgs)]
struct RuntimeArgs {
    /// Enable or disable independent action review for this invocation.
    #[arg(long, value_parser = ["off", "observe", "suggest"])]
    action_review: Option<String>,

    /// Provider to use. Defaults to VANORA_PROVIDER or Vanora's automatic selection.
    #[arg(long)]
    provider: Option<String>,

    /// Provider model ID. Vanora selects a model automatically when omitted.
    #[arg(long)]
    model: Option<String>,

    /// Provider API base URL.
    #[arg(long)]
    base_url: Option<String>,

    /// Google Cloud project ID for Vertex AI ADC.
    #[arg(long)]
    google_cloud_project: Option<String>,

    /// Google Cloud location for Vertex AI ADC.
    #[arg(long)]
    google_cloud_location: Option<String>,

    /// Native chat API to use when a provider exposes more than one.
    #[arg(long)]
    api: Option<ProviderApi>,

    /// Provider reasoning effort. `off` clears provider-configured reasoning;
    /// `persistent` keeps reasoning active across tool calls on models that
    /// support it.
    #[arg(long, value_enum)]
    thinking: Option<ThinkingArg>,

    /// Comma-separated model patterns for Ctrl+P cycling. Overrides
    /// `enabledModels` for this session; the last occurrence wins.
    #[arg(long, value_name = "PATTERNS", action = ArgAction::Append)]
    models: Vec<String>,

    /// Side-effect permission policy (allow, ask, or read-only).
    #[arg(long, default_value_t = PermissionMode::startup_default())]
    permission_mode: PermissionMode,

    /// Set tool permissions for this invocation.
    #[arg(
        long = "permissions",
        value_name = "PERMISSIONS",
        value_parser = [
            "ask-for-approval",
            "approve-for-me",
            "approve-for-me-with-network",
            "full-access",
            "read-only",
        ]
    )]
    permission_preset: Option<String>,

    /// Sandbox mode: read-only, workspace-write, or danger-full-access. This axis
    /// is independent of the approval policy; explicit values override
    /// --permissions.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = ["read-only", "workspace-write", "danger-full-access"]
    )]
    sandbox_mode: Option<String>,

    /// Approval policy: on-request, untrusted, never, or granular:CATEGORY,...
    /// Categories: sandbox-approval, rules, project-mcp, project-agents.
    /// An explicit value overrides --permissions.
    #[arg(long, value_name = "POLICY")]
    approval_policy: Option<crate::runtime::permissions::ApprovalPolicy>,

    /// Send calls that leave the sandbox to automatic review before asking.
    #[arg(long)]
    auto_review: bool,

    /// Enable Ultracode mode for aggressive multi-subagent orchestration.
    #[arg(long)]
    ultracode: bool,

    /// Provider credential. Falls back to the provider-specific environment variable.
    #[arg(long)]
    api_key: Option<String>,

    /// Resume a Vanora session by full ID, unique ID prefix, or session file path.
    #[arg(long)]
    session: Option<String>,

    /// Run without saving a session.
    #[arg(long, conflicts_with = "session")]
    no_session: bool,

    /// Working directory exposed to file tools and used for shell commands.
    /// Defaults to the current directory. Resumed sessions use their recorded
    /// working directory unless this flag is supplied.
    #[arg(long)]
    tool_dir: Option<PathBuf>,

    /// Directory for Vanora configuration, auth, settings, and sessions.
    /// Overrides VANORA_AGENT_DIR and ~/.vanora.
    #[arg(long, value_name = "DIR")]
    agent_dir: Option<PathBuf>,

    /// Disable AGENTS.md and CLAUDE.md instruction discovery.
    #[arg(long)]
    no_context_files: bool,

    /// Load a Markdown prompt template file or directory. May be repeated.
    #[arg(long = "prompt-template", value_name = "PATH")]
    prompt_templates: Vec<PathBuf>,

    /// Skip default prompt template directories.
    #[arg(long)]
    no_prompt_templates: bool,

    /// Load an Agent Skills Markdown file or directory. May be repeated.
    #[arg(long = "skill", value_name = "PATH")]
    skills: Vec<PathBuf>,

    /// Skip default skill directories.
    #[arg(long)]
    no_skills: bool,

    /// Replace the default system prompt with text or a file's contents.
    #[arg(long)]
    system_prompt: Option<String>,

    /// Append text or file contents to the system prompt. May be repeated.
    #[arg(long = "append-system-prompt")]
    append_system_prompt: Vec<String>,

    /// Load a plugin directory. May be repeated.
    #[arg(long = "plugin", value_name = "PATH")]
    plugins: Vec<PathBuf>,

    /// Trust project plugins for this run.
    #[arg(long)]
    trust_project: bool,

    /// Disable plugin loading.
    #[arg(long)]
    no_plugins: bool,
}

impl RuntimeArgs {
    fn action_review_override(&self) -> Option<ActionReviewMode> {
        self.action_review.as_deref().map(|mode| match mode {
            "observe" => ActionReviewMode::Observe,
            "suggest" => ActionReviewMode::Suggest,
            _ => ActionReviewMode::Off,
        })
    }

    fn configure_action_review(&self, settings: &mut VanoraSettings) {
        if let Some(mode) = self.action_review_override() {
            settings.action_review.mode = mode;
        }
    }

    fn tool_dir(&self) -> PathBuf {
        self.tool_dir.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    fn tool_dir_is_explicit(&self) -> bool {
        self.tool_dir.is_some()
    }
}

fn cli_help() -> String {
    let mut help = String::new();
    #[cfg(feature = "tui")]
    help.push_str("TUI: run `vanora` with no prompt in a terminal. TUI options: --resume <id>, --host <name> [--workspace <path>], --server <url>, --server-token <token>, --participant-name <name>, --session <id>, --new-session, --use-theme <name>.\nSaved history: vanora search [QUERY] [--tool-dir PATH]\n");
    #[cfg(not(feature = "tui"))]
    help.push_str("Saved history: vanora search QUERY [--tool-dir PATH]\n");
    // `remote-control` now issues and prints pairing invitations itself, so it
    // runs without the TUI and stays in the headless help.
    help.push_str("Server mode: vanora serve [--provider PROVIDER] [--model MODEL] [OPTIONS]\n\
        Background host: vanora remote-control [start|status|stop|pair|devices|tasks]\n\
        Workspace trust: vanora workspace-trust [status|trust|restrict|list] [PATH]\n\
        Chat IM bridge: vanora serve --im [FILE] runs it inside the server; vanora im [--config FILE] connects to a running server. ");
    #[cfg(feature = "tui")]
    help.push_str("Type /im in the TUI for guided setup, or see docs/im.md.");
    #[cfg(not(feature = "tui"))]
    help.push_str("See docs/im.md.");
    help.push_str("\nUpdates: vanora update [--check | --version VERSION | --pre | --models].\nOS sandbox: vanora sandbox status.");
    help
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = if cfg!(feature = "tui") { "Rust coding agent: TUI by default, headless CLI and server available" } else { "Rust coding agent with headless CLI and server" },
    after_help = cli_help(),
    group(ArgGroup::new("offline_session_action")
        .args(["list_sessions", "export"])
        .conflicts_with_all([
            "session", "no_session", "continue_recent", "name", "images", "print", "mode", "prompt",
        ]))
)]
struct Args {
    #[command(flatten)]
    runtime: RuntimeArgs,

    /// Continue the most recently modified session, or start a new one.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["session", "no_session"])]
    continue_recent: bool,

    /// List saved sessions as JSONL without starting an agent.
    #[arg(long)]
    list_sessions: bool,

    /// Export a saved session to standalone HTML and exit.
    #[arg(long, action = ArgAction::Set, num_args = 1..=2, value_names = ["SESSION_ID", "OUTPUT"])]
    export: Vec<OsString>,

    /// Set the session display name.
    #[arg(short = 'n', long = "name")]
    name: Option<String>,

    /// Attach a local raster image to the initial prompt. May be repeated.
    #[arg(long = "image", value_name = "PATH")]
    images: Vec<PathBuf>,

    /// Print only the final assistant response.
    #[arg(short, long)]
    print: bool,

    /// Select text, JSON, RPC, ACP, or MCP. ACP and MCP serve stdio clients.
    #[arg(long, value_enum)]
    mode: Option<RunMode>,

    /// Sign in to a provider from the terminal for an ACP client.
    #[arg(long, hide = true, requires = "mode")]
    acp_login: bool,

    /// Initial prompt. If omitted, read it from stdin.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora search",
    bin_name = "vanora search",
    version,
    about = if cfg!(feature = "tui") { "Browse saved conversations or search them without starting an agent" } else { "Search saved conversations without starting an agent" }
)]
struct SearchArgs {
    /// Working directory to search. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    tool_dir: Option<PathBuf>,

    /// Directory for Vanora configuration and sessions.
    #[arg(long, value_name = "DIR")]
    agent_dir: Option<PathBuf>,

    /// Literal text to find. Results are written as JSONL.
    #[cfg_attr(feature = "tui", doc = "Omit to open the history browser.")]
    #[arg(value_name = "QUERY")]
    query: Vec<String>,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora workspace-trust",
    about = "Manage local workspace trust"
)]
struct WorkspaceTrustArgs {
    #[cfg_attr(
        feature = "tui",
        doc = "Omit to open the workspace manager in a terminal."
    )]
    #[arg(value_enum)]
    action: Option<WorkspaceTrustAction>,
    #[arg(default_value = ".")]
    workspace: PathBuf,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum WorkspaceTrustAction {
    Status,
    Trust,
    Restrict,
    List,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora im",
    version,
    about = "Run the chat IM bridge against a running Vanora server",
    after_help = "To run the bridge inside the server instead, use `vanora serve --im [FILE]`."
)]
struct ImArgs {
    /// Directory for Vanora configuration and ordinary plugins.
    #[arg(long, value_name = "DIR")]
    agent_dir: Option<PathBuf>,
    /// Path to the IM bridge configuration.
    #[arg(long, value_name = "FILE", default_value = "~/.vanora/im.json")]
    config: PathBuf,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora channel",
    version,
    about = "Run an installed IM channel plugin on standard input and output"
)]
struct ChannelArgs {
    adapter: String,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora sandbox",
    version,
    about = "Inspect the OS sandbox that confines shell commands",
    long_about = "Inspect the OS sandbox that confines shell commands. \
                  Linux uses Bubblewrap and seccomp. macOS uses Seatbelt. \
                  Windows checks Microsoft MXC ProcessContainer capabilities at runtime. \
                  Settings live in ~/.vanora/sandbox.json."
)]
struct SandboxArgs {
    /// Emit structured JSON output on stdout for GUI and automation callers.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: SandboxCommand,
}

#[derive(Debug, clap::Subcommand)]
enum SandboxCommand {
    /// Show whether shell commands run in the sandbox, and what fixes it if not.
    Status {
        /// The folder commands would run in. Defaults to the current folder.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
    },
}

/// Reports the host's sandbox status and exits with 1 if it is unavailable.
async fn run_sandbox_command(args: SandboxArgs) -> Result<ExitCode> {
    let json_output = args.json;
    match run_sandbox_command_inner(args).await {
        Ok(code) => Ok(code),
        Err(error) if json_output => {
            let message = format!("{error:#}");
            let mut out = io::stdout().lock();
            write_json_line(
                &mut out,
                &serde_json::json!({
                    "ok": false,
                    "summary": message,
                    "details": message,
                    "error": message,
                }),
            )?;
            Ok(ExitCode::FAILURE)
        }
        Err(error) => Err(error),
    }
}

async fn run_sandbox_command_inner(args: SandboxArgs) -> Result<ExitCode> {
    use crate::runtime::sandbox_admin::SandboxAdmin;

    let json_mode = args.json;
    let admin = SandboxAdmin::from_environment()?;
    let current = || env::current_dir().context("read the current folder");
    match args.command {
        SandboxCommand::Status { workspace } => {
            let workspace = workspace.map_or_else(current, Ok)?;
            let status = admin.status(&workspace).await;
            if json_mode {
                let mut out = io::stdout().lock();
                write_json_line(
                    &mut out,
                    &serde_json::json!({
                        "ok": status.problem.is_none(),
                        "enabled": status.enabled,
                        "isReady": status.is_ready(),
                        "mode": status.mode.to_string(),
                        "networkRequest": status.network_request,
                        "capabilities": status.capabilities,
                        "summary": status.headline(),
                        "details": status.to_text(),
                        "markdown": status.to_markdown(),
                        "workspace": status.workspace,
                        "settingsFile": status.settings_file,
                        "toolRoots": status.tool_roots,
                        "platformReadRoots": status.platform_read_roots,
                        "problem": status.problem.as_ref().map(|problem| serde_json::json!({
                            "reason": problem.reason,
                        })),
                    }),
                )?;
            } else {
                print!("{}", status.to_text());
            }
            Ok(if status.problem.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}

/// Stack for the thread that runs the CLI and for the runtime's worker and
/// blocking threads: the 8 MiB main threads usually get on Linux and macOS.
/// Windows gives its main thread only 1 MiB and Tokio gives its threads
/// 2 MiB, while an unoptimized build needs about 2 MiB on the CLI thread for
/// a `--print` or `--mode rpc` prompt and about 1.3 MiB on a worker for a
/// `serve` prompt; a subagent's loop runs on top of its parent's. Stacks are
/// reserved, not committed, so unused headroom costs address space, not
/// memory.
const CLI_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// How long a prompt of a text or JSON run waits for the background agents and
/// workflows it started. What still runs then is stopped, and can be resumed.
const HEADLESS_AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Installs the workspace's `ring` provider before HTTPS and WebSocket code builds rustls
/// configurations with the process default. An existing process default stays installed.
fn install_tls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Runs the `vanora` binary and returns the process exit code.
pub fn main() -> ExitCode {
    daemon::scrub_foreground_environment_if_needed();
    agent_sandbox::init();
    crate::runtime::self_update::cleanup_previous_executable();
    diagnostics::install();
    install_tls_crypto_provider();
    let cli = thread::Builder::new()
        .name("vanora".into())
        .stack_size(CLI_THREAD_STACK_BYTES)
        .spawn(|| {
            let argv = env::args_os().collect::<Vec<_>>();
            if argv
                .get(1)
                .is_some_and(|argument| argument == "computer-use")
            {
                // The Wayland backend owns a runtime for its synchronous portal calls.
                return computer_use::run(argv.into_iter().skip(1));
            }
            // What `#[tokio::main]` builds, but on this thread instead of
            // the main one. The runtime drops once the CLI returns, before
            // the process exits, as it did there.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(CLI_THREAD_STACK_BYTES)
                .build()
                .context("start the async runtime")?;
            let (result, _no_refresh) = runtime.block_on(async {
                let result = run_cli(argv).await;
                (result, crate::runtime::finish_credential_refreshes().await)
            });
            drop(runtime);
            result
        });
    let result = match cli {
        // A panic was already reported by the hook on the CLI thread;
        // resuming it here keeps the panic exit status.
        Ok(cli) => cli
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        Err(error) => Err(error).context("start the CLI thread"),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("vanora: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// `vanora` with no arguments opens the TUI; TUI-only options route there too.
#[cfg(feature = "tui")]
fn should_launch_tui(argv: &[OsString]) -> bool {
    tui_requested(argv, io::stdin().is_terminal(), io::stdout().is_terminal())
}

/// Text output uses final-response-only print semantics whenever the run is
/// non-interactive, even without an explicit `--print`.
fn text_print_mode(print: bool, stdin_is_terminal: bool, stdout_is_terminal: bool) -> bool {
    print || !stdin_is_terminal || !stdout_is_terminal
}

#[cfg(feature = "tui")]
fn tui_requested(argv: &[OsString], stdin_is_terminal: bool, stdout_is_terminal: bool) -> bool {
    if !stdin_is_terminal || !stdout_is_terminal {
        return false;
    }
    let tokens = argv
        .iter()
        .skip(1)
        .filter_map(|argument| argument.to_str())
        .collect::<Vec<_>>();
    if tokens.first().copied() == Some("plugin") {
        return false;
    }
    const HEADLESS: [&str; 6] = [
        "--print",
        "-p",
        "--mode",
        "--list-sessions",
        "--export",
        "--no-session",
    ];
    if tokens.iter().any(|token| {
        HEADLESS.contains(token) || token.starts_with("--mode=") || token.starts_with("--export=")
    }) {
        return false;
    }
    let has_remote = tokens.iter().any(|token| {
        matches!(*token, "--server" | "--daemon" | "--host")
            || token.starts_with("--host=")
            || token.starts_with("--server=")
    });
    if !has_remote
        && tokens
            .iter()
            .any(|token| *token == "--session" || token.starts_with("--session="))
    {
        return false;
    }
    crate::tui::is_interactive_invocation(argv.iter().cloned())
}

#[derive(Debug, Parser)]
#[command(
    bin_name = "vanora migrate",
    about = "Migrate local Vanora storage to the current format"
)]
struct MigrateArgs {
    /// Vanora data directory. Defaults to VANORA_AGENT_DIR or ~/.vanora.
    #[arg(long, value_name = "DIR")]
    agent_dir: Option<PathBuf>,
    /// Also migrate a directory supplied by sessionDir.
    #[arg(long, value_name = "DIR")]
    sessions_dir: Option<PathBuf>,
}

async fn run_cli(argv: Vec<OsString>) -> Result<ExitCode> {
    if argv.get(1).is_some_and(|argument| argument == "migrate") {
        let args = MigrateArgs::parse_from(argv.into_iter().skip(1));
        crate::runtime::set_agent_dir_override(args.agent_dir);
        let directory = user_config_dir()?;
        let report = tokio::task::spawn_blocking(move || {
            crate::runtime::storage::migration::migrate(&directory, args.sessions_dir.as_deref())
        })
        .await??;
        println!("Retired {} legacy files.", report.retired_files);
        return Ok(ExitCode::SUCCESS);
    }

    if argv
        .get(1)
        .is_some_and(|argument| argument == "workspace-trust")
    {
        let args = WorkspaceTrustArgs::parse_from(argv.into_iter().skip(1));
        let config_dir = user_config_dir()?;
        crate::runtime::storage::migration::migrate_if_needed(&config_dir)?;
        let store = crate::runtime::workspace_trust::WorkspaceTrustStore::new(config_dir);
        #[cfg(feature = "tui")]
        if args.action.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
            crate::tui::run_workspace_manager(store, &args.workspace)?;
            return Ok(ExitCode::SUCCESS);
        }
        let rows = match args.action.unwrap_or(WorkspaceTrustAction::Status) {
            WorkspaceTrustAction::Status => vec![store.status(&args.workspace)?],
            WorkspaceTrustAction::Trust => vec![store.set(&args.workspace, true)?],
            WorkspaceTrustAction::Restrict => vec![store.set(&args.workspace, false)?],
            WorkspaceTrustAction::List => store.list()?,
        };
        let mut output = io::stdout().lock();
        for trust in rows {
            write_json_line(&mut output, &trust)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    // Older IM configurations may still call this launcher as a command.
    if argv.get(1).is_some_and(|argument| argument == "channel") {
        let args = ChannelArgs::parse_from(argv.into_iter().skip(1));
        let program = crate::im::config::adapter_program(&args.adapter)?;
        let status = tokio::process::Command::new(&program)
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .kill_on_drop(true)
            .status()
            .await
            .with_context(|| format!("run channel plugin {}", program.display()))?;
        return Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if argv.get(1).is_some_and(|argument| argument == "serve") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        serve::run(std::iter::once(program).chain(argv.into_iter().skip(2))).await?;
        return Ok(ExitCode::SUCCESS);
    }

    if argv.get(1).is_some_and(|argument| argument == "daemon") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        return daemon::run(std::iter::once(program).chain(argv.into_iter().skip(2))).await;
    }

    if argv
        .get(1)
        .is_some_and(|argument| argument == "remote-control")
    {
        let args = remote_control::RemoteControlArgs::parse_from(argv.into_iter().skip(1));
        return remote_control::run(args).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "update") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        return update::run(std::iter::once(program).chain(argv.into_iter().skip(2))).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "auth") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = json_admin::AuthArgs::parse_from(
            std::iter::once(program).chain(argv.into_iter().skip(2)),
        );
        return Box::pin(json_admin::run_auth(args)).await;
    }

    if argv
        .get(1)
        .is_some_and(|argument| argument == "plugin-trust")
    {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = json_admin::PluginTrustArgs::parse_from(
            std::iter::once(program).chain(argv.into_iter().skip(2)),
        );
        return json_admin::run_plugin_trust(args);
    }

    if argv.get(1).is_some_and(|argument| argument == "im-setup") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = json_admin::ImSetupArgs::parse_from(
            std::iter::once(program).chain(argv.into_iter().skip(2)),
        );
        return Box::pin(json_admin::run_im_setup(args)).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "im") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = ImArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        crate::runtime::set_agent_dir_override(args.agent_dir);
        crate::im::run(&args.config).await?;
        return Ok(ExitCode::SUCCESS);
    }

    if argv.get(1).is_some_and(|argument| argument == "sandbox") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args =
            SandboxArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        return Box::pin(run_sandbox_command(args)).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "plugin") {
        return plugin_cmd::run(argv.into_iter().skip(1)).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "search") {
        let args = SearchArgs::parse_from(argv.into_iter().skip(1));
        return Box::pin(run_search(args)).await;
    }

    #[cfg(not(feature = "tui"))]
    if argv.len() == 1 && io::stdin().is_terminal() && io::stdout().is_terminal() {
        use clap::CommandFactory;
        Args::command().print_help()?;
        return Ok(ExitCode::SUCCESS);
    }

    #[cfg(feature = "tui")]
    if should_launch_tui(&argv) {
        let _diagnostics = diagnostics::DeferRuntimeDiagnostics::begin();
        crate::tui::run(remote_control::tui_callbacks()).await?;
        return Ok(ExitCode::SUCCESS);
    }

    let args = Args::parse_from(argv);
    crate::runtime::set_agent_dir_override(args.runtime.agent_dir.clone());
    if args.mode == Some(RunMode::Acp) {
        return Box::pin(acp::run(args)).await;
    }
    ensure!(!args.acp_login, "--acp-login requires --mode acp");
    if args.mode == Some(RunMode::Mcp) {
        return Box::pin(mcp::run(args)).await;
    }
    let tool_dir = args.runtime.tool_dir();
    let user_config_dir = user_config_dir()?;
    let (startup_settings, _) = load_workspace_settings(&tool_dir, &user_config_dir)?;
    let store = startup_settings
        .session_store()
        .context("locate the session store")?;
    if args.list_sessions {
        let mut output = io::stdout().lock();
        for session in store.list_sessions().context("list saved sessions")? {
            write_json_line(
                &mut output,
                &serde_json::json!({
                    "id": session.id,
                    "name": session.display_name,
                    "createdAtMs": session.created_at_ms,
                    "entryCount": session.entry_count,
                    "activeLeaf": session.active_leaf,
                    "cwd": session.cwd,
                    "lastMessageAtMs": session.last_message_at_ms,
                    "firstMessagePreview": session.first_message_preview,
                }),
            )?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(selection_arg) = args.export.first() {
        let selection = selection_arg
            .to_str()
            .context("session ID or path must be valid UTF-8")?;
        let selection = resolve_session_selection(&store, selection)?;
        let output_path = args.export.get(1).map(Path::new);
        let working_directory = tool_dir.as_path();
        let path = crate::runtime::export_saved_session_html(
            &selection.store,
            selection.id,
            working_directory,
            output_path,
        )?;
        writeln!(io::stdout().lock(), "Exported to: {}", path.display())
            .context("report HTML export path")?;
        return Ok(ExitCode::SUCCESS);
    }
    run_agent(args, store).await
}

async fn run_search(args: SearchArgs) -> Result<ExitCode> {
    crate::runtime::set_agent_dir_override(args.agent_dir.clone());
    let browse = args.query.is_empty();
    ensure!(
        !browse
            || (cfg!(feature = "tui") && io::stdin().is_terminal() && io::stdout().is_terminal()),
        "provide a query to search without an interactive terminal"
    );
    let tool_dir = args.tool_dir.unwrap_or_else(|| PathBuf::from("."));
    let (settings, _) = load_workspace_settings(&tool_dir, &user_config_dir()?)?;
    let store = settings
        .session_store()
        .context("locate the session store")?;
    #[cfg(feature = "tui")]
    if browse {
        let _diagnostics = diagnostics::DeferRuntimeDiagnostics::begin();
        if let Some(pick) = crate::tui::run_history_search(store, tool_dir.clone())? {
            crate::tui::resume_local_session(pick, tool_dir, remote_control::tui_callbacks())
                .await?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let query = args.query.join(" ");
    let hits = search_session_history(
        &store,
        &tool_dir,
        &query,
        DEFAULT_SESSION_SEARCH_LIMIT,
        None,
    )?;
    let mut output = io::stdout().lock();
    for hit in hits {
        write_json_line(&mut output, &hit)?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_agent(mut args: Args, mut session_store: SessionStore) -> Result<ExitCode> {
    validate_session_name(args.name.as_deref())?;
    let rpc_mode = args.mode == Some(RunMode::Rpc);
    let json_mode = args.mode == Some(RunMode::Json);
    let stdin_is_terminal = io::stdin().is_terminal();
    let stdout_is_terminal = io::stdout().is_terminal();
    let print_mode = text_print_mode(args.print, stdin_is_terminal, stdout_is_terminal);
    if rpc_mode && args.prompt.iter().any(|argument| argument.starts_with('@')) {
        bail!("@file arguments are not supported in RPC mode");
    }
    if rpc_mode && !args.prompt.is_empty() {
        bail!("--mode rpc reads commands from stdin and does not accept an initial prompt");
    }
    if rpc_mode && !args.images.is_empty() {
        bail!(
            "--image cannot be used with --mode rpc; include image blocks in RPC prompt commands"
        );
    }
    let mut images = if rpc_mode {
        Vec::new()
    } else {
        load_cli_images(&args.images)?
    };
    let prompt_input = if rpc_mode {
        PromptInput::default()
    } else {
        prepare_prompt_input(
            std::mem::take(&mut args.prompt),
            &mut images,
            stdin_is_terminal,
        )?
    };
    let selection = match args.runtime.session.as_deref() {
        Some(selection) => Some(resolve_session_selection(&session_store, selection)?),
        None => None,
    };
    let configured_store = session_store.clone();
    if let Some(selection) = &selection {
        session_store = selection.store.clone();
    }
    let mut session_id = selection.as_ref().map(|selection| selection.id);
    if args.continue_recent {
        session_id = session_store
            .most_recent_session_id()
            .context("find most recent session")?;
    }
    let explicit_tool_dir = args.runtime.tool_dir_is_explicit();
    if let Some(id) = session_id {
        apply_resumed_session_working_directory(&mut args.runtime, &session_store, id)?;
        restore_session_model_selection(&mut args.runtime, &session_store, id)?;
    }
    let user_config_dir = user_config_dir()?;
    let (mut settings, workspace_trusted) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    if selection
        .as_ref()
        .is_some_and(|selection| selection.opened_by_path)
    {
        session_store = store_opened_by_path(session_store, Some(configured_store), &settings)?;
    }
    args.runtime.configure_action_review(&mut settings);
    let mut config = build_run_config(
        &args.runtime,
        &settings,
        &user_config_dir,
        workspace_trusted,
        RunConfigMode::Headless { load_mcp: true },
    )
    .await?;
    if session_id.is_some() && args.runtime.thinking.is_none() {
        config.thinking_selection = ThinkingSelection::Unspecified;
    }
    refresh_model_catalog_for_run_config(&config).await;
    let mut session_defaults =
        settings.session_defaults_for_model(config.provider.id(), &config.model);
    if args.runtime.ultracode {
        session_defaults.ultracode_enabled = true;
    }

    let mut plugin_manager = PluginManager::empty();
    if !args.runtime.no_plugins {
        let plugin_config = PluginLoadConfig {
            workspace: &config.tool_dir,
            user_config_dir: &user_config_dir,
            settings: &settings,
            cli_plugins: &args.runtime.plugins,
            workspace_trusted,
            trust_project: args.runtime.trust_project,
        };
        for error in load_plugins(&mut plugin_manager, &plugin_config).await {
            eprintln!("vanora: plugin: {error}");
        }
        for (plugin, path) in plugin_manager.mcp_paths() {
            match McpConfig::load_from_path(&path) {
                Ok(plugin_mcp) => {
                    for (name, server) in plugin_mcp.servers {
                        config
                            .mcp
                            .servers
                            .insert(format!("{plugin}__{name}"), server);
                    }
                }
                Err(error) => eprintln!(
                    "vanora: plugin {plugin} MCP config {}: {error:#}",
                    path.display()
                ),
            }
        }
    }
    let plugin_manager = Arc::new(plugin_manager);
    crate::runtime::plugins::set_global_plugins(Arc::clone(&plugin_manager));
    let templates = runtime_prompt_templates(
        &args.runtime,
        &settings,
        Some(&config.agent_user_dir),
        Some(plugin_manager.as_ref()),
        workspace_trusted,
    );
    let skills = runtime_skill_catalog(
        &args.runtime,
        &settings,
        Some(&config.agent_user_dir),
        Some(plugin_manager.as_ref()),
        workspace_trusted,
    );
    let switch_context = rpc::SessionSwitchContext {
        action_review_mode: args.runtime.action_review_override(),
        config: config.clone(),
        plugins: Arc::clone(&plugin_manager),
        task_completion_notification_mode: settings.task_completion_notification_mode,
        workspace_resources: workspace_resource_options(&args.runtime, user_config_dir.clone()),
    };
    // The run's Core configures conversations it creates later, such as an
    // RPC client's `new_session`, the way the run configured its own.
    let core_resources = headless_core::HeadlessResources {
        store: session_store.clone(),
        config: config.clone(),
        templates: Arc::clone(&templates),
        skills: Arc::clone(&skills),
        plugins: Arc::clone(&plugin_manager),
        resource_options: switch_context.workspace_resources.clone(),
        session_defaults,
    };
    let mut agent = if args.runtime.no_session {
        AgentSession::new(config.with_session_defaults(session_defaults))?
    } else if let Some(id) = session_id {
        if explicit_tool_dir {
            AgentSession::resume_with_tool_dir(config, session_store.clone(), id)?
        } else {
            AgentSession::resume(config, session_store.clone(), id)?
        }
    } else {
        AgentSession::create(
            config.with_session_defaults(session_defaults),
            session_store.clone(),
        )?
    };
    if selection.is_some_and(|selection| selection.opened_by_path) {
        agent.mark_opened_by_path();
    }
    agent.enable_session_search();
    agent.set_plugins(plugin_manager);
    agent.set_settings(Arc::new(settings.clone()));
    agent.set_prompt_templates(templates);
    agent.set_skill_catalog(skills);
    agent.set_workspace_resource_options(switch_context.workspace_resources.clone());
    if let Some(name) = args.name.as_deref() {
        agent.set_session_name(name)?;
    }
    if args.runtime.ultracode {
        agent.set_ultracode_enabled(true)?;
    }
    if rpc_mode {
        // The RPC client answers the conversation's approvals and questions.
        let controls = rpc::ConversationControls::take(&mut agent);
        let startup_scoped_models = agent.scoped_models().to_vec();
        let core = headless_core::HeadlessCore::start(
            core_resources,
            agent,
            crate::server::SessionFrontend::default(),
        )
        .await?;
        let result = rpc::run_bridge(&core, controls, &switch_context, startup_scoped_models).await;
        let stopped = core.stop().await;
        result?;
        stopped?;
        return Ok(ExitCode::SUCCESS);
    }
    // The conversation runs in a Core inside this process. Approvals and
    // questions go to the terminal when there is one, and fail closed when
    // there is not.
    let interactive = io::stdin().is_terminal();
    let saved_session_id = agent.session_id();
    // A Core takes at most 16 MiB of images with a prompt, but `--image` takes
    // more; larger images are resized here for the model, as the prompt would
    // have resized them anyway.
    let source_bytes = images
        .iter()
        .map(|image| image.as_bytes().len())
        .fold(0usize, usize::saturating_add);
    let images = if source_bytes > crate::runtime::MAX_PROMPT_IMAGE_SOURCE_BYTES {
        agent.resize_prompt_images(&images)?
    } else {
        images
    };
    // A text or JSON run prints the runs of its own prompts only, and ends
    // with them, so they have to wait for the agents they started.
    agent.wait_for_background_agents(HEADLESS_AGENT_WAIT);
    let frontend = crate::server::SessionFrontend {
        interactive,
        background_input: false,
        ..crate::server::SessionFrontend::default()
    };
    let core = headless_core::HeadlessCore::start(core_resources, agent, frontend).await?;
    let result = run_headless_prompts(
        &core,
        interactive,
        HeadlessPrompts {
            prompts: prompt_input
                .initial
                .into_iter()
                .chain(prompt_input.remaining)
                .collect(),
            images,
            saved_session_id,
            json_mode,
            print_mode,
            notification_mode: settings.task_completion_notification_mode,
            store: &session_store,
            tool_dir: &args.runtime.tool_dir(),
        },
    )
    .await;
    let stopped = core.stop().await;
    let exit = result?;
    stopped?;
    Ok(exit)
}

/// What a text or JSON headless run sends and how it writes the replies.
struct HeadlessPrompts<'a> {
    prompts: Vec<String>,
    images: Vec<RawImageContent>,
    saved_session_id: Option<SessionId>,
    json_mode: bool,
    print_mode: bool,
    notification_mode: crate::runtime::TaskCompletionNotificationMode,
    store: &'a SessionStore,
    tool_dir: &'a Path,
}

/// Send a text or JSON run's prompts to its conversation in `core` and write
/// the replies.
async fn run_headless_prompts(
    core: &headless_core::HeadlessCore,
    interactive: bool,
    run: HeadlessPrompts<'_>,
) -> Result<ExitCode> {
    let HeadlessPrompts {
        prompts,
        images,
        saved_session_id,
        json_mode,
        print_mode,
        notification_mode,
        store,
        tool_dir,
    } = run;
    let terminal = interactive.then(headless_prompts::InteractionAnswers::terminal);
    let mut client = headless_prompts::PromptClient::new(core.connect().await?, terminal);
    if let Some(id) = saved_session_id {
        eprintln!("session: {id}");
    }
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut text_output = TextPromptOutput {
        final_only: print_mode,
        ..TextPromptOutput::default()
    };
    let mut run_events = headless_prompts::RunEvents::default();
    if json_mode {
        write_json_line(
            &mut stdout,
            &json_session_header(saved_session_id, store, tool_dir)?,
        )?;
    }
    let mut result = Ok(());
    let mut next_images = Some(images);
    for prompt in prompts {
        let images = next_images
            .take()
            .unwrap_or_default()
            .iter()
            .map(RawImageContent::to_rpc_value)
            .collect();
        let notification_prompt = prompt.clone();
        let mut notification = TaskCompletionTracker::default();
        let mut sink = |record: &serde_json::Value| -> Result<()> {
            let event = run_events.decode(record);
            if let Some(event) = &event {
                notification.observe(event);
                if let AgentEvent::AgentSettled { aborted } = event {
                    notification.notify(
                        Some(&notification_prompt),
                        notification_mode,
                        *aborted,
                        true,
                    );
                }
            }
            if json_mode {
                if let Some(record) = headless_prompts::json_mode_record(record) {
                    write_json_line(&mut stdout, &record)?;
                }
                return Ok(());
            }
            match event {
                Some(event) => text_output.on_event(event, &mut stdout, &mut stderr),
                None => Ok(()),
            }
        };
        result = client.prompt(prompt, images, &mut sink).await;
        if result.is_err() {
            break;
        }
        if !json_mode {
            result = text_output.finish_prompt(&mut stdout, &mut stderr);
            if result.is_err() {
                break;
            }
        }
    }
    let closed = client.close().await;
    result?;
    closed?;
    if json_mode {
        Ok(ExitCode::SUCCESS)
    } else {
        text_output.finish(&mut stdout, &mut stderr)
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

#[derive(Default)]
struct TextPromptOutput {
    final_only: bool,
    wrote_text: bool,
    final_assistant: Option<serde_json::Value>,
    stop_reason: Option<String>,
    pending_error: Option<String>,
    had_failure: bool,
}

impl TextPromptOutput {
    fn on_event(
        &mut self,
        event: AgentEvent,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> Result<()> {
        match event {
            AgentEvent::Warning { message } => {
                writeln!(stderr, "[warning] {}", sanitize_terminal_text(&message))
                    .context("write agent warning")?;
            }
            AgentEvent::TextDelta { text } if !self.final_only => {
                stdout
                    .write_all(text.as_bytes())
                    .context("write assistant output")?;
                stdout.flush().context("flush assistant output")?;
                self.wrote_text = true;
            }
            AgentEvent::TurnEnd {
                stop_reason,
                error_message,
                message,
                ..
            } => {
                self.stop_reason = stop_reason;
                self.pending_error =
                    error_message
                        .filter(|message| !message.is_empty())
                        .or_else(|| match self.stop_reason.as_deref() {
                            Some(reason @ ("error" | "aborted")) => {
                                Some(format!("Request {reason}"))
                            }
                            _ => None,
                        });
                if self.final_only {
                    self.final_assistant = message;
                } else if let Some(error) = self.pending_error.take() {
                    self.had_failure = true;
                    self.finish_streamed_line(stdout)?;
                    self.report_error(stderr, &error)?;
                }
            }
            AgentEvent::AgentEnd | AgentEvent::AgentError { .. } => {
                self.finish_streamed_line(stdout)?;
            }
            AgentEvent::AgentSettled { aborted: true }
                if self.stop_reason.as_deref() != Some("aborted") =>
            {
                self.stop_reason = Some("aborted".to_owned());
                self.pending_error = Some("Request aborted".to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish_prompt(&mut self, stdout: &mut impl Write, stderr: &mut impl Write) -> Result<()> {
        let stop_reason = self.stop_reason.take();
        let pending_error = self.pending_error.take();
        let final_assistant = self.final_assistant.take();
        self.finish_streamed_line(stdout)?;

        if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
            self.had_failure = true;
            if let Some(error) = pending_error.as_deref() {
                self.report_error_for_reason(stderr, stop_reason.as_deref(), error)?;
            }
            return Ok(());
        }
        if let Some(content) = final_assistant
            .as_ref()
            .and_then(|message| message["content"].as_array())
        {
            for block in content {
                if block["type"] == "text"
                    && let Some(text) = block["text"].as_str()
                {
                    writeln!(stdout, "{text}").context("write final assistant output")?;
                }
            }
            stdout.flush().context("flush final assistant output")?;
        }
        if stop_reason.as_deref() == Some("length") {
            self.had_failure = true;
            writeln!(
                stderr,
                "Response was truncated: the model reached its output token limit."
            )
            .context("write truncation diagnostic")?;
        }
        Ok(())
    }

    fn finish(mut self, stdout: &mut impl Write, stderr: &mut impl Write) -> Result<ExitCode> {
        self.finish_prompt(stdout, stderr)?;
        Ok(if self.had_failure {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }

    fn finish_streamed_line(&mut self, stdout: &mut impl Write) -> Result<()> {
        if self.wrote_text {
            stdout.write_all(b"\n").context("write output newline")?;
            stdout.flush().context("flush output newline")?;
            self.wrote_text = false;
        }
        Ok(())
    }

    fn report_error(&self, stderr: &mut impl Write, error: &str) -> Result<()> {
        self.report_error_for_reason(stderr, self.stop_reason.as_deref(), error)
    }

    fn report_error_for_reason(
        &self,
        stderr: &mut impl Write,
        stop_reason: Option<&str>,
        error: &str,
    ) -> Result<()> {
        if self.final_only {
            writeln!(stderr, "{error}")
        } else {
            let label = if stop_reason == Some("aborted") {
                "request aborted"
            } else {
                "provider error"
            };
            writeln!(stderr, "[{label}] {error}")
        }
        .context("write provider error")
    }
}

/// Image limits for one headless prompt.
///
/// The compiled values match the historical CLI caps. Deployments can override
/// them with `VANORA_MAX_PROMPT_IMAGES`, `VANORA_MAX_IMAGE_SOURCE_BYTES`, and
/// `VANORA_MAX_TOTAL_IMAGE_SOURCE_BYTES`; the same limits apply to `--image`
/// attachments and images found in `@file` arguments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ImagePromptLimits {
    max_images: usize,
    max_source_bytes: u64,
    max_total_source_bytes: u64,
}

impl Default for ImagePromptLimits {
    fn default() -> Self {
        Self {
            max_images: 16,
            max_source_bytes: 32 * 1024 * 1024,
            max_total_source_bytes: 64 * 1024 * 1024,
        }
    }
}

impl ImagePromptLimits {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        Self {
            max_images: usize::try_from(environment_limit_from(
                &lookup,
                "VANORA_MAX_PROMPT_IMAGES",
                defaults.max_images as u64,
            ))
            .unwrap_or(defaults.max_images),
            max_source_bytes: environment_limit_from(
                &lookup,
                "VANORA_MAX_IMAGE_SOURCE_BYTES",
                defaults.max_source_bytes,
            ),
            max_total_source_bytes: environment_limit_from(
                &lookup,
                "VANORA_MAX_TOTAL_IMAGE_SOURCE_BYTES",
                defaults.max_total_source_bytes,
            ),
        }
    }

    fn configured() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }
}

/// Render a byte limit for an error message without losing a default's
/// historical "32 MiB" wording for sub-MiB deployment overrides.
fn format_byte_limit(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes} bytes")
    }
}

fn load_cli_images(paths: &[PathBuf]) -> Result<Vec<RawImageContent>> {
    let limits = ImagePromptLimits::configured();
    if paths.len() > limits.max_images {
        bail!(
            "at most {} images may be attached to one prompt",
            limits.max_images
        );
    }

    let mut total_bytes = 0u64;
    let mut images = Vec::with_capacity(paths.len());
    for path in paths {
        let file = File::open(path).with_context(|| format!("open image {}", path.display()))?;
        let length = file
            .metadata()
            .with_context(|| format!("inspect image {}", path.display()))?
            .len();
        if length > limits.max_source_bytes {
            bail!(
                "image {} exceeds the {} source limit",
                path.display(),
                format_byte_limit(limits.max_source_bytes)
            );
        }
        let remaining_total = limits.max_total_source_bytes.saturating_sub(total_bytes);
        if length > remaining_total {
            bail!(
                "attached images exceed the {} combined source limit",
                format_byte_limit(limits.max_total_source_bytes)
            );
        }

        let mut bytes = Vec::with_capacity(length as usize);
        let read_limit = limits.max_source_bytes.min(remaining_total);
        file.take(read_limit + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read image {}", path.display()))?;
        if bytes.len() as u64 > read_limit {
            if read_limit < limits.max_source_bytes {
                bail!(
                    "attached images exceed the {} combined source limit",
                    format_byte_limit(limits.max_total_source_bytes)
                );
            }
            bail!(
                "image {} grew past the {} source limit while being read",
                path.display(),
                format_byte_limit(limits.max_source_bytes)
            );
        }
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        images.push(
            RawImageContent::from_image_bytes(&bytes)
                .with_context(|| format!("read image {}", path.display()))?,
        );
    }
    Ok(images)
}

fn write_json_line(output: &mut impl Write, value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer(&mut *output, value).context("serialize JSON event")?;
    output
        .write_all(b"\n")
        .context("write JSON event delimiter")?;
    output.flush().context("flush JSON event")?;
    Ok(())
}

/// Forward blocking stdin reads from a detached OS thread. A read by
/// `tokio::io::stdin` keeps the runtime from shutting down, and with it the
/// process, until the client writes another line or closes the pipe.
fn spawn_stdin_reader() -> tokio::io::DuplexStream {
    use tokio::io::AsyncWriteExt as _;

    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    let handle = tokio::runtime::Handle::current();
    thread::Builder::new()
        .name("vanora-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut locked = stdin.lock();
            let mut buffer = [0_u8; 8 * 1024];
            loop {
                match locked.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if handle.block_on(writer.write_all(&buffer[..count])).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = handle.block_on(writer.shutdown());
        })
        .expect("spawn stdin reader thread");
    reader
}

fn unix_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

fn restore_session_model_selection(
    args: &mut RuntimeArgs,
    store: &SessionStore,
    id: SessionId,
) -> Result<()> {
    // Explicit command-line and environment selection starts a new provider
    // context. Otherwise a resumed conversation continues with the model that
    // created its transcript, even if the current default has changed.
    if args.provider.is_some()
        || args.model.is_some()
        || args.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some()
    {
        return Ok(());
    }

    let snapshot = store
        .load(id)
        .with_context(|| format!("load session {id} model selection"))?;
    let Some(selection) = crate::runtime::persisted_model_selection(&snapshot)? else {
        return Ok(());
    };
    args.provider = Some(selection.provider);
    args.model = Some(selection.model_id);
    args.api = selection
        .api
        .as_deref()
        .map(|api| api.parse::<ProviderApi>())
        .transpose()?;
    Ok(())
}

fn validate_session_name(name: Option<&str>) -> Result<()> {
    if name.is_some_and(|name| name.trim().is_empty()) {
        bail!("Session name cannot be empty");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum RunConfigMode {
    Headless { load_mcp: bool },
    CoreHost,
    Acp,
}

async fn build_run_config(
    args: &RuntimeArgs,
    settings: &VanoraSettings,
    user_config_dir: &Path,
    workspace_trusted: bool,
    mode: RunConfigMode,
) -> Result<RunConfig> {
    // The saved default model or the one of a resumed session can be newer than the bundled
    // catalog. A Core builds many configurations, and later ones keep what it refreshed since.
    static RESTORE_CATALOGS: std::sync::Once = std::sync::Once::new();
    RESTORE_CATALOGS.call_once(crate::runtime::restore_cached_model_catalogs);

    let tool_dir = args.tool_dir();
    let (model_config, model_config_warnings) = ModelConfig::load_default_lenient();
    for warning in &model_config_warnings {
        eprintln!("vanora: warning: {warning}");
    }
    let provider_name = args
        .provider
        .clone()
        .or_else(|| env::var("VANORA_PROVIDER").ok());
    let requested_provider = provider_name
        .as_deref()
        .map(|provider| {
            model_config.provider_kind(provider)?.with_context(|| {
                format!("unknown Vanora provider {provider:?}; define it in ~/.vanora/models.json")
            })
        })
        .transpose()?;
    if requested_provider.is_none()
        && (args.model.is_some()
            || args.api_key.is_some()
            || args.base_url.is_some()
            || args.google_cloud_project.is_some()
            || args.google_cloud_location.is_some())
    {
        bail!(
            "--model, --api-key, and provider-specific endpoint options require --provider or VANORA_PROVIDER"
        );
    }

    let (provider, model, auth) = if let Some(model) = args.model.as_ref() {
        let provider =
            requested_provider.context("select a provider with --provider or VANORA_PROVIDER")?;
        let auth = crate::runtime::resolve_provider_auth(
            provider.clone(),
            args.api_key.clone(),
            args.base_url.as_deref(),
            true,
        )
        .await?;
        let auth = crate::runtime::apply_configured_model_auth(&provider, model, auth).await?;
        if matches!(mode, RunConfigMode::Acp)
            && provider.is_builtin()
            && !auth.configured
            && args.base_url.is_none()
            && auth.base_url.is_none()
        {
            return Err(acp::ProviderSignInRequired.into());
        }
        (provider, model.clone(), auth)
    } else {
        let candidates = crate::runtime::configured_chat_models_with_config(
            requested_provider.clone(),
            args.api,
            args.api_key.clone(),
            args.base_url.as_deref(),
            Some(&model_config),
        )
        .await?;
        match crate::runtime::select_host_chat_model(&candidates, settings) {
            Some((selected_provider, selected_model)) => {
                let auth = crate::runtime::apply_configured_model_auth(
                    &selected_provider.provider,
                    &selected_model.id,
                    selected_provider.auth.clone(),
                )
                .await?;
                (
                    selected_provider.provider.clone(),
                    selected_model.id.clone(),
                    auth,
                )
            }
            None if matches!(mode, RunConfigMode::CoreHost)
                && requested_provider.is_none()
                && args.api.is_none()
                && env::var_os("VANORA_API_KEY").is_none() =>
            {
                let (provider, model) = crate::runtime::signed_out_placeholder_model()?;
                (
                    provider,
                    model,
                    crate::runtime::ResolvedProviderAuth::default(),
                )
            }
            None if matches!(mode, RunConfigMode::Acp) => {
                return Err(acp::ProviderSignInRequired.into());
            }
            None => {
                if let Some(requested_provider) = &requested_provider {
                    bail!(
                        "no authenticated chat model is available for provider {}; pass --model to select one explicitly",
                        requested_provider.id()
                    );
                }
                bail!(
                    "no authenticated provider chat model is available; run vanora in a terminal and sign in with /login, set a provider API key, or pass --provider and --model"
                );
            }
        }
    };
    let base_url = args.base_url.clone().or(auth.base_url);
    let api_key = auth.api_key;
    let mut request_options = auth.request_options;
    settings.apply_provider_retry_options(&mut request_options);
    let google_cloud_project = args
        .google_cloud_project
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            request_options
                .env
                .as_ref()
                .and_then(|values| values.get("GOOGLE_CLOUD_PROJECT"))
                .cloned()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            request_options
                .env
                .as_ref()
                .and_then(|values| values.get("GCLOUD_PROJECT"))
                .cloned()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            env::var("GOOGLE_CLOUD_PROJECT")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            env::var("GCLOUD_PROJECT")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let google_cloud_location = args
        .google_cloud_location
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            request_options
                .env
                .as_ref()
                .and_then(|values| values.get("GOOGLE_CLOUD_LOCATION"))
                .cloned()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            env::var("GOOGLE_CLOUD_LOCATION")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let project_root = tool_dir
        .canonicalize()
        .with_context(|| format!("resolve tool directory {}", tool_dir.display()))?;
    let thinking_selection = args
        .thinking
        .map(ThinkingArg::selection)
        .or_else(|| {
            args.session
                .is_none()
                .then(|| settings.default_thinking_selection_for_model(provider.id(), &model))?
        })
        .unwrap_or(ThinkingSelection::Unspecified);
    let mut config = RunConfig {
        provider,
        api: args.api,
        model,
        api_key,
        api_key_override: args.api_key.clone(),
        base_url_override: args.base_url.clone(),
        base_url,
        google_cloud_project,
        google_cloud_location,
        tool_dir,
        workspace_trusted,
        no_context_files: args.no_context_files,
        system_prompt: args
            .system_prompt
            .as_deref()
            .map(|value| resolve_prompt_input(value, "system prompt")),
        append_system_prompt: args
            .append_system_prompt
            .iter()
            .map(|value| resolve_prompt_input(value, "appended system prompt"))
            .collect(),
        agent_user_dir: user_config_dir.join("agents"),
        agent_project_dir: project_root.join(".vanora/agents"),
        request_options,
        thinking_selection,
        permission_mode: args.permission_mode,
        permission_preset: args
            .permission_preset
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|error| anyhow::anyhow!("{error}"))?, // validated by the clap value parser above
        sandbox_mode: args
            .sandbox_mode
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|error| anyhow::anyhow!("{error}"))?,
        approval_policy: args.approval_policy,
        auto_review: args.auto_review.then_some(true),
        tool_execution_mode: ToolExecutionMode::Parallel,
        mcp: match mode {
            RunConfigMode::Headless { load_mcp: false } => McpConfig::default(),
            _ if workspace_trusted => McpConfig::load_for_project(&project_root)?,
            _ => McpConfig::load_default()?,
        },
        scoped_models: Vec::new(),
        auto_resize_images: crate::runtime::image_auto_resize_default_at(
            &user_config_dir.join("settings.json"),
        )
        .ok()
        .flatten()
        .unwrap_or(true),
        project: None,
    };
    normalize_vertex_run_config(&mut config, args, matches!(mode, RunConfigMode::CoreHost));
    if let Some(patterns) = configured_model_patterns(args, settings)
        && !patterns.is_empty()
    {
        let resolved = config.resolve_model_scope(&patterns).await?;
        for diagnostic in &resolved.diagnostics {
            eprintln!("vanora: warning: {}", diagnostic.message);
        }
        config.scoped_models = resolved.models;
    }
    Ok(config)
}

fn uses_vertex_config(config: &RunConfig) -> bool {
    config.provider.id() == "google-vertex"
        || config.api == Some(ProviderApi::GoogleVertex)
        || config
            .provider
            .chat_apis()
            .contains(&ProviderApi::GoogleVertex)
}

/// Clear Vertex project/location fields on non-Vertex configs across all resume
/// and startup paths, and on CoreHost defer non-explicit Vertex env lookup to
/// each worker so credentials added after startup are picked up.
fn normalize_vertex_run_config(
    config: &mut RunConfig,
    args: &RuntimeArgs,
    defer_env_to_workers: bool,
) {
    if !uses_vertex_config(config) {
        config.google_cloud_project = None;
        config.google_cloud_location = None;
    } else if defer_env_to_workers {
        config.google_cloud_project = args
            .google_cloud_project
            .clone()
            .filter(|value| !value.is_empty());
        config.google_cloud_location = args
            .google_cloud_location
            .clone()
            .filter(|value| !value.is_empty());
    }
}

fn split_model_patterns(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `--models` replaces `enabledModels`; a repeated `--models` keeps the last
/// occurrence, matching Pi's argv parser.
fn configured_model_patterns(args: &RuntimeArgs, settings: &VanoraSettings) -> Option<Vec<String>> {
    args.models
        .last()
        .map(|patterns| split_model_patterns(patterns))
        .or_else(|| settings.enabled_models.clone())
}

fn resolve_prompt_input(input: &str, description: &str) -> String {
    let path = PathBuf::from(input);
    if path.exists() {
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                return contents
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&contents)
                    .to_owned();
            }
            Err(error) => eprintln!(
                "vanora: could not read {description} file {}: {error}",
                path.display()
            ),
        }
    }
    input.to_owned()
}

fn user_config_dir() -> Result<PathBuf> {
    crate::runtime::resolve_agent_dir()
        .context("cannot locate the home directory for Vanora configuration")
}

fn load_workspace_settings(
    workspace: &Path,
    user_config_dir: &Path,
) -> Result<(VanoraSettings, bool)> {
    crate::runtime::storage::migration::migrate_if_needed(user_config_dir)?;
    let trust = crate::runtime::workspace_trust::WorkspaceTrustStore::new(user_config_dir)
        .status(workspace)?;
    let settings = if trust.allows_project_resources() {
        VanoraSettings::load(&trust.workspace, user_config_dir)
    } else {
        VanoraSettings::load_user(user_config_dir)
    };
    Ok((settings, trust.allows_project_resources()))
}

fn workspace_resource_options(
    args: &RuntimeArgs,
    user_config_dir: PathBuf,
) -> crate::runtime::workspace_resources::WorkspaceResourceOptions {
    crate::runtime::workspace_resources::WorkspaceResourceOptions {
        cli_plugins: (!args.no_plugins).then(|| args.plugins.clone()),
        default_prompts: !args.no_prompt_templates,
        default_skills: !args.no_skills,
        extra_prompt_paths: args.prompt_templates.clone(),
        extra_skill_paths: args.skills.clone(),
        trust_project: args.trust_project,
        ..crate::runtime::workspace_resources::WorkspaceResourceOptions::new(user_config_dir)
    }
}

fn runtime_prompt_templates(
    args: &RuntimeArgs,
    settings: &VanoraSettings,
    agent_user_dir: Option<&Path>,
    plugins: Option<&PluginManager>,
    workspace_trusted: bool,
) -> Arc<PromptTemplates> {
    let defaults = !args.no_prompt_templates;
    let tool_dir = args.tool_dir();
    let user_dir = agent_user_dir
        .filter(|_| defaults)
        .and_then(Path::parent)
        .map(|root| root.join("prompts"));
    let mut explicit_paths = args.prompt_templates.clone();
    explicit_paths.extend(settings.prompt_paths());
    if let Some(plugins) = plugins {
        explicit_paths.extend(plugins.prompt_paths().into_iter().map(|(_, path)| path));
    }
    Arc::new(PromptTemplates::discover(
        (defaults && workspace_trusted).then_some(tool_dir.as_path()),
        user_dir.as_deref(),
        &explicit_paths,
    ))
}

fn runtime_skill_catalog(
    args: &RuntimeArgs,
    settings: &VanoraSettings,
    agent_user_dir: Option<&Path>,
    plugins: Option<&PluginManager>,
    workspace_trusted: bool,
) -> Arc<SkillCatalog> {
    let defaults = !args.no_skills;
    let tool_dir = args.tool_dir();
    let mut user_dirs = Vec::new();
    if let Some(data_dir) = agent_user_dir.filter(|_| defaults).and_then(Path::parent) {
        user_dirs.push(data_dir.join("skills"));
        if let Some(user_dir) = data_dir.parent() {
            user_dirs.push(user_dir.join(".agents/skills"));
        }
    }
    let mut explicit_paths = args.skills.clone();
    explicit_paths.extend(settings.skill_paths());
    if let Some(plugins) = plugins {
        explicit_paths.extend(plugins.skill_roots().into_iter().map(|(_, path)| path));
    }
    Arc::new(SkillCatalog::discover(
        (defaults && workspace_trusted).then_some(tool_dir.as_path()),
        &user_dirs,
        &explicit_paths,
    ))
}

/// An approval or question the conversation asks the terminal, or the
/// withdrawal of one that another answer or the run's end settled.
enum TerminalInteraction {
    Request(Box<crate::protocol::InteractionRequestMessage>),
    Withdrawn(u64),
}

/// Ask the terminal each request from `receiver` and send its answer, with
/// the request's ID, to `answers`.
fn spawn_interaction_worker(
    receiver: tokio::sync::mpsc::UnboundedReceiver<TerminalInteraction>,
    answers: tokio::sync::mpsc::UnboundedSender<(u64, InteractionResponse)>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("vanora: cannot start interaction handler: {error}");
                return;
            }
        };
        // Read stdin on its own thread so a prompt can be withdrawn while the
        // terminal waits for an answer.
        let (line_sender, lines) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                if line_sender.send(line).is_err() {
                    break;
                }
            }
        });

        runtime.block_on(answer_interactions(receiver, lines, answers));
    })
}

/// Put each request from `receiver` to the user and send what the next of
/// `lines` answer. Once the input has ended nobody can decide any more, so
/// the current request and every later one is refused.
async fn answer_interactions(
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<TerminalInteraction>,
    mut lines: tokio::sync::mpsc::UnboundedReceiver<String>,
    answers: tokio::sync::mpsc::UnboundedSender<(u64, InteractionResponse)>,
) {
    let mut queued = std::collections::VecDeque::new();
    'requests: loop {
        let (request_id, kind) = match queued.pop_front() {
            Some(request) => request,
            None => match receiver.recv().await {
                Some(TerminalInteraction::Request(request)) => (request.id, request.kind),
                Some(TerminalInteraction::Withdrawn(_)) => continue,
                None => break,
            },
        };
        // Drop lines typed before this prompt is shown; they do not answer it.
        while lines.try_recv().is_ok() {}
        // A form asks its questions one line at a time.
        let steps = interaction_prompt_steps(&kind);
        let mut replies = Vec::with_capacity(steps);
        while replies.len() < steps && print_interaction_prompt(&kind, replies.len()) {
            let input = loop {
                tokio::select! {
                    event = receiver.recv() => match event {
                        Some(TerminalInteraction::Request(request)) => {
                            queued.push_back((request.id, request.kind));
                        }
                        Some(TerminalInteraction::Withdrawn(id)) if id == request_id => {
                            eprintln!("\n[prompt withdrawn]");
                            continue 'requests;
                        }
                        Some(TerminalInteraction::Withdrawn(id)) => {
                            queued.retain(|(pending, _)| *pending != id);
                        }
                        None => break 'requests,
                    },
                    line = lines.recv() => break line,
                }
            };
            let Some(input) = input else {
                eprintln!("\n[input ended, request refused]");
                break;
            };
            replies.push(input);
        }
        let response = if replies.len() == steps {
            build_interaction_response(&kind, &replies)
        } else {
            refused_interaction(&kind)
        };
        if answers.send((request_id, response)).is_err() {
            eprintln!("vanora: could not deliver interaction response: the run ended");
            break;
        }
    }
}

/// The reply to a request that nobody can decide: an approval is denied, and
/// a question is dismissed, which fails the call that waits for it.
fn refused_interaction(kind: &InteractionKind) -> InteractionResponse {
    match kind {
        InteractionKind::Question { .. } => InteractionResponse::Answers(Vec::new()),
        InteractionKind::Permission { .. } => {
            InteractionResponse::Permission(PermissionDecision::Deny)
        }
        InteractionKind::PlanApproval { .. } => InteractionResponse::Plan(PlanDecision::Deny),
        InteractionKind::HostCoordination { .. } => InteractionResponse::HostCoordination(
            crate::protocol::host_task::HostCoordinationResponse {
                value: None,
                error: Some("Host coordination requires the terminal interface.".to_owned()),
            },
        ),
    }
}

/// How many lines answer `kind`: one per question of a form, one otherwise.
fn interaction_prompt_steps(kind: &InteractionKind) -> usize {
    kind.questions()
        .map_or(1, |questions| questions.len().max(1))
}

/// Print the prompt for one line of `kind`: question `step` of a form, or the
/// whole request otherwise.
fn print_interaction_prompt(kind: &InteractionKind, step: usize) -> bool {
    match kind {
        InteractionKind::Question { .. } => {
            let questions = kind.questions().unwrap_or_default();
            let Some(question) = questions.get(step) else {
                return false;
            };
            let mut label = if questions.len() > 1 {
                format!("Question {} of {}", step + 1, questions.len())
            } else {
                "Question".to_owned()
            };
            if let Some(header) = &question.header {
                label.push_str(&format!(" ({})", sanitize_terminal_text(header)));
            }
            eprintln!("\n{label}: {}", sanitize_terminal_text(&question.question));
            for (index, option) in question.options.iter().enumerate() {
                match &option.description {
                    Some(description) => eprintln!(
                        "  {}. {} - {}",
                        index + 1,
                        sanitize_terminal_text(&option.label),
                        sanitize_terminal_text(description)
                    ),
                    None => eprintln!("  {}. {}", index + 1, sanitize_terminal_text(&option.label)),
                }
            }
            if question.multi_select {
                eprint!("Answer (numbers separated by commas, or your own words): ");
            } else if question.options.is_empty() {
                eprint!("Answer: ");
            } else {
                eprint!("Answer (a number, or your own words): ");
            }
        }
        InteractionKind::Permission {
            tool_name,
            input,
            reason,
            prefix_rule,
            ..
        } => {
            eprintln!(
                "\nPermission request: {}",
                sanitize_terminal_text(tool_name)
            );
            if let Some(reason) = reason {
                eprintln!("Reason: {}", sanitize_terminal_text(reason));
            }
            if kind.is_resource_request() || kind.is_scoped_permission() {
                eprintln!("Input: {input:#}");
            } else {
                eprintln!("Input: {input}");
            }
            if kind.is_resource_request() {
                eprint!(
                    "Additional sandbox access. [a]llow for this turn, allow for this [s]ession, [d]eny: "
                );
            } else if kind.is_scoped_permission() {
                eprint!(
                    "Extra access applies to this sandboxed command only. [a]llow once or [d]eny? "
                );
            } else if !kind.allows_session() {
                eprint!("[a]llow once or [d]eny? ");
            } else if let Some(prefix) = prefix_rule {
                eprintln!(
                    "Command prefix: {}",
                    sanitize_terminal_text(&prefix.join(" "))
                );
                eprint!("[a]llow once, [s]ession, [p]refix for session, [d]eny: ");
            } else {
                eprint!("[a]llow once, [s]ession, [d]eny: ");
            }
        }
        InteractionKind::PlanApproval { plan } => {
            eprintln!("\nPlan approval requested:");
            eprintln!("{}", sanitize_terminal_text(plan));
            eprint!("[e]xecute, [k]eep planning, [d]eny: ");
        }
        InteractionKind::HostCoordination { .. } => return false,
    }
    io::stderr().flush().is_ok()
}

/// The reply `lines` give: one line per question of a form, one line for any
/// other request.
fn build_interaction_response(kind: &InteractionKind, lines: &[String]) -> InteractionResponse {
    let input = lines.first().map(String::as_str).unwrap_or_default();
    match kind {
        InteractionKind::Question { .. } => {
            let questions = kind.questions().unwrap_or_default();
            InteractionResponse::Answers(
                questions
                    .iter()
                    .enumerate()
                    .map(|(index, question)| {
                        crate::protocol::ask::parse_text_answer(
                            question,
                            lines.get(index).map(String::as_str).unwrap_or_default(),
                        )
                    })
                    .collect(),
            )
        }
        InteractionKind::Permission { prefix_rule, .. } => {
            let decision = match input.trim().to_ascii_lowercase().as_str() {
                "a" | "allow" | "turn" | "allow-turn" | "allow_turn" | "1"
                    if kind.is_resource_request() =>
                {
                    PermissionDecision::AllowTurn
                }
                "s" | "session" | "allow_resources_session" | "2" if kind.is_resource_request() => {
                    PermissionDecision::AllowResourcesSession
                }
                _ if kind.is_resource_request() => PermissionDecision::Deny,
                "a" | "allow" | "allow-once" | "once" | "1" if kind.is_scoped_permission() => {
                    PermissionDecision::AllowScopedOnce
                }
                _ if kind.is_scoped_permission() => PermissionDecision::Deny,
                "a" | "allow" | "allow-once" | "once" | "1" => PermissionDecision::AllowOnce,
                _ if !kind.allows_session() => PermissionDecision::Deny,
                "p" | "prefix" | "4" if prefix_rule.is_some() => PermissionDecision::AllowPrefix,
                "s" | "session" | "allow-session" | "2" => PermissionDecision::AllowSession,
                _ => PermissionDecision::Deny,
            };
            InteractionResponse::Permission(decision)
        }
        InteractionKind::PlanApproval { .. } => {
            let decision = match input.trim().to_ascii_lowercase().as_str() {
                "e" | "execute" | "run" | "1" => PlanDecision::Execute,
                "k" | "keep-planning" | "keep_planning" | "keep" | "2" => {
                    PlanDecision::KeepPlanning
                }
                _ => PlanDecision::Deny,
            };
            InteractionResponse::Plan(decision)
        }
        InteractionKind::HostCoordination { .. } => refused_interaction(kind),
    }
}

#[derive(Default)]
struct PromptInput {
    initial: Option<String>,
    remaining: Vec<String>,
}

const MAX_AT_FILE_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_AT_FILE_TOTAL_TEXT_BYTES: u64 = 16 * 1024 * 1024;

fn has_supported_image_signature(prefix: &[u8]) -> bool {
    prefix.starts_with(b"\x89PNG\r\n\x1a\n")
        || prefix.starts_with(&[0xff, 0xd8, 0xff])
        || (prefix.starts_with(b"BM") && prefix.get(6..10) == Some(&[0; 4]))
        || prefix.starts_with(b"GIF87a")
        || prefix.starts_with(b"GIF89a")
        || (prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WEBP")
}

/// Build Pi's one-shot prompt sequence: stdin, `@file` contents, then the
/// first positional message as the initial prompt, followed by the rest.
fn prepare_prompt_input(
    arguments: Vec<String>,
    images: &mut Vec<RawImageContent>,
    stdin_is_terminal: bool,
) -> Result<PromptInput> {
    use std::fmt::Write as _;

    let limits = ImagePromptLimits::configured();
    let mut file_arguments = Vec::new();
    let mut messages = Vec::new();
    for argument in arguments {
        if let Some(path) = argument.strip_prefix('@') {
            file_arguments.push(path.to_owned());
        } else {
            messages.push(argument);
        }
    }

    let mut file_text = String::new();
    let mut total_text_bytes = 0u64;
    for file_argument in file_arguments {
        if file_argument.is_empty() {
            bail!("@file requires a path");
        }
        let path = PathBuf::from(&file_argument);
        let path = if path.is_absolute() {
            path
        } else {
            env::current_dir()
                .context("resolve @file from the current directory")?
                .join(path)
        };
        let mut file = File::open(&path)
            .with_context(|| format!("file not found for @{file_argument}: {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("inspect @file {}", path.display()))?;
        if !metadata.is_file() {
            bail!("file not found for @{file_argument}: {}", path.display());
        }
        let declared_len = metadata.len();
        if declared_len == 0 {
            continue;
        }
        if declared_len > limits.max_source_bytes {
            bail!(
                "@{} exceeds the {} file limit",
                path.display(),
                format_byte_limit(limits.max_source_bytes)
            );
        }

        // Sniff the header before allocating large buffers so oversized text files fail fast.
        let mut prefix = [0u8; 16];
        let prefix_len = file
            .read(&mut prefix)
            .with_context(|| format!("read @file {}", path.display()))?;
        if prefix_len == 0 {
            continue;
        }
        let looks_like_image = has_supported_image_signature(&prefix[..prefix_len]);
        let read_limit = if looks_like_image {
            limits.max_source_bytes
        } else {
            MAX_AT_FILE_TEXT_BYTES
        };
        if declared_len > read_limit {
            bail!(
                "@{} exceeds the {} MiB text file limit",
                path.display(),
                MAX_AT_FILE_TEXT_BYTES / (1024 * 1024)
            );
        }

        let remaining_limit = read_limit.saturating_sub(prefix_len as u64);
        let capacity = (declared_len.min(read_limit) as usize).max(prefix_len);
        let mut bytes = Vec::with_capacity(capacity);
        bytes.extend_from_slice(&prefix[..prefix_len]);
        file.take(remaining_limit + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read @file {}", path.display()))?;
        if bytes.len() as u64 > read_limit {
            if looks_like_image {
                bail!(
                    "@{} grew past the {} image limit while being read",
                    path.display(),
                    format_byte_limit(limits.max_source_bytes)
                );
            }
            bail!(
                "@{} exceeds the {} MiB text file limit",
                path.display(),
                MAX_AT_FILE_TEXT_BYTES / (1024 * 1024)
            );
        }

        // A small uncompressed image can consist entirely of valid UTF-8 bytes.
        // Printable text mentioning a format signature still belongs in the text attachment.
        if let Ok(contents) = std::str::from_utf8(&bytes)
            && !(looks_like_image && bytes.contains(&0))
        {
            let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
            if contents.len() as u64 > MAX_AT_FILE_TEXT_BYTES {
                bail!(
                    "@{} exceeds the {} MiB text file limit",
                    path.display(),
                    MAX_AT_FILE_TEXT_BYTES / (1024 * 1024)
                );
            }
            total_text_bytes = total_text_bytes.saturating_add(contents.len() as u64);
            if total_text_bytes > MAX_AT_FILE_TOTAL_TEXT_BYTES {
                bail!(
                    "@file text attachments exceed the {} MiB combined limit",
                    MAX_AT_FILE_TOTAL_TEXT_BYTES / (1024 * 1024)
                );
            }
            file_text.reserve(contents.len() + 64);
            let _ = writeln!(file_text, "<file name=\"{}\">", path.display());
            file_text.push_str(contents);
            file_text.push_str("\n</file>\n");
        } else {
            let image = RawImageContent::from_image_bytes(&bytes).with_context(|| {
                format!(
                    "@{} is neither UTF-8 text nor a supported image",
                    path.display()
                )
            })?;
            if images.len() >= limits.max_images {
                bail!(
                    "at most {} images may be attached to one prompt",
                    limits.max_images
                );
            }
            let _ = writeln!(file_text, "<file name=\"{}\"></file>", path.display());
            images.push(image);
        }
    }

    let mut stdin_prompt = String::new();
    if !stdin_is_terminal {
        io::stdin()
            .read_to_string(&mut stdin_prompt)
            .context("read prompt from stdin")?;
        stdin_prompt = stdin_prompt.trim_end_matches(['\r', '\n']).to_owned();
    }

    let mut parts = Vec::new();
    if !stdin_prompt.is_empty() {
        parts.push(stdin_prompt);
    }
    if !file_text.is_empty() {
        parts.push(file_text);
    }
    let mut messages = messages.into_iter();
    if let Some(first) = messages.next()
        && (!first.is_empty() || !parts.is_empty())
    {
        parts.push(first);
    }
    let initial = match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(parts.concat()),
    };
    Ok(PromptInput {
        initial,
        remaining: messages.collect(),
    })
}

#[derive(Clone)]
struct SessionSelection {
    store: SessionStore,
    id: SessionId,
    opened_by_path: bool,
}

fn resolve_session_selection(store: &SessionStore, selection: &str) -> Result<SessionSelection> {
    if selection.trim().is_empty() {
        bail!("session ID or path cannot be empty");
    }
    let path_like = selection.contains('/')
        || selection.contains('\\')
        || selection.ends_with(".jsonl")
        || Path::new(selection).is_file();
    if path_like {
        let path = Path::new(selection);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir()
                .context("resolve session file path")?
                .join(path)
        };
        if !path.is_file() {
            bail!("session file not found: {}", path.display());
        }
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
            .with_context(|| format!("session file name must end in .jsonl: {}", path.display()))?
            .parse::<SessionId>()
            .with_context(|| {
                format!(
                    "session file name must be a full session ID: {}",
                    path.display()
                )
            })?;
        let expected_name = format!("{id}.jsonl");
        ensure!(
            path.file_name() == Some(std::ffi::OsStr::new(&expected_name)),
            "session file {} must be named {expected_name}",
            path.display()
        );
        let sessions_dir = path
            .parent()
            .context("session file path has no parent directory")?;
        let store = SessionStore::from_sessions_dir(sessions_dir);
        return Ok(SessionSelection {
            store,
            id,
            opened_by_path: true,
        });
    }

    if let Ok(id) = selection.parse::<SessionId>() {
        return Ok(SessionSelection {
            store: store.clone(),
            id,
            opened_by_path: false,
        });
    }

    let prefix = selection.to_ascii_lowercase();
    let matches = store
        .list_session_ids()
        .context("list saved sessions")?
        .into_iter()
        .filter(|id| id.to_string().starts_with(&prefix))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok(SessionSelection {
            store: store.clone(),
            id: *id,
            opened_by_path: false,
        }),
        [] => bail!("no session matches {selection:?}"),
        _ => bail!(
            "session ID prefix {selection:?} is ambiguous (matches {} sessions)",
            matches.len()
        ),
    }
}

/// Prepare the store of a session file the user named to resume sessions.
/// Permissions recorded in a file only count if it lies in one of the user's
/// own session directories: the default one, the one configured for the folder
/// Vanora started in, or the one `settings` name for the session's workspace.
fn store_opened_by_path(
    store: SessionStore,
    configured: Option<SessionStore>,
    settings: &VanoraSettings,
) -> Result<SessionStore> {
    // The first one keeps the checkpoints of such a session, so it has to be
    // the same whichever way the file is opened.
    let mut own = Vec::from_iter(SessionStore::user().ok());
    own.extend(configured);
    if settings.session_dir.is_some() {
        own.push(settings.session_store()?);
    }
    Ok(store.opened_by_path(&own))
}

/// Adopt the resumed session's recorded working directory before project
/// settings, MCP configuration, and resource discovery run. An explicit
/// `--tool-dir` keeps the caller's directory.
fn apply_resumed_session_working_directory(
    args: &mut RuntimeArgs,
    store: &SessionStore,
    id: SessionId,
) -> Result<()> {
    if args.tool_dir_is_explicit() {
        return Ok(());
    }
    let snapshot = store
        .load(id)
        .with_context(|| format!("load session {id} working directory"))?;
    if let Some(cwd) = crate::runtime::session_working_directory(&snapshot) {
        args.tool_dir = Some(cwd);
    }
    Ok(())
}

/// Best-effort startup refresh for the selected built-in provider. Failures
/// are reported by the shared helper and never block session creation.
async fn refresh_model_catalog_for_run_config(config: &RunConfig) {
    if !config.provider.is_builtin()
        || crate::runtime::is_signed_out_model(config.provider.id(), &config.model)
    {
        return;
    }
    crate::runtime::refresh_provider_model_catalog(
        config.provider.id(),
        (!config.api_key.is_empty()).then_some(config.api_key.as_str()),
        config.base_url.as_deref(),
    )
    .await;
}

/// Refresh the remote model catalog for every provider with a stored or environment credential.
async fn update_model_catalogs() -> Result<()> {
    let mut provider_ids = authenticated_provider_ids()?;
    for provider in login_providers(None)? {
        if provider.status.is_some() {
            provider_ids.push(provider.id.to_owned());
        }
    }
    provider_ids.sort();
    provider_ids.dedup();
    if provider_ids.is_empty() {
        println!("No authenticated providers; nothing to update");
        return Ok(());
    }
    let mut refreshed = 0;
    for provider_id in &provider_ids {
        if crate::runtime::refresh_provider_model_catalog_with_timeout(
            provider_id,
            None,
            None,
            std::time::Duration::from_millis(crate::runtime::MODEL_CATALOG_REFRESH_TIMEOUT_MS),
        )
        .await
        {
            refreshed += 1;
        }
    }
    println!(
        "Updated model catalogs for {refreshed}/{} provider(s)",
        provider_ids.len()
    );
    Ok(())
}

fn json_session_header(
    session_id: Option<SessionId>,
    store: &SessionStore,
    tool_dir: &Path,
) -> Result<serde_json::Value> {
    let (timestamp_ms, parent_session, stored_cwd) = match session_id {
        Some(id) => match store.load(id) {
            Ok(snapshot) => (
                snapshot.created_at_ms,
                snapshot
                    .metadata
                    .0
                    .get("parentSession")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                snapshot
                    .metadata
                    .0
                    .get("cwd")
                    .and_then(serde_json::Value::as_str)
                    .map(PathBuf::from),
            ),
            Err(_) => (unix_timestamp_ms(), None, None),
        },
        None => (unix_timestamp_ms(), None, None),
    };
    let cwd = match stored_cwd {
        Some(cwd) => cwd,
        None => tool_dir
            .canonicalize()
            .context("canonicalize tool directory for session header")?,
    };
    let mut header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": session_id.map(|id| id.to_string()),
        "timestamp": rpc::pi_iso_timestamp(timestamp_ms)
            .context("format JSON session header timestamp")?,
        "cwd": cwd.to_string_lossy().into_owned(),
    });
    if let Some(parent_session) = parent_session {
        header["parentSession"] = serde_json::json!(parent_session);
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that the client and server rustls configs used by the WebSocket
    /// clients and HTTPS listener build from the process-wide default the CLI
    /// installs. Building explicitly selects the default provider, so a
    /// missing or incompatible install fails here.
    #[test]
    fn tls_configs_without_a_provider_build_on_ring() {
        install_tls_crypto_provider();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
                .expect("self-signed certificate");
        let certificate = cert.der().clone();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(certificate.clone())
            .expect("trusted self-signed certificate");
        let _client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());
        let _server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key.into())
            .expect("server config with the default provider");
    }

    #[test]
    fn plan_approval_keys_map_to_plan_decisions() {
        let kind = InteractionKind::PlanApproval {
            plan: "1. Port the plan prompt".to_owned(),
        };
        for (input, decision) in [
            ("e", PlanDecision::Execute),
            ("execute\n", PlanDecision::Execute),
            ("1", PlanDecision::Execute),
            ("k", PlanDecision::KeepPlanning),
            ("keep-planning", PlanDecision::KeepPlanning),
            ("2", PlanDecision::KeepPlanning),
            ("d", PlanDecision::Deny),
            ("s", PlanDecision::Deny),
            ("a", PlanDecision::Deny),
            ("", PlanDecision::Deny),
            ("nonsense", PlanDecision::Deny),
        ] {
            assert_eq!(
                build_interaction_response(&kind, &[input.to_owned()]),
                InteractionResponse::Plan(decision),
                "input {input:?}"
            );
        }

        use PermissionDecision::*;
        for (tool, once_only, input, decision) in [
            ("bash", false, "s", AllowSession),
            ("bash", true, "session", Deny),
            ("bash", true, "a", AllowOnce),
            ("request_permissions", false, "a", AllowTurn),
            ("request_permissions", false, "s", AllowResourcesSession),
            ("request_permissions", false, "once", Deny),
        ] {
            let permission = InteractionKind::Permission {
                reason: None,
                prefix_rule: None,
                tool_name: tool.to_owned(),
                input: serde_json::json!({}),
                requested_by: None,
                owner_only: tool == "request_permissions",
                once_only,
            };
            assert_eq!(
                build_interaction_response(&permission, &[input.to_owned()]),
                InteractionResponse::Permission(decision),
                "{tool} once_only={once_only}, input {input:?}"
            );
        }
    }

    #[test]
    fn a_form_takes_one_line_per_question() {
        use crate::runtime::{AskAnswer, AskOption, AskQuestion};
        let kind = InteractionKind::ask(vec![
            AskQuestion {
                question: "Which database?".to_owned(),
                header: Some("Database".to_owned()),
                options: ["Postgres", "SQLite"]
                    .map(|label| AskOption {
                        label: label.to_owned(),
                        description: None,
                    })
                    .to_vec(),
                multi_select: false,
            },
            AskQuestion {
                question: "Which features?".to_owned(),
                header: None,
                options: ["Auth", "Audit log", "Webhooks"]
                    .map(|label| AskOption {
                        label: label.to_owned(),
                        description: None,
                    })
                    .to_vec(),
                multi_select: true,
            },
            AskQuestion::free_text("Anything else?"),
        ]);
        assert_eq!(interaction_prompt_steps(&kind), 3);
        assert_eq!(
            interaction_prompt_steps(&InteractionKind::PlanApproval {
                plan: String::new()
            }),
            1
        );
        assert_eq!(
            build_interaction_response(
                &kind,
                &["2".to_owned(), "1, 3".to_owned(), "ship it".to_owned()]
            ),
            InteractionResponse::Answers(vec![
                AskAnswer::option("SQLite"),
                AskAnswer {
                    selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                    text: None,
                },
                AskAnswer::text("ship it"),
            ])
        );
    }

    #[tokio::test]
    async fn the_end_of_input_refuses_the_current_and_every_later_request() {
        let (requests, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (input, lines) = tokio::sync::mpsc::unbounded_channel();
        let (answers, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let answering = tokio::spawn(answer_interactions(receiver, lines, answers));
        drop(input);
        let permission = InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "bash".to_owned(),
            input: serde_json::json!({"command": "ls"}),
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        let question = InteractionKind::ask(vec![crate::runtime::AskQuestion::free_text("Why?")]);
        for (id, kind) in [(1, permission), (2, question)] {
            requests
                .send(TerminalInteraction::Request(Box::new(
                    crate::protocol::InteractionRequestMessage {
                        message_type: crate::protocol::InteractionRequestType::Request,
                        id,
                        kind,
                        deferred: false,
                        submission_ref: None,
                        tool_call_id: None,
                    },
                )))
                .expect("the requests are still read");
        }
        assert_eq!(
            replies.recv().await,
            Some((1, InteractionResponse::Permission(PermissionDecision::Deny)))
        );
        assert_eq!(
            replies.recv().await,
            Some((2, InteractionResponse::Answers(Vec::new())))
        );
        drop(requests);
        answering.await.expect("the loop ends with the run");
    }

    #[cfg(feature = "tui")]
    fn argv(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[cfg(feature = "tui")]
    #[test]
    fn plain_invocation_opens_the_tui_only_when_both_streams_are_terminals() {
        assert!(tui_requested(&argv(&["vanora"]), true, true));
        assert!(!tui_requested(&argv(&["vanora"]), false, true));
        assert!(!tui_requested(&argv(&["vanora"]), true, false));
        assert!(!tui_requested(&argv(&["vanora"]), false, false));
    }

    #[test]
    fn non_interactive_text_output_uses_print_semantics() {
        assert!(text_print_mode(false, false, true));
        assert!(text_print_mode(false, true, false));
        assert!(text_print_mode(true, true, true));
        assert!(!text_print_mode(false, true, true));
    }

    #[cfg(feature = "tui")]
    #[test]
    fn tui_options_route_to_the_tui() {
        for args in [
            &["vanora", "--print", "hi"][..],
            &["vanora", "-p", "hi"],
            &["vanora", "--mode", "json"],
            &["vanora", "--mode=rpc"],
            &["vanora", "--mode", "mcp"],
            &["vanora", "--mode=mcp"],
            &["vanora", "--list-sessions"],
            &["vanora", "--export", "id"],
            &["vanora", "--no-session"],
            &["vanora", "--session", "id"],
            &["vanora", "--session=id"],
            &["vanora", "plugin", "list"],
            &[
                "vanora",
                "plugin",
                "reload",
                "--server",
                "http://127.0.0.1:7717",
            ],
            &["vanora", "hello"],
        ] {
            assert!(!tui_requested(&argv(args), true, true), "{args:?}");
        }
        for args in [
            &["vanora", "--resume", "00000000-0000-4000-8000-000000000000"][..],
            &["vanora", "--server", "http://127.0.0.1:1"],
            &[
                "vanora",
                "--server",
                "http://127.0.0.1:1",
                "--session",
                "id",
            ],
            &["vanora", "--new-session", "--server", "http://127.0.0.1:1"],
            &["vanora", "--use-theme", "dark"],
            &["vanora", "--permissions", "read-only"],
        ] {
            assert!(tui_requested(&argv(args), true, true), "{args:?}");
        }
        assert!(!tui_requested(
            &argv(&["vanora", "--resume", "00000000-0000-4000-8000-000000000000"]),
            false,
            false
        ));
        assert!(!tui_requested(
            &argv(&["vanora", "--resume", "00000000-0000-4000-8000-000000000000"]),
            true,
            false
        ));
    }

    #[test]
    fn prompt_input_puts_stdin_and_files_before_the_first_message() {
        let directory =
            std::env::temp_dir().join(format!("vanora-prompt-input-{}", SessionId::new()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("context.txt");
        std::fs::write(&file, "file contents").unwrap();
        let mut images = Vec::new();
        let input = prepare_prompt_input(
            vec![
                format!("@{}", file.display()),
                "first prompt".to_owned(),
                "second prompt".to_owned(),
            ],
            &mut images,
            true,
        )
        .unwrap();
        let initial = input.initial.unwrap();
        let file_at = initial.find("file contents").expect("file contents");
        let prompt_at = initial.find("first prompt").expect("first prompt");
        assert!(file_at < prompt_at);
        assert_eq!(input.remaining, vec!["second prompt"]);

        let mut images = Vec::new();
        let empty = prepare_prompt_input(Vec::new(), &mut images, true).unwrap();
        assert!(empty.initial.is_none());
        assert!(empty.remaining.is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn image_prompt_limits_keep_the_cli_defaults_and_follow_environment_overrides() {
        let defaults = ImagePromptLimits::from_lookup(|_: &str| None);
        assert_eq!(
            defaults,
            ImagePromptLimits {
                max_images: 16,
                max_source_bytes: 32 * 1024 * 1024,
                max_total_source_bytes: 64 * 1024 * 1024,
            }
        );

        let overridden = ImagePromptLimits::from_lookup(|key| match key {
            "VANORA_MAX_PROMPT_IMAGES" => Some("2".to_owned()),
            "VANORA_MAX_IMAGE_SOURCE_BYTES" => Some("1024".to_owned()),
            "VANORA_MAX_TOTAL_IMAGE_SOURCE_BYTES" => Some("2048".to_owned()),
            _ => None,
        });
        assert_eq!(
            overridden,
            ImagePromptLimits {
                max_images: 2,
                max_source_bytes: 1024,
                max_total_source_bytes: 2048,
            }
        );
    }

    #[test]
    fn models_flag_overrides_enabled_models_including_with_an_empty_scope() {
        let settings = VanoraSettings {
            enabled_models: Some(vec!["anthropic/*".to_owned()]),
            ..VanoraSettings::default()
        };
        let without_flag = Args::try_parse_from(["vanora", "--print"]).unwrap();
        assert_eq!(
            configured_model_patterns(&without_flag.runtime, &settings),
            Some(vec!["anthropic/*".to_owned()])
        );

        let comma_flag =
            Args::try_parse_from(["vanora", "--print", "--models", "openrouter/*,local/*"])
                .unwrap();
        assert_eq!(
            configured_model_patterns(&comma_flag.runtime, &settings),
            Some(vec!["openrouter/*".to_owned(), "local/*".to_owned()])
        );

        let empty_flag = Args::try_parse_from(["vanora", "--print", "--models", ""]).unwrap();
        assert_eq!(
            configured_model_patterns(&empty_flag.runtime, &settings),
            Some(Vec::new())
        );
    }

    #[test]
    fn resumed_session_uses_stored_cwd_unless_tool_dir_is_explicit() {
        let parent = std::env::temp_dir().join(format!("vanora-resume-cwd-{}", SessionId::new()));
        let project = parent.join("project-a");
        let elsewhere = parent.join("project-b");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let project = project.canonicalize().unwrap();
        let store = SessionStore::project(&project);
        let snapshot = store
            .create(crate::runtime::SessionMetadata::new(serde_json::json!({
                "cwd": project
            })))
            .unwrap();

        let mut implicit = Args::try_parse_from(["vanora", "--print"]).unwrap();
        apply_resumed_session_working_directory(&mut implicit.runtime, &store, snapshot.id)
            .unwrap();
        assert_eq!(implicit.runtime.tool_dir(), project);

        let mut explicit = Args::try_parse_from([
            "vanora",
            "--print",
            "--tool-dir",
            elsewhere.to_str().unwrap(),
        ])
        .unwrap();
        apply_resumed_session_working_directory(&mut explicit.runtime, &store, snapshot.id)
            .unwrap();
        assert_eq!(explicit.runtime.tool_dir(), elsewhere);
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn settings_skill_and_prompt_paths_are_discovered() {
        let directory = std::env::temp_dir().join(format!("vanora-resources-{}", SessionId::new()));
        let workspace = directory.join("workspace");
        let prompts = directory.join("configured-prompts");
        let skills = directory.join("configured-skills");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(prompts.join("ship.md"), "Ship it.").unwrap();
        std::fs::write(
            skills.join("review.md"),
            "---\nname: review\ndescription: Review work\n---\nReview.",
        )
        .unwrap();
        let settings = VanoraSettings {
            prompts: Some(vec![prompts.to_string_lossy().into_owned()]),
            skills: Some(vec![skills.to_string_lossy().into_owned()]),
            ..VanoraSettings::default()
        };
        let args = Args::try_parse_from([
            "vanora",
            "--print",
            "--tool-dir",
            workspace.to_str().unwrap(),
        ])
        .unwrap();
        let agent_user_dir = directory.join("user/agents");
        let templates =
            runtime_prompt_templates(&args.runtime, &settings, Some(&agent_user_dir), None, true);
        let skills =
            runtime_skill_catalog(&args.runtime, &settings, Some(&agent_user_dir), None, true);
        assert!(templates.commands().any(|command| command.name == "ship"));
        assert!(skills.iter().any(|skill| skill.name == "review"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn print_mode_emits_every_prompt_and_preserves_failure_exit_code() {
        let turn_event =
            |stop_reason: &str, text: Option<&str>, error: Option<&str>| AgentEvent::TurnEnd {
                turn: 1,
                tool_calls: 0,
                usage: None,
                stop_reason: Some(stop_reason.to_owned()),
                response_id: None,
                error_message: error.map(str::to_owned),
                message: text.map(|text| {
                    serde_json::json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": text}],
                    })
                }),
                tool_results: Vec::new(),
            };

        // Two successful prompts both emit their final responses in order.
        let mut output = TextPromptOutput {
            final_only: true,
            ..TextPromptOutput::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        output
            .on_event(
                turn_event("toolUse", Some("intermediate"), None),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
        output
            .on_event(
                turn_event("stop", Some("first answer"), None),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
        output.finish_prompt(&mut stdout, &mut stderr).unwrap();
        output
            .on_event(
                turn_event("stop", Some("second answer"), None),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
        output.finish_prompt(&mut stdout, &mut stderr).unwrap();
        assert_eq!(
            output.finish(&mut stdout, &mut stderr).unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(stdout, b"first answer\nsecond answer\n");
        assert!(stderr.is_empty());

        // First prompt fails and second prompt succeeds -> exit code remains FAILURE.
        let mut output = TextPromptOutput {
            final_only: true,
            ..TextPromptOutput::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        output
            .on_event(
                turn_event("error", None, Some("rate limited")),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
        output.finish_prompt(&mut stdout, &mut stderr).unwrap();
        output
            .on_event(
                turn_event("stop", Some("later answer"), None),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
        output.finish_prompt(&mut stdout, &mut stderr).unwrap();
        assert_eq!(
            output.finish(&mut stdout, &mut stderr).unwrap(),
            ExitCode::FAILURE
        );
        assert_eq!(stdout, b"later answer\n");
        assert!(!stderr.is_empty());

        // An aborted settle suppresses the last turn and fails the run.
        let mut output = TextPromptOutput {
            final_only: true,
            ..TextPromptOutput::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for event in [
            turn_event("toolUse", Some("Incomplete response"), None),
            AgentEvent::AgentSettled { aborted: true },
        ] {
            output.on_event(event, &mut stdout, &mut stderr).unwrap();
        }
        assert_eq!(
            output.finish(&mut stdout, &mut stderr).unwrap(),
            ExitCode::FAILURE
        );
        assert!(stdout.is_empty());
    }

    #[test]
    fn at_file_recognizes_a_utf8_compatible_bitmap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("black.bmp");
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(1, 1))
            .write_to(&mut encoded, image::ImageFormat::Bmp)
            .unwrap();
        let bytes = encoded.into_inner();
        assert!(std::str::from_utf8(&bytes).is_ok());
        assert!(has_supported_image_signature(&bytes[..16]));
        std::fs::write(&path, &bytes).unwrap();

        let mut images = Vec::new();
        let input =
            prepare_prompt_input(vec![format!("@{}", path.display())], &mut images, true).unwrap();
        assert_eq!(images[0].mime_type(), "image/bmp");
        assert_eq!(images[0].as_bytes(), bytes);
        assert!(!input.initial.unwrap().contains('\0'));
    }

    #[test]
    fn at_file_rejects_oversized_text_files() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.txt");
        let file = File::create(&huge).unwrap();
        file.set_len(MAX_AT_FILE_TEXT_BYTES + 1).unwrap();

        let mut images = Vec::new();
        let error = prepare_prompt_input(vec![format!("@{}", huge.display())], &mut images, true)
            .err()
            .expect("oversized @file must fail");
        assert!(
            error.to_string().contains("text file limit"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn normalize_vertex_run_config_clears_non_vertex_fields_consistently() {
        let make_config = |provider: &str| RunConfig {
            provider: provider.parse().unwrap(),
            api: None,
            model: "test-model".to_owned(),
            api_key: String::new(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: Some("env-project".to_owned()),
            google_cloud_location: Some("us-central1".to_owned()),
            tool_dir: PathBuf::from("."),
            workspace_trusted: false,
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: PathBuf::from("."),
            agent_project_dir: PathBuf::from("."),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: PermissionMode::Ask,
            permission_preset: None,
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            tool_execution_mode: ToolExecutionMode::Parallel,
            mcp: McpConfig::default(),
            scoped_models: Vec::new(),
            auto_resize_images: true,
            project: None,
        };
        let args = Args::try_parse_from(["vanora", "--print"]).unwrap().runtime;

        // Non-Vertex configs drop google_cloud_project/location in both headless and CoreHost modes.
        for defer in [false, true] {
            let mut config = make_config("openai");
            normalize_vertex_run_config(&mut config, &args, defer);
            assert_eq!(config.google_cloud_project, None);
            assert_eq!(config.google_cloud_location, None);
        }

        // Vertex configs preserve env values in headless mode, and defer non-explicit values on CoreHost.
        let mut headless_vertex = make_config("google-vertex");
        normalize_vertex_run_config(&mut headless_vertex, &args, false);
        assert_eq!(
            headless_vertex.google_cloud_project.as_deref(),
            Some("env-project")
        );
        assert_eq!(
            headless_vertex.google_cloud_location.as_deref(),
            Some("us-central1")
        );

        let mut server_vertex = make_config("google-vertex");
        normalize_vertex_run_config(&mut server_vertex, &args, true);
        assert_eq!(server_vertex.google_cloud_project, None);
        assert_eq!(server_vertex.google_cloud_location, None);
    }
}
