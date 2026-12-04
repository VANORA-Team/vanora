//! Headless command-line frontend for the shared Vanora runtime.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, IsTerminal, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{ArgAction, ArgGroup, Args as ClapArgs, Parser, Subcommand, ValueEnum};
use vanora_core::{
    ActionReviewMode, AgentEvent, AgentSession, DEFAULT_SESSION_SEARCH_LIMIT, InteractionClient,
    InteractionEvent, InteractionKind, InteractionReceiver, InteractionResponse, McpConfig,
    ModelConfig, PermissionDecision, PermissionMode, PlanDecision, PromptTemplates, ProviderApi,
    RawImageContent, RunConfig, SessionId, SessionStore, SkillCatalog,
    TaskCompletionNotificationMode, TaskCompletionOutcome, ThinkingLevel, ThinkingSelection,
    ToolExecutionMode, VanoraSettings, authenticated_provider_ids, login_providers,
    notify_task_completion,
    plugins::{PluginLoadConfig, PluginManager, load_plugins},
    search_session_history,
};

mod acp;
mod computer_use;
mod json_admin;
mod json_events;
mod mcp;
mod plugin_cmd;
mod relay;
mod remote_control;
mod rpc;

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

    /// Provider reasoning effort. `off` clears provider-configured reasoning.
    #[arg(long, value_enum)]
    thinking: Option<ThinkingArg>,

    /// Comma-separated model patterns for Ctrl+P cycling. Overrides
    /// `enabledModels` for this session; the last occurrence wins.
    #[arg(long, value_name = "PATTERNS", action = ArgAction::Append)]
    models: Vec<String>,

    /// Side-effect permission policy (allow, ask, or read-only).
    #[arg(long, default_value_t = PermissionMode::startup_default())]
    permission_mode: PermissionMode,

    /// Permission preset: ask-for-approval, approve-for-me, full-access, or read-only.
    #[arg(
        long,
        value_name = "PRESET",
        value_parser = [
            "ask-for-approval",
            "approve-for-me",
            "full-access",
            "read-only",
        ]
    )]
    permission_preset: Option<String>,

    /// Sandbox mode: read-only, workspace-write, or danger-full-access. This axis
    /// is independent of the approval policy; explicit values override
    /// --permission-preset.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = ["read-only", "workspace-write", "danger-full-access"]
    )]
    sandbox_mode: Option<String>,

    /// Approval policy: on-request, untrusted, never, or granular:CATEGORY,...
    /// Categories: sandbox-approval, rules, project-mcp, project-agents.
    /// An explicit value overrides --permission-preset.
    #[arg(long, value_name = "POLICY")]
    approval_policy: Option<vanora_core::permissions::ApprovalPolicy>,

    /// Send calls that leave the sandbox to automatic review before asking.
    #[arg(long)]
    auto_review: bool,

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

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = "Rust coding agent: TUI by default, headless CLI and server available",
    after_help = "TUI: run `vanora` with no prompt in a terminal. TUI options: --resume <id>, --host <name> [--workspace <path>], --server <url>, --server-token <token>, --participant-name <name>, --session <id>, --new-session, --use-theme <name>.\nSaved history: vanora search [QUERY] [--tool-dir PATH]\nServer mode: vanora serve [--provider PROVIDER] [--model MODEL] [OPTIONS]\nBackground host: vanora remote-control [start|status|stop|tasks]\nWorkspace trust: vanora workspace-trust [status|trust|restrict|list] [PATH]\nSelf-hosted relay: vanora relay --workspace PATH --signal-url URL\nChat IM bridge: vanora serve --im [FILE] runs it inside the server; vanora im [--config FILE] connects to a running server. Type /im in the TUI for guided setup, or see docs/im.md.\nModel catalogs: vanora update --models.\nOS sandbox: vanora sandbox [status|install|upgrade|reinstall|uninstall|sync|suggest|trust].",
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
    about = "Browse saved conversations or search them without starting an agent"
)]
struct SearchArgs {
    /// Working directory to search. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    tool_dir: Option<PathBuf>,

    /// Directory for Vanora configuration and sessions.
    #[arg(long, value_name = "DIR")]
    agent_dir: Option<PathBuf>,

    /// Literal text to find. Results are written as JSONL. Omit to open the history browser.
    #[arg(value_name = "QUERY")]
    query: Vec<String>,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora serve",
    version,
    about = "Run the local Vanora HTTP/WebSocket server"
)]
struct ServeArgs {
    #[command(flatten)]
    runtime: RuntimeArgs,

    /// Set the session display name.
    #[arg(short = 'n', long = "name")]
    name: Option<String>,

    /// Numeric address for the server. Non-loopback addresses require --tls-cert and --tls-key.
    #[arg(long, default_value = "127.0.0.1:7717")]
    listen: SocketAddr,

    /// PEM certificate chain for HTTPS. Required with --tls-key and for remote listeners.
    #[arg(long, value_name = "PEM_FILE", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// PEM private key for HTTPS. Required with --tls-cert and for remote listeners.
    #[arg(long, value_name = "PEM_FILE", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// Also run the chat IM bridge in this process, connected to this server
    /// with its owner token. FILE defaults to ~/.vanora/im.json.
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        default_missing_value = "~/.vanora/im.json"
    )]
    im: Option<PathBuf>,

    /// Publish this server's URL, owner token, and PID to FILE for
    /// `vanora daemon` and the TUI's `--daemon`. The file is removed on exit.
    #[arg(long, value_name = "FILE")]
    daemon_file: Option<PathBuf>,

    /// Override the client URL written to the daemon discovery file.
    #[arg(long, requires = "daemon_file", hide = true)]
    daemon_url: Option<String>,

    #[arg(long, requires = "tls_cert", hide = true)]
    lan_pairing: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora daemon",
    version,
    about = "Run and control the user-level Vanora server that outlives the TUI",
    after_help = "The server publishes its URL, owner token, and PID to $VANORA_DAEMON_FILE, \
                  or ~/.vanora/daemon.json when that is unset. `vanora --daemon` starts it on \
                  demand and attaches to a new session, so goal continuation keeps running \
                  after the TUI exits."
)]
struct DaemonArgs {
    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora workspace-trust",
    about = "Manage local workspace trust"
)]
struct WorkspaceTrustArgs {
    #[arg(value_enum)]
    action: WorkspaceTrustAction,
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

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Start a detached server and wait for it to publish its endpoint.
    Start,
    /// Ask the running server to shut down.
    Stop,
    /// Report the running server's URL and PID.
    Status,
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora im",
    version,
    about = "Run the chat IM bridge against a running Vanora server",
    after_help = "To run the bridge inside the server instead, use `vanora serve --im [FILE]`."
)]
struct ImArgs {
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
    about = "Inspect and manage the OS sandbox that confines shell commands",
    long_about = "Inspect and manage the OS sandbox that confines shell commands. \
                  On Windows, commands run as a separate, locked-down account that a broker \
                  service manages; `install` provisions both through one UAC prompt using \
                  vanora.exe's built-in sandbox runtime. \
                  On Linux, `vanora` runs the sandbox runner in-binary and needs no installation. \
                  Settings live in ~/.vanora/sandbox.json."
)]
struct SandboxArgs {
    /// Emit structured JSON output on stdout for GUI and automation callers.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<SandboxCommand>,
}

#[derive(Debug, clap::Subcommand)]
enum SandboxCommand {
    /// Show whether shell commands run in the sandbox, and what fixes it if not.
    Status {
        /// The folder commands would run in. Defaults to the current folder.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
    },
    /// Install the Windows sandbox service from vanora.exe (one UAC prompt).
    Install {
        /// Optionally publish a workspace while provisioning the service.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Absolute path to a trusted Windows release executable.
        #[arg(long = "from", value_name = "EXE")]
        source: Option<PathBuf>,
    },
    /// Provision the Windows sandbox again from scratch.
    Reinstall {
        /// Optionally replace the published workspace. By default, keep existing policy.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Absolute path to a trusted Windows release executable.
        #[arg(long = "from", value_name = "EXE")]
        source: Option<PathBuf>,
    },
    /// Upgrade the installed Windows sandbox service from vanora.exe, keeping its account and policy.
    Upgrade {
        /// Compatibility option for older invocations. Upgrade keeps the published policy.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Absolute path to a trusted Windows release executable.
        #[arg(long = "from", value_name = "EXE")]
        source: Option<PathBuf>,
    },
    /// Remove the Windows broker service and sandbox account (one UAC prompt).
    Uninstall,
    /// Grant the sandbox account access to the toolRoots in sandbox.json (Windows).
    Sync,
    /// List tool folders on PATH that sandboxed commands cannot reach (Windows).
    Suggest {
        /// Add every suggestion to toolRoots and grant it.
        #[arg(long)]
        add: bool,
    },
    /// Let sandboxed git use the repository that contains PATH (Windows).
    Trust {
        /// A folder in the repository. Defaults to the current folder.
        path: Option<PathBuf>,
    },
}

/// Runs `vanora sandbox`. Progress goes to standard error, results to
/// standard output; `status` exits with 1 while the sandbox is unavailable.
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
    use vanora_core::sandbox_admin::{InstallOperation, SandboxAdmin, tool_root_changes};

    const COMMAND: &str = "vanora sandbox";
    let json_mode = args.json;
    let admin = SandboxAdmin::from_environment()?;
    let current = || env::current_dir().context("read the current folder");
    let mut progress = |message: &str| eprintln!("{message}");
    let (operation, workspace, source) = match args
        .command
        .unwrap_or(SandboxCommand::Status { workspace: None })
    {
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
                        "summary": status.headline(),
                        "details": status.to_text(COMMAND),
                        "markdown": status.to_markdown(COMMAND),
                        "workspace": status.workspace,
                        "settingsFile": status.settings_file,
                        "toolRoots": status.tool_roots,
                        "problem": status.problem.as_ref().map(|problem| serde_json::json!({
                            "reason": problem.reason,
                            "repair": problem.repair.map(|repair| repair.subcommand()),
                        })),
                    }),
                )?;
            } else {
                print!("{}", status.to_text(COMMAND));
            }
            return Ok(if status.problem.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }
        SandboxCommand::Install { workspace, source } => {
            (InstallOperation::Install, workspace, source)
        }
        SandboxCommand::Reinstall { workspace, source } => {
            (InstallOperation::Reinstall, workspace, source)
        }
        SandboxCommand::Upgrade { workspace, source } => {
            (InstallOperation::Upgrade, workspace, source)
        }
        SandboxCommand::Uninstall => {
            admin.uninstall(&mut progress).await?;
            let message = format!(
                "The sandbox service and account were removed. {} was kept; delete it to forget the sandbox settings.",
                admin.settings_file().display()
            );
            if json_mode {
                let mut out = io::stdout().lock();
                write_json_line(
                    &mut out,
                    &serde_json::json!({
                        "ok": true,
                        "summary": message,
                    }),
                )?;
            } else {
                println!("{message}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        SandboxCommand::Sync => {
            let sync = admin.sync_tool_roots().await?;
            let message = tool_root_changes(&sync)
                .unwrap_or_else(|| "Sandbox tool roots are up to date.".to_owned());
            if json_mode {
                let mut out = io::stdout().lock();
                write_json_line(
                    &mut out,
                    &serde_json::json!({
                        "ok": true,
                        "summary": message,
                    }),
                )?;
            } else {
                println!("{message}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        SandboxCommand::Suggest { add } => {
            let suggestions = admin.suggest_tool_roots().await?;
            if suggestions.is_empty() {
                let message = "No tool folders to suggest: every PATH folder under your profile is a tool root already, or none holds tools.";
                if json_mode {
                    let mut out = io::stdout().lock();
                    write_json_line(
                        &mut out,
                        &serde_json::json!({
                            "ok": true,
                            "summary": message,
                            "suggestions": Vec::<String>::new(),
                            "items": Vec::<serde_json::Value>::new(),
                        }),
                    )?;
                } else {
                    println!("{message}");
                }
                return Ok(ExitCode::SUCCESS);
            }
            let suggestion_roots = suggestions
                .iter()
                .map(|suggestion| suggestion.root.clone())
                .collect::<Vec<_>>();
            let suggestion_items = suggestions
                .iter()
                .map(|suggestion| {
                    serde_json::json!({
                        "root": suggestion.root,
                        "reason": suggestion.reason,
                    })
                })
                .collect::<Vec<_>>();
            if !add {
                if json_mode {
                    let mut out = io::stdout().lock();
                    write_json_line(
                        &mut out,
                        &serde_json::json!({
                            "ok": true,
                            "summary": format!("Found {} suggested tool folder(s).", suggestion_roots.len()),
                            "suggestions": suggestion_roots,
                            "items": suggestion_items,
                        }),
                    )?;
                } else {
                    for suggestion in &suggestions {
                        println!("{}  ({})", suggestion.root, suggestion.reason);
                    }
                    println!(
                        "\nRun `{COMMAND} suggest --add` to add them all to toolRoots, or add the ones you want to {} and run `{COMMAND} sync`.",
                        admin.settings_file().display()
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
            let added = admin.add_tool_roots(&suggestion_roots)?;
            let sync = SandboxAdmin::from_environment()?.sync_tool_roots().await?;
            let sync_summary = tool_root_changes(&sync)
                .unwrap_or_else(|| "Sandbox tool roots are up to date.".to_owned());
            if json_mode {
                let mut out = io::stdout().lock();
                write_json_line(
                    &mut out,
                    &serde_json::json!({
                        "ok": true,
                        "summary": format!("Added {} tool root(s). {sync_summary}", added.len()),
                        "added": added,
                        "suggestions": suggestion_roots,
                        "items": suggestion_items,
                    }),
                )?;
            } else {
                for suggestion in &suggestions {
                    println!("{}  ({})", suggestion.root, suggestion.reason);
                }
                println!(
                    "\nAdded {} tool root(s) to {}.",
                    added.len(),
                    admin.settings_file().display()
                );
                println!("{sync_summary}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        SandboxCommand::Trust { path } => {
            let root = admin.trust_git_folder(&path.map_or_else(current, Ok)?)?;
            let summary = format!(
                "Sandboxed git now trusts {}. It may run that repository's hooks and configuration inside the sandbox.",
                root.display()
            );
            if json_mode {
                let mut out = io::stdout().lock();
                write_json_line(
                    &mut out,
                    &serde_json::json!({
                        "ok": true,
                        "summary": summary,
                        "trustedRoot": root,
                    }),
                )?;
            } else {
                println!("{summary}");
                if !cfg!(windows) {
                    println!(
                        "Folder trust matters on Windows only: elsewhere sandboxed commands keep your user id, so git needs none."
                    );
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
    };
    let report = admin
        .install_from(
            operation,
            workspace.as_deref(),
            source.as_deref(),
            &mut progress,
        )
        .await?;
    if json_mode {
        let mut out = io::stdout().lock();
        write_json_line(
            &mut out,
            &serde_json::json!({
                "ok": true,
                "summary": report.summary(),
            }),
        )?;
    } else {
        println!("{}", report.summary());
    }
    Ok(ExitCode::SUCCESS)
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

/// Installs the workspace's `ring` provider before HTTPS and WebSocket code builds rustls
/// configurations with the process default. An existing process default stays installed.
fn install_tls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn main() -> ExitCode {
    // On Linux and Windows, `vanora` itself dispatches the OS sandbox roles
    // (multicall binary) before any threads are spawned. On Linux this keeps
    // `unshare(CLONE_NEWUSER)` and `fork()` strictly single-threaded.
    #[cfg(target_os = "linux")]
    {
        if vanora_core::is_linux_sandbox_runner_invocation() {
            std::process::exit(agent_sandbox::programs::runner::main());
        }
        vanora_core::register_builtin_linux_runner();
    }
    #[cfg(windows)]
    if let Some(role) = vanora_core::windows_sandbox_role_invocation() {
        match role {
            vanora_core::WindowsSandboxRole::Broker => agent_sandbox::programs::broker::main(),
            vanora_core::WindowsSandboxRole::Runner => agent_sandbox::programs::runner::main(),
            vanora_core::WindowsSandboxRole::Provisioner => {
                agent_sandbox::programs::provisioner::main()
            }
        }
        return ExitCode::SUCCESS;
    }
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
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(CLI_THREAD_STACK_BYTES)
                .build()
                .context("start the async runtime")?
                .block_on(run_cli(argv))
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
fn should_launch_tui(argv: &[OsString]) -> bool {
    tui_requested(argv, io::stdin().is_terminal(), io::stdout().is_terminal())
}

/// Text output uses final-response-only print semantics whenever the run is
/// non-interactive, even without an explicit `--print`.
fn text_print_mode(print: bool, stdin_is_terminal: bool, stdout_is_terminal: bool) -> bool {
    print || !stdin_is_terminal || !stdout_is_terminal
}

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
    vanora_tui::is_interactive_invocation(argv.iter().cloned())
}

async fn run_cli(argv: Vec<OsString>) -> Result<ExitCode> {
    if argv
        .get(1)
        .is_some_and(|argument| argument == "workspace-trust")
    {
        let args = WorkspaceTrustArgs::parse_from(argv.into_iter().skip(1));
        let store = vanora_core::workspace_trust::WorkspaceTrustStore::new(user_config_dir()?);
        let rows = match args.action {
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
        let program = vanora_im::config::adapter_program(&args.adapter)?;
        let status = tokio::process::Command::new(&program)
            .env_remove(vanora_core::OSC7577_TOKEN_ENV)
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
        let args = ServeArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        vanora_core::set_agent_dir_override(args.runtime.agent_dir.clone());
        run_server(args).await?;
        return Ok(ExitCode::SUCCESS);
    }

    if argv.get(1).is_some_and(|argument| argument == "daemon") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = DaemonArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        return run_daemon(args.command).await;
    }

    if argv
        .get(1)
        .is_some_and(|argument| argument == "remote-control")
    {
        let args = remote_control::RemoteControlArgs::parse_from(argv.into_iter().skip(1));
        return remote_control::run(args).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "relay") {
        let args = relay::RelayArgs::parse_from(argv.into_iter().skip(1));
        relay::run(args).await?;
        return Ok(ExitCode::SUCCESS);
    }

    if let Some(profile) = relay::worker_profile(&argv) {
        return relay::run_rpc(argv, profile).await;
    }

    if argv.get(1).is_some_and(|argument| argument == "update") {
        if argv.get(2).is_none_or(|argument| argument != "--models") {
            bail!("usage: vanora update --models");
        }
        update_model_catalogs().await?;
        return Ok(ExitCode::SUCCESS);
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
        vanora_im::run(&args.config).await?;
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

    if should_launch_tui(&argv) {
        vanora_tui::run(|directory| Box::pin(remote_control::start_lan_and_invite(directory)))
            .await?;
        return Ok(ExitCode::SUCCESS);
    }

    let args = Args::parse_from(argv);
    vanora_core::set_agent_dir_override(args.runtime.agent_dir.clone());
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
        let path = vanora_core::export_saved_session_html(
            &selection.store,
            selection.id,
            working_directory,
            output_path,
        )?;
        writeln!(io::stdout().lock(), "Exported to: {}", path.display())
            .context("report HTML export path")?;
        return Ok(ExitCode::SUCCESS);
    }
    run_agent(args, store, None).await
}

async fn run_search(args: SearchArgs) -> Result<ExitCode> {
    vanora_core::set_agent_dir_override(args.agent_dir.clone());
    let browse = args.query.is_empty();
    ensure!(
        !browse || (io::stdin().is_terminal() && io::stdout().is_terminal()),
        "provide a query to search without an interactive terminal"
    );
    let tool_dir = args.tool_dir.unwrap_or_else(|| PathBuf::from("."));
    let (settings, _) = load_workspace_settings(&tool_dir, &user_config_dir()?)?;
    let store = settings
        .session_store()
        .context("locate the session store")?;
    if browse {
        if let Some(pick) = vanora_tui::run_history_search(store, tool_dir.clone())? {
            vanora_tui::resume_local_session(pick, tool_dir, |directory| {
                Box::pin(remote_control::start_lan_and_invite(directory))
            })
            .await?;
        }
    } else {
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
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_agent(
    mut args: Args,
    mut session_store: SessionStore,
    relay: Option<relay::SessionOptions<'_>>,
) -> Result<ExitCode> {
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
    args.runtime.configure_action_review(&mut settings);
    let mut config = build_run_config(
        &args.runtime,
        &settings,
        &user_config_dir,
        workspace_trusted,
        RunConfigMode::Headless {
            load_mcp: relay.is_none(),
        },
    )
    .await?;
    if session_id.is_some() && args.runtime.thinking.is_none() {
        config.thinking_selection = ThinkingSelection::Unspecified;
    }
    refresh_model_catalog_for_run_config(&config).await;
    let session_defaults = settings.session_defaults_for_model(config.provider.id(), &config.model);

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
    vanora_core::plugins::set_global_plugins(Arc::clone(&plugin_manager));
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
        prompt_templates: Arc::clone(&templates),
        skill_catalog: Arc::clone(&skills),
        plugins: Arc::clone(&plugin_manager),
        load_mcp: relay.is_none(),
        task_completion_notification_mode: settings.task_completion_notification_mode,
        session_search_enabled: relay.is_none(),
        workspace_resources: workspace_resource_options(&args.runtime, user_config_dir.clone()),
    };
    let mut agent = if args.runtime.no_session {
        AgentSession::new(config.with_session_defaults(session_defaults))?
    } else if let Some(id) = session_id {
        if explicit_tool_dir {
            AgentSession::resume_with_tool_dir(config, session_store.clone(), id)?
        } else {
            AgentSession::resume(config, session_store.clone(), id)?
        }
    } else if let Some((session, _)) = &relay {
        AgentSession::create_with_id(
            config.with_session_defaults(session_defaults),
            session_store.clone(),
            session.id(),
        )?
    } else {
        AgentSession::create(
            config.with_session_defaults(session_defaults),
            session_store.clone(),
        )?
    };
    if switch_context.session_search_enabled {
        agent.enable_session_search();
    }
    agent.set_plugins(plugin_manager);
    agent.set_settings(Arc::new(settings.clone()));
    agent.set_prompt_templates(templates);
    agent.set_skill_catalog(skills);
    agent.set_workspace_resource_options(switch_context.workspace_resources.clone());
    if let Some(name) = args.name.as_deref() {
        agent.set_session_name(name)?;
    }
    if rpc_mode {
        let relay_worker = relay.map(|(session, tools)| {
            agent.set_tool_allowlist(tools);
            session
        });
        let result = rpc::run(&mut agent, switch_context, relay_worker).await;
        agent.shutdown_plugins().await;
        result?;
        return Ok(ExitCode::SUCCESS);
    }
    let interaction_worker = if io::stdin().is_terminal() {
        let (client, receiver) = InteractionClient::channel();
        agent.set_interaction_client(client);
        Some(spawn_interaction_worker(receiver))
    } else {
        None
    };
    if let Some(id) = agent.session_id() {
        eprintln!("session: {id}");
    }
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut text_output = TextPromptOutput {
        final_only: print_mode,
        ..TextPromptOutput::default()
    };
    let mut json_event_mapper = json_events::PiJsonEventMapper::default();
    if json_mode {
        write_json_line(
            &mut stdout,
            &json_session_header(agent.session_id(), &session_store, &args.runtime.tool_dir())?,
        )?;
    }
    let mut prompts = prompt_input
        .initial
        .into_iter()
        .chain(prompt_input.remaining)
        .collect::<Vec<_>>()
        .into_iter();
    let mut result = Ok(());
    let mut next_images = Some(images);
    for prompt in prompts.by_ref() {
        let images = next_images.take().unwrap_or_default();
        let notification_prompt = prompt.clone();
        let mut notification = TaskNotificationTracker::default();
        let notification_mode = settings.task_completion_notification_mode;
        let mut sink = |event: AgentEvent| -> Result<()> {
            notification.observe(&event);
            if let AgentEvent::AgentSettled { aborted } = &event {
                notification.notify(
                    Some(&notification_prompt),
                    notification_mode,
                    *aborted,
                    true,
                );
            }
            if json_mode {
                for record in json_event_mapper.map(event)? {
                    write_json_line(&mut stdout, &record)?;
                }
                return Ok(());
            }
            text_output.on_event(event, &mut stdout, &mut stderr)
        };
        result = agent
            .prompt_with_raw_images(prompt, images, &mut sink)
            .await;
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
    agent.shutdown_plugins().await;
    drop(agent);
    if let Some(worker) = interaction_worker
        && worker.join().is_err()
        && result.is_ok()
    {
        bail!("interaction worker exited unexpectedly");
    }
    result?;
    if json_mode {
        Ok(ExitCode::SUCCESS)
    } else {
        text_output.finish(&mut stdout, &mut stderr)
    }
}

#[derive(Default)]
pub(crate) struct TaskNotificationTracker {
    assistant_text: Option<String>,
    error: Option<String>,
    stop_reason: Option<String>,
}

impl TaskNotificationTracker {
    fn observe(&mut self, event: &AgentEvent) {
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

    fn notify(
        &self,
        prompt: Option<&str>,
        mode: TaskCompletionNotificationMode,
        aborted: bool,
        background: bool,
    ) {
        let outcome = if aborted || self.stop_reason.as_deref() == Some("aborted") {
            TaskCompletionOutcome::Aborted
        } else if self.stop_reason.as_deref() == Some("error") || self.error.is_some() {
            TaskCompletionOutcome::Failed
        } else if self.stop_reason.as_deref() == Some("length") {
            TaskCompletionOutcome::Incomplete
        } else {
            TaskCompletionOutcome::Completed
        };
        notify_task_completion(
            mode,
            background,
            prompt,
            self.assistant_text.as_deref(),
            self.error.as_deref(),
            outcome,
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

fn load_cli_images(paths: &[PathBuf]) -> Result<Vec<RawImageContent>> {
    const MAX_IMAGES: usize = 16;
    const MAX_IMAGE_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
    const MAX_TOTAL_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

    if paths.len() > MAX_IMAGES {
        bail!("at most {MAX_IMAGES} images may be attached to one prompt");
    }

    let mut total_bytes = 0u64;
    let mut images = Vec::with_capacity(paths.len());
    for path in paths {
        let file = File::open(path).with_context(|| format!("open image {}", path.display()))?;
        let length = file
            .metadata()
            .with_context(|| format!("inspect image {}", path.display()))?
            .len();
        if length > MAX_IMAGE_SOURCE_BYTES {
            bail!("image {} exceeds the 32 MiB source limit", path.display());
        }
        let remaining_total = MAX_TOTAL_SOURCE_BYTES.saturating_sub(total_bytes);
        if length > remaining_total {
            bail!("attached images exceed the 64 MiB combined source limit");
        }

        let mut bytes = Vec::with_capacity(length as usize);
        let read_limit = MAX_IMAGE_SOURCE_BYTES.min(remaining_total);
        file.take(read_limit + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read image {}", path.display()))?;
        if bytes.len() as u64 > read_limit {
            if read_limit < MAX_IMAGE_SOURCE_BYTES {
                bail!("attached images exceed the 64 MiB combined source limit");
            }
            bail!(
                "image {} grew past the 32 MiB source limit while being read",
                path.display()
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

fn unix_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

/// How long `vanora daemon start` waits for the new server to publish its
/// endpoint, and `stop` waits for it to exit after the stop request.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(15);
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(50);

async fn run_daemon(command: DaemonCommand) -> Result<ExitCode> {
    let path = vanora_core::daemon::daemon_file_path()?;
    match command {
        DaemonCommand::Start => {
            start_daemon(&path, &["--listen".into(), "127.0.0.1:0".into()], None).await?;
            Ok(ExitCode::SUCCESS)
        }
        DaemonCommand::Stop => stop_daemon(&path).await,
        DaemonCommand::Status => daemon_status(&path),
    }
}

/// Starts a detached server unless the endpoint already names a live process.
///
/// Its output goes to a log file instead of this terminal, because the server
/// prints a generated owner token to stderr.
async fn start_daemon(path: &Path, args: &[OsString], expected: Option<&str>) -> Result<()> {
    let _lifecycle = lock_daemon_lifecycle(path).await?;
    if let Some(endpoint) = live_daemon_endpoint(path)? {
        if let Some(expected) = expected {
            let actual = url::Url::parse(&endpoint.url)?;
            let requested = url::Url::parse(expected)?;
            let same = if requested.port() == Some(0) {
                requested.scheme() == actual.scheme() && requested.host() == actual.host()
            } else {
                requested == actual
            };
            anyhow::ensure!(
                same,
                "Vanora is already running at {}; use `vanora remote-control stop` before changing its endpoint",
                endpoint.url
            );
        }
        return Ok(());
    }
    vanora_core::daemon::remove_daemon_endpoint(path)?;
    let log_path = daemon_log_path(path);
    let parent = log_path
        .parent()
        .context("the Vanora daemon log has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create the Vanora daemon directory {}", parent.display()))?;
    let log = daemon_log_file(&log_path)?;

    let executable = env::current_exe().context("locate the vanora executable")?;
    let mut command = Command::new(executable);
    command
        .env_remove(vanora_core::OSC7577_TOKEN_ENV)
        .arg("serve")
        .args(args)
        .arg("--daemon-file")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().with_context(|| {
            format!("duplicate the Vanora daemon log {}", log_path.display())
        })?))
        .stderr(Stdio::from(log));
    let mut child = vanora_core::daemon::spawn_detached(&mut command)
        .with_context(|| format!("start the Vanora daemon; its log is {}", log_path.display()))?;

    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        if live_daemon_endpoint(path)?.is_some_and(|endpoint| endpoint.pid == child.id()) {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .context("check the Vanora daemon process")?
        {
            bail!(
                "the Vanora daemon exited with {status} before publishing {}; see {}",
                path.display(),
                log_path.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if vanora_core::daemon::read_daemon_endpoint(path)?
                .is_some_and(|endpoint| endpoint.pid == child.id())
            {
                vanora_core::daemon::remove_daemon_endpoint(path)?;
            }
            bail!(
                "the Vanora daemon did not publish {} within {}s; see {}",
                path.display(),
                DAEMON_START_TIMEOUT.as_secs(),
                log_path.display()
            );
        }
        tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
    }
}

/// Asks the running daemon to shut down and waits for it to exit.
async fn stop_daemon(path: &Path) -> Result<ExitCode> {
    let _lifecycle = lock_daemon_lifecycle(path).await?;
    let Some(endpoint) = live_daemon_endpoint(path)? else {
        vanora_core::daemon::remove_daemon_endpoint(path)?;
        eprintln!("Vanora daemon is not running");
        return Ok(ExitCode::SUCCESS);
    };
    vanora_core::daemon::terminate_process(endpoint.pid)?;
    let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
    while vanora_core::daemon::endpoint_is_live(endpoint.pid) && path.try_exists()? {
        if Instant::now() >= deadline {
            bail!(
                "the Vanora daemon (pid {}) did not exit within {}s of the stop request",
                endpoint.pid,
                DAEMON_STOP_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
    }
    vanora_core::daemon::remove_daemon_endpoint(path)?;
    eprintln!("Stopped the Vanora daemon (pid {})", endpoint.pid);
    Ok(ExitCode::SUCCESS)
}

async fn lock_daemon_lifecycle(path: &Path) -> Result<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    tokio::task::spawn_blocking(move || {
        let parent = lock_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        lock.lock()
            .with_context(|| format!("lock daemon lifecycle at {}", lock_path.display()))?;
        Ok(lock)
    })
    .await?
}

/// Reports the daemon's URL and PID without printing its owner token.
fn daemon_status(path: &Path) -> Result<ExitCode> {
    match live_daemon_endpoint(path)? {
        Some(endpoint) => {
            println!("url: {}", endpoint.url);
            println!("pid: {}", endpoint.pid);
            Ok(ExitCode::SUCCESS)
        }
        None => {
            eprintln!("Vanora daemon is not running");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Reads a published endpoint that still names a running process.
///
/// A corrupt file is reported and then treated as absent, so `start` can
/// replace it and the read-only commands degrade to "not running".
pub(crate) fn live_daemon_endpoint(
    path: &Path,
) -> Result<Option<vanora_core::daemon::DaemonEndpoint>> {
    match vanora_core::daemon::read_daemon_endpoint(path) {
        Ok(Some(endpoint)) if vanora_core::daemon::endpoint_is_live(endpoint.pid) => {
            Ok(Some(endpoint))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            eprintln!("vanora: ignoring the Vanora daemon file: {error:#}");
            Ok(None)
        }
    }
}

/// The daemon's standard output and standard error, next to its endpoint.
fn daemon_log_path(path: &Path) -> PathBuf {
    path.with_file_name("daemon.log")
}

fn daemon_log_file(path: &Path) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The log holds the owner token when the server generates one.
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("open the Vanora daemon log {}", path.display()))
}

/// Publishes this server's endpoint for `vanora daemon` and the TUI, removing
/// the discovery file when the server exits.
struct DaemonEndpointFile {
    path: PathBuf,
}

impl DaemonEndpointFile {
    fn publish(path: &Path, url: String, token: &str) -> Result<Self> {
        vanora_core::daemon::write_daemon_endpoint(
            path,
            &vanora_core::daemon::DaemonEndpoint {
                url,
                token: token.to_owned(),
                pid: std::process::id(),
            },
        )?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for DaemonEndpointFile {
    fn drop(&mut self) {
        if let Err(error) = vanora_core::daemon::remove_daemon_endpoint(&self.path) {
            eprintln!(
                "vanora: could not remove the Vanora daemon file {}: {error:#}",
                self.path.display()
            );
        }
    }
}

async fn run_server(mut args: ServeArgs) -> Result<()> {
    validate_session_name(args.name.as_deref())?;
    if args.runtime.no_session {
        bail!("server mode requires a persistent session and cannot use --no-session");
    }
    if !args.listen.ip().is_loopback() && args.tls_cert.is_none() {
        bail!("non-loopback server listeners require --tls-cert and --tls-key");
    }
    let daemon_url = args
        .daemon_url
        .as_deref()
        .map(remote_control::advertised_url)
        .transpose()?;

    let (owner_token, generated_token) = match env::var("VANORA_SERVER_TOKEN") {
        Ok(token) => (token, false),
        Err(env::VarError::NotPresent) => (SessionId::new().to_string(), true),
        Err(error) => return Err(error).context("read VANORA_SERVER_TOKEN"),
    };
    vanora_server::validate_owner_token(&owner_token)?;
    // Read the IM configuration before binding, so a mistake fails fast.
    let im_config = args
        .im
        .as_deref()
        .map(vanora_im::ImConfig::load)
        .transpose()?;

    let tls = match (args.tls_cert.as_ref(), args.tls_key.as_ref()) {
        (Some(cert), Some(key)) => Some(vanora_server::TlsConfig::from_pem_files(cert, key).await?),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be provided together"),
    };

    let user_config_dir = user_config_dir()?;
    let (startup_settings, _) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    let mut store = startup_settings
        .session_store()
        .context("locate the session store")?;
    let mut startup_session_id = None;
    if let Some(selection) = args.runtime.session.as_deref() {
        let selection = resolve_session_selection(&store, selection)?;
        store = selection.store;
        startup_session_id = Some(selection.id);
    }
    let explicit_model_selection = args.runtime.provider.is_some()
        || args.runtime.model.is_some()
        || args.runtime.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some();
    if let Some(id) = startup_session_id {
        apply_resumed_session_working_directory(&mut args.runtime, &store, id)?;
        if !explicit_model_selection {
            restore_session_model_selection(&mut args.runtime, &store, id)?;
        }
    }
    fs::create_dir_all(&user_config_dir)
        .with_context(|| format!("create Vanora data directory {}", user_config_dir.display()))?;
    let (mut settings, workspace_trusted) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    args.runtime.configure_action_review(&mut settings);
    let mut plugin_manager = PluginManager::empty();
    if !args.runtime.no_plugins {
        let plugin_config = PluginLoadConfig {
            workspace: &args.runtime.tool_dir(),
            user_config_dir: &user_config_dir,
            settings: &settings,
            cli_plugins: &args.runtime.plugins,
            workspace_trusted,
            trust_project: args.runtime.trust_project,
        };
        for error in load_plugins(&mut plugin_manager, &plugin_config).await {
            eprintln!("vanora: plugin: {error}");
        }
    }
    let plugin_manager = Arc::new(plugin_manager);
    vanora_core::plugins::set_global_plugins(Arc::clone(&plugin_manager));
    let mut config = build_run_config(
        &args.runtime,
        &settings,
        &user_config_dir,
        workspace_trusted,
        RunConfigMode::CoreHost,
    )
    .await?;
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
    refresh_model_catalog_for_run_config(&config).await;
    let resume_config =
        (explicit_model_selection || args.runtime.thinking.is_some()).then(|| config.clone());
    if config.thinking_selection == ThinkingSelection::Unspecified
        && let Some(selection) =
            settings.default_thinking_selection_for_model(config.provider.id(), &config.model)
    {
        config.thinking_selection = selection;
    }
    let durable_path = user_config_dir.join("durable.sqlite");
    let durable = vanora_server::DurableManager::open_with_agent(&durable_path, &config, &settings);
    let durable = match durable {
        Ok(durable) => Some(durable),
        Err(error) => {
            eprintln!(
                "vanora: warning: could not open the optional Durable task store at {}: {error:#}",
                durable_path.display()
            );
            eprintln!(
                "vanora: continuing without Durable routes and the Durable scheduler; sessions remain available"
            );
            None
        }
    };
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind Vanora server to {}", args.listen))?;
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
    let session_defaults = settings.session_defaults_for_model(config.provider.id(), &config.model);
    let resource_options = workspace_resource_options(&args.runtime, user_config_dir.clone());
    let sessions = vanora_server::SessionManager::with_prompt_resources_at(
        store,
        user_config_dir.clone(),
        config,
        templates,
        skills,
    )
    .with_plugins(Arc::clone(&plugin_manager))
    .with_workspace_resource_options(resource_options)
    .with_session_defaults(session_defaults)
    .with_live_provider_auth();
    if let Some(id) = startup_session_id
        && !sessions.session_ids()?.contains(&id)
    {
        bail!("session {id} does not exist");
    }
    let session = if let Some(id) = startup_session_id {
        let restored = match resume_config {
            Some(config) => sessions.resume_session_with_config(id, config).await,
            None => sessions.resume_session(id).await,
        };
        match restored {
            Ok(session) => Some(session),
            Err(error) => {
                eprintln!("vanora: could not restore session {id} at startup: {error:#}");
                eprintln!(
                    "vanora: starting without its worker; reconnect to session {id} to retry"
                );
                None
            }
        }
    } else {
        Some(sessions.create_session()?)
    };
    if let Some(name) = args.name.as_deref() {
        match &session {
            Some(session) => session.set_session_name(name).await?,
            None => eprintln!(
                "vanora: session name {name:?} was not applied because the startup session is not restored"
            ),
        }
    }
    let session_id = match session.as_ref() {
        Some(session) => session.session_id(),
        None => startup_session_id.context("server startup has no session ID")?,
    };

    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    eprintln!("Vanora server listening at {scheme}://{address}");
    eprintln!("session: {session_id}");
    if generated_token {
        eprintln!("owner bearer token (shown once): {owner_token}");
    } else {
        eprintln!("owner bearer token: read from VANORA_SERVER_TOKEN");
    }

    // The endpoint is published only once the bound port and the owner token
    // are known, and the guard removes it again when this server exits.
    let _daemon_endpoint = args
        .daemon_file
        .as_deref()
        .map(|path| {
            DaemonEndpointFile::publish(
                path,
                daemon_url.unwrap_or_else(|| format!("{scheme}://{address}")),
                &owner_token,
            )
        })
        .transpose()?;

    // The bridge talks to this server like any client, with the owner token
    // held in memory. Its adapters start now; it contacts the server only
    // when chat messages arrive, after `serve` accepts connections below.
    let im_bridge = match im_config {
        Some(im_config) => {
            let server = embedded_im_server(&im_config, address, tls.is_some(), &owner_token)?;
            Some(
                Box::pin(vanora_im::start(im_config, Some(server)))
                    .await
                    .context("start the IM bridge")?,
            )
        }
        None => None,
    };

    let grants_database = user_config_dir.join("grants.sqlite");
    let result = match (tls, durable, args.lan_pairing) {
        (Some(tls), durable, true) => {
            vanora_server::serve_lan(
                listener,
                sessions,
                durable,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (Some(tls), Some(durable), false) => {
            vanora_server::serve_tls(
                listener,
                sessions,
                durable,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (Some(tls), None, false) => {
            vanora_server::serve_tls_without_durable(
                listener,
                sessions,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (None, Some(durable), false) => {
            vanora_server::serve(listener, sessions, durable, owner_token, grants_database).await
        }
        (None, None, false) => {
            vanora_server::serve_without_durable(listener, sessions, owner_token, grants_database)
                .await
        }
        (None, _, true) => bail!("LAN pairing requires TLS"),
    };
    if let Some(im_bridge) = im_bridge {
        im_bridge.stop().await;
    }
    result
}

/// The server endpoint `vanora serve --im` hands its own bridge.
///
/// A plain loopback listener is reached directly. Behind TLS the certificate
/// names a host, so the IM configuration must give `server.url` with it.
fn embedded_im_server(
    im_config: &vanora_im::ImConfig,
    address: SocketAddr,
    tls: bool,
    owner_token: &str,
) -> Result<vanora_im::ServerConfig> {
    let url = match &im_config.server {
        Some(server) => server.url.clone(),
        None if !tls => format!("http://{address}"),
        None => bail!(
            "`vanora serve --im` with TLS needs `server.url` in the IM configuration, \
             an https URL whose host matches the certificate"
        ),
    };
    let server = vanora_im::ServerConfig {
        url,
        token: Some(owner_token.to_owned()),
        token_env: None,
    };
    server.validate_url()?;
    Ok(server)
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
    let Some(selection) = vanora_core::persisted_model_selection(&snapshot)? else {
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
        let auth = vanora_core::resolve_provider_auth(
            provider.clone(),
            args.api_key.clone(),
            args.base_url.as_deref(),
            true,
        )
        .await?;
        let auth = vanora_core::apply_configured_model_auth(&provider, model, auth).await?;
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
        let candidates = vanora_core::configured_chat_models_with_config(
            requested_provider.clone(),
            args.api,
            args.api_key.clone(),
            args.base_url.as_deref(),
            Some(&model_config),
        )
        .await?;
        match vanora_core::select_host_chat_model(&candidates, settings) {
            Some((selected_provider, selected_model)) => {
                let auth = vanora_core::apply_configured_model_auth(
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
                let (provider, model) = vanora_core::signed_out_placeholder_model()?;
                (
                    provider,
                    model,
                    vanora_core::ResolvedProviderAuth::default(),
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
        auto_resize_images: vanora_core::image_auto_resize_default_at(
            &user_config_dir.join("settings.json"),
        )
        .ok()
        .flatten()
        .unwrap_or(true),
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
    vanora_core::resolve_agent_dir()
        .context("cannot locate the home directory for Vanora configuration")
}

fn load_workspace_settings(
    workspace: &Path,
    user_config_dir: &Path,
) -> Result<(VanoraSettings, bool)> {
    let trust = vanora_core::workspace_trust::WorkspaceTrustStore::new(user_config_dir)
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
) -> vanora_core::workspace_resources::WorkspaceResourceOptions {
    vanora_core::workspace_resources::WorkspaceResourceOptions {
        cli_plugins: (!args.no_plugins).then(|| args.plugins.clone()),
        default_prompts: !args.no_prompt_templates,
        default_skills: !args.no_skills,
        extra_prompt_paths: args.prompt_templates.clone(),
        extra_skill_paths: args.skills.clone(),
        ..vanora_core::workspace_resources::WorkspaceResourceOptions::new(user_config_dir)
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

fn spawn_interaction_worker(mut receiver: InteractionReceiver) -> thread::JoinHandle<()> {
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
        let (line_sender, mut line_receiver) = tokio::sync::mpsc::unbounded_channel();
        thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                if line_sender.send(line).is_err() {
                    break;
                }
            }
        });

        runtime.block_on(async move {
            let mut queued = std::collections::VecDeque::new();
            'requests: loop {
                // Drop lines typed for a prompt that was already answered or
                // withdrawn; they are not answers to the next prompt.
                while line_receiver.try_recv().is_ok() {}
                let request = match queued.pop_front() {
                    Some(request) => request,
                    None => match receiver.recv().await {
                        Some(InteractionEvent::Request(request)) => request,
                        Some(InteractionEvent::Withdrawn(_)) => continue,
                        None => break,
                    },
                };
                // A form asks its questions one line at a time.
                let mut lines = Vec::new();
                for step in 0..interaction_prompt_steps(request.kind()) {
                    if !print_interaction_prompt(request.kind(), step) {
                        break 'requests;
                    }
                    let input = loop {
                        tokio::select! {
                            event = receiver.recv() => match event {
                                Some(InteractionEvent::Request(next)) => queued.push_back(next),
                                Some(InteractionEvent::Withdrawn(id)) if id == request.id() => {
                                    eprintln!("\n[prompt withdrawn]");
                                    break None;
                                }
                                Some(InteractionEvent::Withdrawn(id)) => {
                                    queued.retain(|pending| pending.id() != id);
                                }
                                None => break None,
                            },
                            line = line_receiver.recv() => match line {
                                Some(line) => break Some(line),
                                None => break None,
                            },
                        }
                    };
                    let Some(input) = input else {
                        continue 'requests;
                    };
                    lines.push(input);
                }
                let response = build_interaction_response(request.kind(), &lines);
                if let Err(error) = request.respond(response) {
                    eprintln!("vanora: could not deliver interaction response: {error:#}");
                }
            }
        });
    })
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
            eprintln!("Input: {input}");
            if let Some(prefix) = prefix_rule {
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
                        vanora_protocol::ask::parse_text_answer(
                            question,
                            lines.get(index).map(String::as_str).unwrap_or_default(),
                        )
                    })
                    .collect(),
            )
        }
        InteractionKind::Permission { prefix_rule, .. } => {
            let decision = match input.trim().to_ascii_lowercase().as_str() {
                "p" | "prefix" | "4" if prefix_rule.is_some() => PermissionDecision::AllowPrefix,
                "a" | "allow" | "allow-once" | "once" | "1" => PermissionDecision::AllowOnce,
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
        InteractionKind::HostCoordination { .. } => InteractionResponse::HostCoordination(
            vanora_protocol::host_task::HostCoordinationResponse {
                value: None,
                error: Some("Host coordination requires the terminal interface.".to_owned()),
            },
        ),
    }
}

fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\n' || !ch.is_control() {
                ch
            } else {
                '�'
            }
        })
        .collect()
}

#[derive(Default)]
struct PromptInput {
    initial: Option<String>,
    remaining: Vec<String>,
}

const MAX_AT_FILE_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_AT_FILE_TOTAL_TEXT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_AT_FILE_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PROMPT_IMAGES: usize = 16;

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
        if declared_len > MAX_AT_FILE_IMAGE_BYTES {
            bail!(
                "@{} exceeds the {} MiB file limit",
                path.display(),
                MAX_AT_FILE_IMAGE_BYTES / (1024 * 1024)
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
            MAX_AT_FILE_IMAGE_BYTES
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
                    "@{} grew past the {} MiB image limit while being read",
                    path.display(),
                    MAX_AT_FILE_IMAGE_BYTES / (1024 * 1024)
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
            if images.len() >= MAX_PROMPT_IMAGES {
                bail!("at most {MAX_PROMPT_IMAGES} images may be attached to one prompt");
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
        return Ok(SessionSelection { store, id });
    }

    if let Ok(id) = selection.parse::<SessionId>() {
        return Ok(SessionSelection {
            store: store.clone(),
            id,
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
        }),
        [] => bail!("no session matches {selection:?}"),
        _ => bail!(
            "session ID prefix {selection:?} is ambiguous (matches {} sessions)",
            matches.len()
        ),
    }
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
    if let Some(cwd) = vanora_core::session_working_directory(&snapshot) {
        args.tool_dir = Some(cwd);
    }
    Ok(())
}

/// Best-effort startup refresh for the selected built-in provider. Failures
/// are reported by the shared helper and never block session creation.
async fn refresh_model_catalog_for_run_config(config: &RunConfig) {
    if !config.provider.is_builtin()
        || vanora_core::is_signed_out_model(config.provider.id(), &config.model)
    {
        return;
    }
    vanora_core::refresh_provider_model_catalog(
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
        if vanora_core::refresh_provider_model_catalog_with_timeout(
            provider_id,
            None,
            None,
            std::time::Duration::from_millis(vanora_core::MODEL_CATALOG_REFRESH_TIMEOUT_MS),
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

    #[test]
    fn sandbox_install_accepts_an_explicit_release_executable() {
        let workspace = r"D:\Vanora";
        let release = r"C:\Program Files\Vanora\vanora.exe";
        let args = SandboxArgs::try_parse_from([
            "sandbox",
            "install",
            "--workspace",
            workspace,
            "--from",
            release,
        ])
        .unwrap();
        assert!(matches!(args.command, Some(SandboxCommand::Install {
            workspace: Some(dir), source: Some(exe),
        }) if dir == Path::new(workspace) && exe == Path::new(release)));
    }

    /// Checks the client and server rustls defaults used by the WebSocket clients and HTTPS
    /// listener after the CLI selects `ring`.
    #[test]
    fn tls_configs_without_a_provider_build_on_ring() {
        install_tls_crypto_provider();
        let installed = rustls::crypto::CryptoProvider::get_default()
            .expect("main installs a process-wide provider");
        let groups = |provider: &rustls::crypto::CryptoProvider| {
            provider
                .kx_groups
                .iter()
                .map(|group| group.name())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            groups(installed),
            groups(&rustls::crypto::ring::default_provider()),
            "the installed provider is ring"
        );
        let _ = rustls::ClientConfig::builder();
        let _ = rustls::ServerConfig::builder();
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
            ("", PlanDecision::Deny),
            ("nonsense", PlanDecision::Deny),
        ] {
            assert_eq!(
                build_interaction_response(&kind, &[input.to_owned()]),
                InteractionResponse::Plan(decision),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn a_form_takes_one_line_per_question() {
        use vanora_core::{AskAnswer, AskOption, AskQuestion};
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

    #[test]
    fn plan_approval_does_not_reuse_permission_keys() {
        let permission = InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "bash".to_owned(),
            input: serde_json::json!({ "command": "ls" }),
            requested_by: None,
            owner_only: false,
        };
        assert_eq!(
            build_interaction_response(&permission, &["s".to_owned()]),
            InteractionResponse::Permission(PermissionDecision::AllowSession)
        );
    }

    #[test]
    fn serve_im_defaults_to_the_user_configuration() {
        let args = ServeArgs::try_parse_from(["vanora serve", "--im"]).expect("--im");
        assert_eq!(args.im, Some(PathBuf::from("~/.vanora/im.json")));
        let args =
            ServeArgs::try_parse_from(["vanora serve", "--im", "bridge.json"]).expect("--im FILE");
        assert_eq!(args.im, Some(PathBuf::from("bridge.json")));
        let args = ServeArgs::try_parse_from(["vanora serve"]).expect("no bridge");
        assert_eq!(args.im, None);
    }

    fn im_config(value: serde_json::Value) -> vanora_im::ImConfig {
        serde_json::from_value(value).expect("IM configuration")
    }

    #[test]
    fn the_embedded_bridge_reaches_its_own_server_with_the_owner_token() {
        let address: SocketAddr = "127.0.0.1:7717".parse().expect("address");
        let config = im_config(serde_json::json!({
            "owners": ["tg:1"],
            "channels": [{ "name": "tg", "adapter": "telegram" }]
        }));
        let server = embedded_im_server(&config, address, false, "owner-token").expect("loopback");
        assert_eq!(server.url, "http://127.0.0.1:7717");
        assert_eq!(server.token.as_deref(), Some("owner-token"));
        assert_eq!(server.token_env, None);

        let error =
            embedded_im_server(&config, address, true, "owner-token").expect_err("TLS needs a URL");
        assert!(error.to_string().contains("server.url"), "{error:#}");

        let config = im_config(serde_json::json!({
            "server": { "url": "https://vanora.example:7717", "tokenEnv": "UNUSED" },
            "owners": ["tg:1"],
            "channels": [{ "name": "tg", "adapter": "telegram" }]
        }));
        let server = embedded_im_server(&config, address, true, "owner-token").expect("TLS");
        assert_eq!(server.url, "https://vanora.example:7717");
        assert_eq!(server.token.as_deref(), Some("owner-token"));
    }

    fn argv(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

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

    #[test]
    fn headless_flags_keep_the_cli_path() {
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
    }

    #[test]
    fn tui_options_route_to_the_tui() {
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
    fn mode_text_is_accepted_and_print_no_longer_conflicts() {
        let text = Args::try_parse_from(["vanora", "--mode", "text"]).unwrap();
        assert_eq!(text.mode, Some(RunMode::Text));
        let text_print = Args::try_parse_from(["vanora", "--print", "--mode", "text"]).unwrap();
        assert!(text_print.print);
        assert_eq!(text_print.mode, Some(RunMode::Text));
        let json_print = Args::try_parse_from(["vanora", "--print", "--mode", "json"]).unwrap();
        assert!(json_print.print);
        assert_eq!(json_print.mode, Some(RunMode::Json));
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
        assert!(initial.starts_with(&format!("<file name=\"{}\">", file.display())));
        assert!(initial.ends_with("first prompt"));
        assert_eq!(input.remaining, vec!["second prompt"]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn empty_prompt_input_is_a_noop() {
        let mut images = Vec::new();
        let input = prepare_prompt_input(Vec::new(), &mut images, true).unwrap();
        assert!(input.initial.is_none());
        assert!(input.remaining.is_empty());
    }

    #[test]
    fn json_session_header_uses_stored_creation_time_and_parent() {
        let directory =
            std::env::temp_dir().join(format!("vanora-session-header-{}", SessionId::new()));
        std::fs::create_dir_all(&directory).unwrap();
        let store = SessionStore::project(&directory);
        let snapshot = store
            .create(vanora_core::SessionMetadata::new(serde_json::json!({
                "parentSession": "parent-session-id"
            })))
            .unwrap();
        let header = json_session_header(Some(snapshot.id), &store, &directory).unwrap();
        assert_eq!(header["id"], snapshot.id.to_string());
        assert_eq!(header["parentSession"], "parent-session-id");
        assert_eq!(
            header["timestamp"],
            rpc::pi_iso_timestamp(snapshot.created_at_ms).unwrap()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn models_flag_splits_commas_and_keeps_the_last_occurrence() {
        let args = Args::try_parse_from([
            "vanora",
            "--print",
            "--models",
            " anthropic/* , openai/gpt-6.1-sol:high ,, ",
            "--models",
            "openrouter/*,local/*",
        ])
        .unwrap();
        let settings = VanoraSettings {
            enabled_models: Some(vec!["setting/*".to_owned()]),
            ..VanoraSettings::default()
        };

        assert_eq!(
            configured_model_patterns(&args.runtime, &settings),
            Some(vec!["openrouter/*".to_owned(), "local/*".to_owned()])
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
            .create(vanora_core::SessionMetadata::new(serde_json::json!({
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
    fn print_suppresses_the_last_turn_if_the_run_settles_aborted() {
        let mut output = TextPromptOutput {
            final_only: true,
            ..TextPromptOutput::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let turn = AgentEvent::TurnEnd {
            turn: 1,
            tool_calls: 1,
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            error_message: None,
            message: Some(serde_json::json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "Incomplete response"}],
            })),
            tool_results: Vec::new(),
        };
        for event in [turn, AgentEvent::AgentSettled { aborted: true }] {
            output.on_event(event, &mut stdout, &mut stderr).unwrap();
        }
        assert_eq!(
            output.finish(&mut stdout, &mut stderr).unwrap(),
            ExitCode::FAILURE
        );
        assert!(stdout.is_empty());
        assert_eq!(stderr, b"Request aborted\n");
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
        assert_eq!(stderr, b"rate limited\n");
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
