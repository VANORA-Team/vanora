//! Headless command-line frontend for the shared Vanora runtime.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    thread,
};

use anyhow::{Context, Result, bail};
use clap::{ArgAction, ArgGroup, Args as ClapArgs, Parser, ValueEnum};
use vanora_core::model_catalog::{
    RemoteCatalogRefreshOptions, RemoteModelCatalogClient, TypedProviderCatalog,
    merge_provider_models, parse_remote_model_catalog_cache, personalize_openrouter_catalog,
    replace_authoritative_dynamic_provider_models, replace_dynamic_provider_classifier_models,
    replace_dynamic_provider_image_models, replace_dynamic_provider_models,
};
use vanora_core::{
    AgentEvent, AgentSession, InteractionClient, InteractionEvent, InteractionKind,
    InteractionReceiver, InteractionResponse, ModelConfig, ModelRecord, PermissionDecision,
    PermissionMode, PromptTemplates, ProviderApi, RawImageContent, RunConfig, ScopedModel,
    SessionId, SessionStore, SkillCatalog, ThinkingLevel, ThinkingSelection, ToolExecutionMode,
    VanoraSettings, fetch_radius_gateway_config, load_legacy_radius_gateway_config,
    radius_gateway_models, radius_models_store_entry, resolve_model_scope,
};

mod json_events;
mod rpc;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum RunMode {
    Json,
    Rpc,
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
    /// Provider to use. Defaults to VANORA_PROVIDER or Pi's initial-model selection.
    #[arg(long)]
    provider: Option<String>,

    /// Provider model ID. Defaults to Pi's initial-model selection.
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
    #[arg(long, default_value = "ask")]
    permission_mode: PermissionMode,

    /// Provider credential. Falls back to the provider-specific environment variable.
    #[arg(long)]
    api_key: Option<String>,

    /// Resume a Vanora session by ID. New sessions are created by default.
    #[arg(long)]
    session: Option<SessionId>,

    /// Run without saving a session.
    #[arg(long, conflicts_with = "session")]
    no_session: bool,

    /// Working directory exposed to file tools and used for shell commands.
    #[arg(long, default_value = ".")]
    tool_dir: PathBuf,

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
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = "Rust coding agent: TUI by default, headless CLI and server available",
    after_help = "TUI: run `vanora` with no prompt in a terminal. TUI options: --resume <id>, --server <url>, --server-token <token>, --session <id>, --new-session, --use-theme <name>.\nServer mode: vanora serve [--provider PROVIDER] [--model MODEL] [OPTIONS]",
    group(ArgGroup::new("offline_session_action")
        .args(["list_sessions", "export"])
        .conflicts_with_all([
            "session", "no_session", "continue_recent", "name", "images", "print", "mode", "prompt",
        ]))
)]
struct Args {
    #[command(flatten)]
    runtime: RuntimeArgs,

    /// Continue the most recently modified project session, or start a new one.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["session", "no_session"])]
    continue_recent: bool,

    /// List saved project sessions as JSONL without starting an agent.
    #[arg(long)]
    list_sessions: bool,

    /// Export a saved project session to standalone HTML and exit.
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

    /// Run a long-lived JSONL RPC process over stdin/stdout.
    #[arg(long, value_enum, conflicts_with = "print")]
    mode: Option<RunMode>,

    /// Initial prompt. If omitted, read it from stdin.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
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
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("vanora: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// `vanora` with no arguments opens the TUI; TUI-only options route there too.
fn should_launch_tui(argv: &[OsString]) -> bool {
    tui_requested(argv, io::stdin().is_terminal())
}

fn tui_requested(argv: &[OsString], stdin_is_terminal: bool) -> bool {
    if !stdin_is_terminal {
        return false;
    }
    let tokens = argv
        .iter()
        .skip(1)
        .filter_map(|argument| argument.to_str())
        .collect::<Vec<_>>();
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
    let has_server = tokens.contains(&"--server");
    if !has_server
        && tokens
            .iter()
            .any(|token| *token == "--session" || token.starts_with("--session="))
    {
        return false;
    }
    vanora_tui::is_interactive_invocation(argv.iter().cloned())
}

async fn run_cli() -> Result<ExitCode> {
    let argv = env::args_os().collect::<Vec<_>>();
    if argv.get(1).is_some_and(|argument| argument == "serve") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = ServeArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        run_server(args).await?;
        return Ok(ExitCode::SUCCESS);
    }

    if should_launch_tui(&argv) {
        vanora_tui::run().await?;
        return Ok(ExitCode::SUCCESS);
    }

    let args = Args::parse_from(argv);
    let store = SessionStore::project(&args.runtime.tool_dir);
    if args.list_sessions {
        let mut output = io::stdout().lock();
        for session in store
            .list_sessions()
            .context("list saved project sessions")?
        {
            write_json_line(
                &mut output,
                &serde_json::json!({
                    "id": session.id,
                    "name": session.display_name,
                    "createdAtMs": session.created_at_ms,
                    "entryCount": session.entry_count,
                    "activeLeaf": session.active_leaf,
                }),
            )?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(id_arg) = args.export.first() {
        let id: SessionId = id_arg
            .to_str()
            .context("session ID must be valid UTF-8")?
            .parse()
            .with_context(|| format!("invalid session ID {id_arg:?}"))?;
        let output_path = args.export.get(1).map(Path::new);
        let path = vanora_core::export_saved_session_html(
            &store,
            id,
            &args.runtime.tool_dir,
            output_path,
        )?;
        writeln!(io::stdout().lock(), "{}", path.display()).context("report HTML export path")?;
        return Ok(ExitCode::SUCCESS);
    }
    run_agent(args, store).await
}

async fn run_agent(mut args: Args, session_store: SessionStore) -> Result<ExitCode> {
    validate_session_name(args.name.as_deref())?;
    let rpc_mode = args.mode == Some(RunMode::Rpc);
    let json_mode = args.mode == Some(RunMode::Json);
    if rpc_mode && !args.prompt.is_empty() {
        bail!("--mode rpc reads commands from stdin and does not accept an initial prompt");
    }
    if rpc_mode && !args.images.is_empty() {
        bail!(
            "--image cannot be used with --mode rpc; include image blocks in RPC prompt commands"
        );
    }
    let images = if rpc_mode {
        Vec::new()
    } else {
        load_cli_images(&args.images)?
    };
    let prompt = if rpc_mode {
        None
    } else {
        Some(read_prompt(args.prompt)?)
    };
    if args.continue_recent {
        args.runtime.session = session_store
            .most_recent_session_id()
            .context("find most recent project session")?;
    }
    if let Some(id) = args.runtime.session {
        restore_session_model_selection(&mut args.runtime, &session_store, id)?;
    }
    let user_config_dir = user_config_dir()?;
    let settings = VanoraSettings::load(&args.runtime.tool_dir, &user_config_dir);
    let config = build_run_config(&args.runtime, &settings, &user_config_dir).await?;
    let templates = runtime_prompt_templates(&args.runtime, Some(&config.agent_user_dir));
    let skills = runtime_skill_catalog(&args.runtime, Some(&config.agent_user_dir));
    let mut agent = if args.runtime.no_session {
        AgentSession::new(config.with_session_defaults(settings.session_defaults))?
    } else if let Some(id) = args.runtime.session {
        AgentSession::resume(config, session_store, id)?
    } else {
        AgentSession::create(
            config.with_session_defaults(settings.session_defaults),
            session_store,
        )?
    };
    agent.set_prompt_templates(templates);
    agent.set_skill_catalog(skills);
    if let Some(name) = args.name.as_deref() {
        agent.set_session_name(name)?;
    }
    if rpc_mode {
        rpc::run(&mut agent).await?;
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
        final_only: args.print,
        ..TextPromptOutput::default()
    };
    let mut json_event_mapper = json_events::PiJsonEventMapper::default();
    if json_mode {
        let tool_dir = args
            .runtime
            .tool_dir
            .canonicalize()
            .context("canonicalize tool directory for session header")?;
        write_json_line(
            &mut stdout,
            &serde_json::json!({
                "type": "session",
                "version": 3,
                "id": agent.session_id().map(|id| id.to_string()),
                "timestamp": rpc::pi_iso_timestamp(unix_timestamp_ms())
                    .context("format JSON session header timestamp")?,
                "cwd": tool_dir.to_string_lossy().into_owned(),
            }),
        )?;
    }
    let mut sink = |event: AgentEvent| -> Result<()> {
        if json_mode {
            for record in json_event_mapper.map(event)? {
                write_json_line(&mut stdout, &record)?;
            }
            return Ok(());
        }
        text_output.on_event(event, &mut stdout, &mut stderr)
    };
    let result = agent
        .prompt_with_raw_images(
            prompt.expect("non-RPC mode always reads a prompt"),
            images,
            &mut sink,
        )
        .await;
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
struct TextPromptOutput {
    final_only: bool,
    wrote_text: bool,
    final_assistant: Option<serde_json::Value>,
    stop_reason: Option<String>,
    pending_error: Option<String>,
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

    fn finish(self, stdout: &mut impl Write, stderr: &mut impl Write) -> Result<ExitCode> {
        let stop_reason = self.stop_reason.as_deref();
        if matches!(stop_reason, Some("error" | "aborted")) {
            if let Some(error) = self.pending_error.as_deref() {
                self.report_error(stderr, error)?;
            }
            return Ok(ExitCode::FAILURE);
        }
        if let Some(content) = self
            .final_assistant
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
        if stop_reason == Some("length") {
            writeln!(
                stderr,
                "Response was truncated: the model reached its output token limit."
            )
            .context("write truncation diagnostic")?;
            return Ok(ExitCode::FAILURE);
        }
        Ok(ExitCode::SUCCESS)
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
        if self.final_only {
            writeln!(stderr, "{error}")
        } else {
            let label = if self.stop_reason.as_deref() == Some("aborted") {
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

async fn run_server(mut args: ServeArgs) -> Result<()> {
    validate_session_name(args.name.as_deref())?;
    if args.runtime.no_session {
        bail!("server mode requires a persistent session and cannot use --no-session");
    }
    if !args.listen.ip().is_loopback() && args.tls_cert.is_none() {
        bail!("non-loopback server listeners require --tls-cert and --tls-key");
    }

    let (owner_token, generated_token) = match env::var("VANORA_SERVER_TOKEN") {
        Ok(token) => (token, false),
        Err(env::VarError::NotPresent) => (SessionId::new().to_string(), true),
        Err(error) => return Err(error).context("read VANORA_SERVER_TOKEN"),
    };
    vanora_server::validate_owner_token(&owner_token)?;

    let tls = match (args.tls_cert.as_ref(), args.tls_key.as_ref()) {
        (Some(cert), Some(key)) => Some(vanora_server::TlsConfig::from_pem_files(cert, key).await?),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be provided together"),
    };

    let store = SessionStore::project(&args.runtime.tool_dir);
    let explicit_model_selection = args.runtime.provider.is_some()
        || args.runtime.model.is_some()
        || args.runtime.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some();
    if !explicit_model_selection && let Some(id) = args.runtime.session {
        restore_session_model_selection(&mut args.runtime, &store, id)?;
    }
    let user_config_dir = user_config_dir()?;
    let settings = VanoraSettings::load(&args.runtime.tool_dir, &user_config_dir);
    let mut config = build_run_config(&args.runtime, &settings, &user_config_dir).await?;
    let resume_config =
        (explicit_model_selection || args.runtime.thinking.is_some()).then(|| config.clone());
    if config.thinking_selection == ThinkingSelection::Unspecified
        && let Some(selection) = settings.default_thinking_level
    {
        config.thinking_selection = selection;
    }
    let durable = vanora_server::DurableManager::open_with_agent(
        args.runtime.tool_dir.join(".vanora/durable.sqlite"),
        &config,
    )?;
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind Vanora server to {}", args.listen))?;
    let templates = runtime_prompt_templates(&args.runtime, None);
    let skills = runtime_skill_catalog(&args.runtime, None);
    let sessions =
        vanora_server::SessionManager::with_prompt_resources(store, config, templates, skills)
            .with_session_defaults(settings.session_defaults);
    let startup_session_id = args.runtime.session;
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

    let grants_database = args.runtime.tool_dir.join(".vanora/grants.sqlite");
    match tls {
        Some(tls) => {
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
        None => {
            vanora_server::serve(listener, sessions, durable, owner_token, grants_database).await
        }
    }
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

async fn build_run_config(
    args: &RuntimeArgs,
    settings: &VanoraSettings,
    user_config_dir: &Path,
) -> Result<RunConfig> {
    let model_config = ModelConfig::load_default()?;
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
        let preferred = settings
            .default_provider
            .as_deref()
            .zip(settings.default_model.as_deref())
            .and_then(|(provider_id, model_id)| {
                let provider = candidates
                    .iter()
                    .find(|entry| entry.provider.id() == provider_id)?;
                let model = provider.models.iter().find(|model| model.id == model_id)?;
                Some((provider, model))
            });
        let (selected_provider, selected_model) = preferred
            .or_else(|| vanora_core::select_configured_chat_model(&candidates))
            .with_context(|| {
                if let Some(requested_provider) = &requested_provider {
                    format!(
                        "no authenticated chat model is available for provider {}; pass --model to select one explicitly",
                        requested_provider.id()
                    )
                } else {
                    "no authenticated provider chat model is available; configure provider auth or pass --provider and --model".to_owned()
                }
            })?;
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
    };
    let base_url = args.base_url.clone().or(auth.base_url);
    let api_key = auth.api_key;
    let mut request_options = auth.request_options;
    settings.apply_provider_retry_options(&mut request_options);
    if provider.is_builtin() {
        refresh_runtime_model_catalog(
            provider.id(),
            (!api_key.is_empty()).then_some(api_key.as_str()),
            base_url.as_deref(),
        )
        .await;
    }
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
    let scoped_models = match configured_model_patterns(args, settings) {
        Some(patterns) if !patterns.is_empty() => {
            resolve_cli_model_scope(&patterns, &model_config).await?
        }
        _ => Vec::new(),
    };
    let project_root = args
        .tool_dir
        .canonicalize()
        .with_context(|| format!("resolve tool directory {}", args.tool_dir.display()))?;
    Ok(RunConfig {
        provider,
        api: args.api,
        model,
        api_key,
        api_key_override: args.api_key.clone(),
        base_url_override: args.base_url.clone(),
        base_url,
        google_cloud_project,
        google_cloud_location,
        tool_dir: args.tool_dir.clone(),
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
        thinking_selection: args
            .thinking
            .map(ThinkingArg::selection)
            .or(settings
                .default_thinking_level
                .filter(|_| args.session.is_none()))
            .unwrap_or(ThinkingSelection::Unspecified),
        permission_mode: args.permission_mode,
        tool_execution_mode: ToolExecutionMode::Parallel,
        mcp: vanora_core::McpConfig::load_for_project(&project_root)?,
        scoped_models,
    })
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

async fn resolve_cli_model_scope(
    patterns: &[String],
    model_config: &ModelConfig,
) -> Result<Vec<ScopedModel>> {
    let providers =
        vanora_core::configured_chat_models_with_config(None, None, None, None, Some(model_config))
            .await?;
    let models: Vec<ModelRecord> = providers
        .into_iter()
        .flat_map(|provider| provider.models)
        .collect();
    let resolved = resolve_model_scope(patterns, &models);
    for diagnostic in &resolved.diagnostics {
        eprintln!("vanora: warning: {}", diagnostic.message);
    }
    Ok(resolved.models)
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

async fn refresh_runtime_model_catalog(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
) {
    if provider_id == "radius" {
        refresh_runtime_radius_model_catalog(credential, base_url).await;
        return;
    }

    let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) else {
        eprintln!("vanora: cannot locate the home directory; using bundled model catalog");
        replace_dynamic_provider_models(provider_id, Vec::new());
        replace_dynamic_provider_image_models(provider_id, Vec::new());
        replace_dynamic_provider_classifier_models(provider_id, Vec::new());
        return;
    };
    let data_dir = PathBuf::from(home).join(".vanora");
    let store_path = data_dir.join("models-store.json");
    let (mut store, can_persist) = match std::fs::read(&store_path) {
        Ok(bytes) => match serde_json::from_slice::<BTreeMap<String, serde_json::Value>>(&bytes) {
            Ok(store) => (store, true),
            Err(error) => {
                eprintln!(
                    "vanora: cannot parse model catalog cache {}: {error}",
                    store_path.display()
                );
                (BTreeMap::new(), false)
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (BTreeMap::new(), true),
        Err(error) => {
            eprintln!(
                "vanora: cannot read model catalog cache {}: {error}",
                store_path.display()
            );
            (BTreeMap::new(), false)
        }
    };
    let stored = store.get(provider_id).cloned().and_then(|value| {
        match parse_remote_model_catalog_cache(provider_id, value) {
            Ok(cache) => Some(cache),
            Err(error) => {
                eprintln!(
                    "vanora: ignoring invalid model catalog entry for {provider_id}: {error}"
                );
                None
            }
        }
    });

    let result = RemoteModelCatalogClient::default()
        .refresh_provider(
            provider_id,
            stored.as_ref(),
            RemoteCatalogRefreshOptions::default(),
        )
        .await;
    let catalog = match result {
        Ok(refresh) => {
            if let Some(error) = refresh.error.as_deref() {
                eprintln!("vanora: model catalog refresh for {provider_id} failed: {error}");
            }
            if let Some(cache) = refresh.cache {
                match serde_json::to_value(cache) {
                    Ok(cache) => {
                        store.insert(provider_id.to_owned(), cache);
                        if can_persist
                            && let Err(error) =
                                persist_model_catalog_store(&data_dir, &store_path, &store)
                        {
                            eprintln!("vanora: cannot save model catalog cache: {error}");
                        }
                    }
                    Err(error) => {
                        eprintln!("vanora: cannot serialize model catalog cache: {error}")
                    }
                }
            }
            TypedProviderCatalog {
                models: refresh.models,
                images: refresh.images,
                classifiers: refresh.classifiers,
                raw_typed_models: refresh.raw_typed_models,
            }
        }
        Err(error) => {
            eprintln!("vanora: model catalog refresh for {provider_id} failed: {error:#}");
            stored
                .as_ref()
                .map(|cache| cache.catalog_newer_than(0))
                .unwrap_or_default()
        }
    };
    let TypedProviderCatalog {
        models: remote_models,
        images,
        classifiers,
        raw_typed_models,
    } = catalog;
    let (models, image_models, classifier_models) = if provider_id == "openrouter" {
        let unpersonalized_models = merge_provider_models(provider_id, &remote_models);
        let personalization_catalog = TypedProviderCatalog {
            models: unpersonalized_models.clone(),
            images: images.clone(),
            classifiers: classifiers.clone(),
            raw_typed_models,
        };
        match personalize_openrouter_catalog(personalization_catalog, credential, base_url, None)
            .await
        {
            Ok(personalized) => (
                personalized.models,
                personalized.images,
                personalized.classifiers,
            ),
            Err(error) => {
                eprintln!(
                    "vanora: OpenRouter model catalog personalization failed; using the unpersonalized catalog: {error:#}"
                );
                (unpersonalized_models, images, classifiers)
            }
        }
    } else {
        (remote_models, images, classifiers)
    };
    // This is a metadata overlay only. `find_model` can still fall back to bundled static
    // records, so OpenRouter personalization does not reject an explicitly supplied model ID.
    replace_dynamic_provider_models(provider_id, models);
    replace_dynamic_provider_image_models(provider_id, image_models);
    replace_dynamic_provider_classifier_models(provider_id, classifier_models);
}

async fn refresh_runtime_radius_model_catalog(credential: Option<&str>, gateway: Option<&str>) {
    let use_bundled_catalog = radius_gateway_uses_default_catalog(gateway);
    let mut store = BTreeMap::new();
    let mut can_persist = false;
    let store_paths = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|home| {
            let data_dir = PathBuf::from(home).join(".vanora");
            let store_path = data_dir.join("models-store.json");
            (data_dir, store_path)
        });

    if let Some((_, store_path)) = &store_paths {
        match std::fs::read(store_path) {
            Ok(bytes) => {
                match serde_json::from_slice::<BTreeMap<String, serde_json::Value>>(&bytes) {
                    Ok(stored) => {
                        store = stored;
                        can_persist = true;
                    }
                    Err(error) => eprintln!(
                        "vanora: cannot parse model catalog cache {}: {error}",
                        store_path.display()
                    ),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => can_persist = true,
            Err(error) => eprintln!(
                "vanora: cannot read model catalog cache {}: {error}",
                store_path.display()
            ),
        }
    } else {
        eprintln!("vanora: cannot locate the home directory; Radius models will not be persisted");
    }

    let stored = store.get("radius").cloned().and_then(|value| {
        match parse_remote_model_catalog_cache("radius", value) {
            // Vanora previously used the generic pi.dev cache for Radius.
            // That feed is not account-specific and cannot stand in for the
            // gateway's authoritative `/v1/config` model list.
            Ok(cache) if cache.last_modified.is_none() && cache.etag.is_none() => Some(cache),
            Ok(_) => None,
            Err(error) => {
                eprintln!("vanora: ignoring invalid Radius model catalog cache: {error}");
                None
            }
        }
    });

    // A stored entry, including an empty one, is authoritative. Only import
    // gatewayConfig from auth.json when no ModelsStore entry exists.
    let (models, authoritative) = if let Some(stored) = &stored {
        (stored.models.clone(), true)
    } else {
        match load_legacy_radius_gateway_config() {
            Ok(Some(config)) => {
                let models = radius_gateway_models("radius", &config);
                let authoritative = !models.is_empty() || !use_bundled_catalog;
                (models, authoritative)
            }
            Ok(None) => (Vec::new(), !use_bundled_catalog),
            Err(error) => {
                eprintln!("vanora: cannot read legacy Radius model catalog: {error:#}");
                (Vec::new(), !use_bundled_catalog)
            }
        }
    };
    if authoritative {
        replace_authoritative_dynamic_provider_models("radius", models.clone());
    } else {
        replace_dynamic_provider_models("radius", models.clone());
    }

    let imported_legacy = stored.is_none() && authoritative;
    if imported_legacy {
        let checked_at = radius_catalog_checked_at();
        store.insert(
            "radius".to_owned(),
            radius_models_store_entry(&models, checked_at),
        );
        persist_radius_model_catalog_store(store_paths.as_ref(), can_persist, &store);
    }

    if credential.is_none_or(str::is_empty) {
        return;
    }

    match fetch_radius_gateway_config(gateway, credential).await {
        Ok(config) => {
            let models = radius_gateway_models("radius", &config);
            replace_authoritative_dynamic_provider_models("radius", models.clone());
            store.insert(
                "radius".to_owned(),
                radius_models_store_entry(&models, radius_catalog_checked_at()),
            );
            persist_radius_model_catalog_store(store_paths.as_ref(), can_persist, &store);
        }
        Err(error) => {
            eprintln!("vanora: Radius model catalog refresh failed: {error:#}");
        }
    }
}

fn radius_gateway_uses_default_catalog(gateway: Option<&str>) -> bool {
    const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
    const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";

    let gateway = gateway
        .filter(|gateway| !gateway.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| env::var(GATEWAY_ENV).ok())
        .unwrap_or_else(|| DEFAULT_GATEWAY.to_owned());
    let with_scheme = if gateway
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        || gateway
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        gateway
    } else {
        format!("https://{gateway}")
    };
    with_scheme.trim_end_matches('/') == DEFAULT_GATEWAY
}

fn radius_catalog_checked_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn persist_radius_model_catalog_store(
    paths: Option<&(PathBuf, PathBuf)>,
    can_persist: bool,
    store: &BTreeMap<String, serde_json::Value>,
) {
    let Some((data_dir, store_path)) = paths else {
        return;
    };
    if can_persist && let Err(error) = persist_model_catalog_store(data_dir, store_path, store) {
        eprintln!("vanora: cannot save Radius model catalog cache: {error}");
    }
}

fn persist_model_catalog_store(
    data_dir: &std::path::Path,
    store_path: &std::path::Path,
    store: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("create model catalog directory {}", data_dir.display()))?;
    let contents = serde_json::to_vec_pretty(store).context("serialize model catalog cache")?;
    std::fs::write(store_path, contents)
        .with_context(|| format!("write model catalog cache {}", store_path.display()))
}

fn user_config_dir() -> Result<PathBuf> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .context("cannot locate the home directory for Vanora configuration")?;
    Ok(PathBuf::from(home).join(".vanora"))
}

fn runtime_prompt_templates(
    args: &RuntimeArgs,
    agent_user_dir: Option<&Path>,
) -> Arc<PromptTemplates> {
    let defaults = !args.no_prompt_templates;
    let user_dir = agent_user_dir
        .filter(|_| defaults)
        .and_then(Path::parent)
        .map(|root| root.join("prompts"));
    Arc::new(PromptTemplates::discover(
        defaults.then_some(args.tool_dir.as_path()),
        user_dir.as_deref(),
        &args.prompt_templates,
    ))
}

fn runtime_skill_catalog(args: &RuntimeArgs, agent_user_dir: Option<&Path>) -> Arc<SkillCatalog> {
    let defaults = !args.no_skills;
    let mut user_dirs = Vec::new();
    if let Some(data_dir) = agent_user_dir.filter(|_| defaults).and_then(Path::parent) {
        user_dirs.push(data_dir.join("skills"));
        if let Some(user_dir) = data_dir.parent() {
            user_dirs.push(user_dir.join(".agents/skills"));
        }
    }
    Arc::new(SkillCatalog::discover(
        defaults.then_some(args.tool_dir.as_path()),
        &user_dirs,
        &args.skills,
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
            loop {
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
                if !print_interaction_prompt(request.kind()) {
                    break;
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
                    continue;
                };
                let response = build_interaction_response(request.kind(), &input);
                if let Err(error) = request.respond(response) {
                    eprintln!("vanora: could not deliver interaction response: {error:#}");
                }
            }
        });
    })
}

fn print_interaction_prompt(kind: &InteractionKind) -> bool {
    match kind {
        InteractionKind::Question { question, choices } => {
            eprintln!("\nQuestion: {}", sanitize_terminal_text(question));
            for (index, choice) in choices.iter().enumerate() {
                eprintln!("  {}. {}", index + 1, sanitize_terminal_text(choice));
            }
            eprint!("Answer: ");
        }
        InteractionKind::Permission { tool_name, input } => {
            eprintln!(
                "\nPermission request: {}",
                sanitize_terminal_text(tool_name)
            );
            eprintln!("Input: {input}");
            eprint!("[a]llow once, [s]ession, [d]eny: ");
        }
    }
    io::stderr().flush().is_ok()
}

fn build_interaction_response(kind: &InteractionKind, input: &str) -> InteractionResponse {
    match kind {
        InteractionKind::Question { choices, .. } => {
            let answer = input.trim_end_matches(['\r', '\n']).to_owned();
            let answer = answer
                .parse::<usize>()
                .ok()
                .and_then(|choice| choice.checked_sub(1))
                .and_then(|choice| choices.get(choice))
                .cloned()
                .unwrap_or(answer);
            InteractionResponse::Answer(answer)
        }
        InteractionKind::Permission { .. } => {
            let decision = match input.trim().to_ascii_lowercase().as_str() {
                "a" | "allow" | "allow-once" | "once" | "1" => PermissionDecision::AllowOnce,
                "s" | "session" | "allow-session" | "2" => PermissionDecision::AllowSession,
                _ => PermissionDecision::Deny,
            };
            InteractionResponse::Permission(decision)
        }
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

fn read_prompt(arguments: Vec<String>) -> Result<String> {
    let argument_prompt = arguments.join(" ");
    let mut stdin_prompt = String::new();
    if !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut stdin_prompt)
            .context("read prompt from stdin")?;
    } else if argument_prompt.is_empty() {
        bail!("provide a prompt or pipe one through stdin");
    }
    let stdin_prompt = stdin_prompt.trim_end_matches(['\r', '\n']);
    let prompt = match (stdin_prompt.is_empty(), argument_prompt.is_empty()) {
        (true, true) => bail!("prompt is empty"),
        (true, false) => argument_prompt,
        (false, true) => stdin_prompt.to_owned(),
        (false, false) => format!("{stdin_prompt}\n{argument_prompt}"),
    };
    Ok(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn plain_invocation_opens_the_tui() {
        assert!(tui_requested(&argv(&["vanora"]), true));
        assert!(!tui_requested(&argv(&["vanora"]), false));
    }

    #[test]
    fn headless_flags_keep_the_cli_path() {
        for args in [
            &["vanora", "--print", "hi"][..],
            &["vanora", "-p", "hi"],
            &["vanora", "--mode", "json"],
            &["vanora", "--mode=rpc"],
            &["vanora", "--list-sessions"],
            &["vanora", "--export", "id"],
            &["vanora", "--no-session"],
            &["vanora", "--session", "id"],
            &["vanora", "--session=id"],
            &["vanora", "hello"],
        ] {
            assert!(!tui_requested(&argv(args), true), "{args:?}");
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
            assert!(tui_requested(&argv(args), true), "{args:?}");
        }
        assert!(!tui_requested(
            &argv(&["vanora", "--resume", "00000000-0000-4000-8000-000000000000"]),
            false
        ));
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
}
