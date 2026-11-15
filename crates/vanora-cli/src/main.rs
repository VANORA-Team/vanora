//! Headless command-line frontend for the shared Vanora runtime.

use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use vanora_core::{
    AgentEvent, AgentSession, ProviderApi, ProviderKind, RunConfig, SessionId, SessionStore,
};

#[derive(Debug, Parser)]
#[command(name = "vanora", version, about = "Headless Rust coding agent")]
struct Args {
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

    /// Provider credential. Falls back to the provider-specific environment variable.
    #[arg(long)]
    api_key: Option<String>,

    /// Resume a Vanora session by ID. New sessions are created by default.
    #[arg(long)]
    session: Option<SessionId>,

    /// Run without saving a session.
    #[arg(long, conflicts_with = "session")]
    no_session: bool,

    /// Run once and print the assistant response (the current CLI is headless by default).
    #[arg(short, long)]
    print: bool,

    /// Working directory exposed to file tools and used for shell commands.
    #[arg(long, default_value = ".")]
    tool_dir: PathBuf,

    /// Initial prompt. If omitted, read it from stdin.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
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
    let args = Args::parse();
    let _print_mode = args.print;
    let provider_name = args
        .provider
        .or_else(|| env::var("VANORA_PROVIDER").ok())
        .context("select a provider with --provider or VANORA_PROVIDER")?;
    let provider = provider_name.parse::<ProviderKind>()?;
    let api_key = args
        .api_key
        .or_else(|| {
            provider
                .api_key_env()
                .iter()
                .find_map(|name| env::var(name).ok())
        })
        .or_else(|| env::var("VANORA_API_KEY").ok())
        .unwrap_or_default();
    let prompt = read_prompt(args.prompt)?;
    let session_store = SessionStore::project(&args.tool_dir);
    let google_cloud_project = args
        .google_cloud_project
        .or_else(|| env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| env::var("GCLOUD_PROJECT").ok());
    let google_cloud_location = args
        .google_cloud_location
        .or_else(|| env::var("GOOGLE_CLOUD_LOCATION").ok());
    let config = RunConfig {
        provider,
        api: args.api,
        model: args.model,
        api_key,
        base_url: args.base_url,
        google_cloud_project,
        google_cloud_location,
        tool_dir: args.tool_dir,
    };
    let mut agent = if args.no_session {
        AgentSession::new(config)?
    } else if let Some(id) = args.session {
        AgentSession::resume(config, session_store, id)?
    } else {
        AgentSession::create(config, session_store)?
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
    agent.prompt(prompt, &mut sink).await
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
