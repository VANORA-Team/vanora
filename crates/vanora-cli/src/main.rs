//! Headless command-line frontend for the shared Vanora runtime.

use std::{
    env,
    io::{self, BufRead, IsTerminal, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    thread,
};

use anyhow::{Context, Result, bail};
use clap::{Args as ClapArgs, Parser, ValueEnum};
use vanora_core::{
    AgentEvent, AgentSession, InteractionClient, InteractionKind, InteractionReceiver,
    InteractionResponse, PermissionDecision, PermissionMode, ProviderApi, ProviderKind, RunConfig,
    SessionId, SessionStore,
};

mod rpc;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum RunMode {
    Rpc,
}

#[derive(Clone, Debug, ClapArgs)]
struct RuntimeArgs {
    /// Provider to use. Defaults to VANORA_PROVIDER.
    #[arg(long)]
    provider: Option<String>,

    /// Provider model ID.
    #[arg(long)]
    model: String,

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
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = "Headless Rust coding agent",
    after_help = "Server mode: vanora serve --model <MODEL> [OPTIONS]"
)]
struct Args {
    #[command(flatten)]
    runtime: RuntimeArgs,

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

    /// Loopback address for the local server.
    #[arg(long, default_value = "127.0.0.1:7717")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vanora: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<()> {
    let argv = env::args_os().collect::<Vec<_>>();
    if argv.get(1).is_some_and(|argument| argument == "serve") {
        let program = argv.first().cloned().unwrap_or_else(|| "vanora".into());
        let args = ServeArgs::parse_from(std::iter::once(program).chain(argv.into_iter().skip(2)));
        return run_server(args).await;
    }

    let args = Args::parse_from(argv);
    run_agent(args).await
}

async fn run_agent(args: Args) -> Result<()> {
    let _print_mode = args.print;
    let rpc_mode = args.mode == Some(RunMode::Rpc);
    if rpc_mode && !args.prompt.is_empty() {
        bail!("--mode rpc reads commands from stdin and does not accept an initial prompt");
    }
    let prompt = if rpc_mode {
        None
    } else {
        Some(read_prompt(args.prompt)?)
    };
    let session_store = SessionStore::project(&args.runtime.tool_dir);
    let config = build_run_config(&args.runtime).await?;
    let mut agent = if args.runtime.no_session {
        AgentSession::new(config)?
    } else if let Some(id) = args.runtime.session {
        AgentSession::resume(config, session_store, id)?
    } else {
        AgentSession::create(config, session_store)?
    };
    if rpc_mode {
        return rpc::run(&mut agent).await;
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
    let mut wrote_text = false;
    let mut stdout = io::stdout();
    let mut sink = |event: AgentEvent| -> Result<()> {
        match event {
            AgentEvent::TextDelta { text } => {
                stdout
                    .write_all(text.as_bytes())
                    .context("write assistant output")?;
                stdout.flush().context("flush assistant output")?;
                wrote_text = true;
            }
            AgentEvent::AgentEnd | AgentEvent::AgentError { .. } if wrote_text => {
                stdout.write_all(b"\n").context("write output newline")?;
                stdout.flush().context("flush output newline")?;
                wrote_text = false;
            }
            _ => {}
        }
        Ok(())
    };
    let result = agent
        .prompt(
            prompt.expect("non-RPC mode always reads a prompt"),
            &mut sink,
        )
        .await;
    drop(agent);
    if let Some(worker) = interaction_worker {
        if worker.join().is_err() && result.is_ok() {
            bail!("interaction worker exited unexpectedly");
        }
    }
    result
}

async fn run_server(args: ServeArgs) -> Result<()> {
    if args.runtime.no_session {
        bail!("server mode requires a persistent session and cannot use --no-session");
    }
    if !args.listen.ip().is_loopback() {
        bail!("server mode currently only listens on loopback addresses");
    }

    let (owner_token, generated_token) = match env::var("VANORA_SERVER_TOKEN") {
        Ok(token) => (token, false),
        Err(env::VarError::NotPresent) => (SessionId::new().to_string(), true),
        Err(error) => return Err(error).context("read VANORA_SERVER_TOKEN"),
    };
    vanora_server::validate_owner_token(&owner_token)?;

    let store = SessionStore::project(&args.runtime.tool_dir);
    let config = build_run_config(&args.runtime).await?;
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind Vanora server to {}", args.listen))?;
    let sessions = vanora_server::SessionManager::new(store, config);
    let session = if let Some(id) = args.runtime.session {
        sessions.resume_session(id)?
    } else {
        sessions.create_session()?
    };
    let session_id = session.session_id();

    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    eprintln!("Vanora server listening at http://{address}");
    eprintln!("session: {session_id}");
    if generated_token {
        eprintln!("owner bearer token (shown once): {owner_token}");
    } else {
        eprintln!("owner bearer token: read from VANORA_SERVER_TOKEN");
    }

    let grants_database = args.runtime.tool_dir.join(".vanora/grants.sqlite");
    vanora_server::serve(listener, sessions, owner_token, grants_database).await
}

async fn build_run_config(args: &RuntimeArgs) -> Result<RunConfig> {
    let provider_name = args
        .provider
        .clone()
        .or_else(|| env::var("VANORA_PROVIDER").ok())
        .context("select a provider with --provider or VANORA_PROVIDER")?;
    let provider = provider_name.parse::<ProviderKind>()?;
    let api_key = if let Some(api_key) = args.api_key.clone() {
        api_key
    } else if let Some(api_key) = vanora_core::resolve_pi_credential_token(provider.id()).await? {
        api_key
    } else {
        provider
            .api_key_env()
            .iter()
            .find_map(|name| env::var(name).ok())
            .or_else(|| env::var("VANORA_API_KEY").ok())
            .unwrap_or_default()
    };
    let google_cloud_project = args
        .google_cloud_project
        .clone()
        .or_else(|| env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| env::var("GCLOUD_PROJECT").ok());
    let google_cloud_location = args
        .google_cloud_location
        .clone()
        .or_else(|| env::var("GOOGLE_CLOUD_LOCATION").ok());
    let project_root = args
        .tool_dir
        .canonicalize()
        .with_context(|| format!("resolve tool directory {}", args.tool_dir.display()))?;
    Ok(RunConfig {
        provider,
        api: args.api,
        model: args.model.clone(),
        api_key,
        base_url: args.base_url.clone(),
        google_cloud_project,
        google_cloud_location,
        tool_dir: args.tool_dir.clone(),
        agent_user_dir: user_agent_dir()?,
        agent_project_dir: project_root.join(".vanora/agents"),
        permission_mode: args.permission_mode,
    })
}

fn user_agent_dir() -> Result<PathBuf> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .context("cannot locate the home directory for user subagent definitions")?;
    Ok(PathBuf::from(home).join(".vanora/agents"))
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
        let stdin = io::stdin();
        let mut input = String::new();
        while let Some(request) = runtime.block_on(receiver.recv()) {
            let response = match request.kind() {
                InteractionKind::Question { question, choices } => {
                    eprintln!("\nQuestion: {}", sanitize_terminal_text(question));
                    for (index, choice) in choices.iter().enumerate() {
                        eprintln!("  {}. {}", index + 1, sanitize_terminal_text(choice));
                    }
                    eprint!("Answer: ");
                    if io::stderr().flush().is_err() {
                        break;
                    }
                    input.clear();
                    match stdin.lock().read_line(&mut input) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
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
                    }
                }
                InteractionKind::Permission {
                    tool_name,
                    input: tool_input,
                } => {
                    eprintln!(
                        "\nPermission request: {}",
                        sanitize_terminal_text(tool_name)
                    );
                    eprintln!("Input: {tool_input}");
                    eprint!("[a]llow once, [s]ession, [d]eny: ");
                    if io::stderr().flush().is_err() {
                        break;
                    }
                    input.clear();
                    match stdin.lock().read_line(&mut input) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let decision = match input.trim().to_ascii_lowercase().as_str() {
                                "a" | "allow" | "allow-once" | "once" | "1" => {
                                    PermissionDecision::AllowOnce
                                }
                                "s" | "session" | "allow-session" | "2" => {
                                    PermissionDecision::AllowSession
                                }
                                _ => PermissionDecision::Deny,
                            };
                            InteractionResponse::Permission(decision)
                        }
                    }
                }
            };
            if let Err(error) = request.respond(response) {
                eprintln!("vanora: could not deliver interaction response: {error:#}");
            }
        }
    })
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
