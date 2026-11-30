//! Self-hosted relay integration with the upstream desktop adapter.

use std::{
    collections::HashSet,
    env,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncReader, Lines},
    process::{ChildStdout, Command},
    time::timeout,
};
use url::{Host, Url};
use vanora_core::{SessionId, SessionStore, session_rpc::SessionHistoryFormat};

const TOKEN_ENV: &str = "VANORA_RELAY_ACCESS_TOKEN";
const SIGNAL_ENV: &str = "VANORA_RELAY_SIGNAL_URL";
const WORKER_STATE_ENV: &str = "VANORA_RELAY_WORKER_STATE_DIR";
const DESKTOP_PROFILE_ENV: &str = "VANORA_RELAY_DESKTOP_PROFILE";
const WORKER_SANDBOX_MODE_ENV: &str = "VANORA_RELAY_WORKER_SANDBOX_MODE";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const RELAY_TOOLS: [&str; 7] = ["read", "grep", "find", "ls", "edit", "write", "bash"];

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Access {
    Read,
    Control,
}

impl Access {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "relay",
    bin_name = "vanora relay",
    about = "Share a workspace through a self-hosted Vanora Relay"
)]
pub(super) struct RelayArgs {
    /// WebSocket signal URL. Defaults to VANORA_RELAY_SIGNAL_URL.
    #[arg(long)]
    signal_url: Option<String>,
    /// Local workspace explicitly shared with paired devices.
    #[arg(long)]
    workspace: PathBuf,
    /// Upstream vanora-desktop executable.
    #[arg(long, default_value = "vanora-desktop")]
    adapter: PathBuf,
    /// Root directory for workspace profiles. Defaults to ~/.vanora/relay.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Desktop name shown on the paired device.
    #[arg(long)]
    name: Option<String>,
    /// Access granted by the new pairing link.
    #[arg(long, value_enum, default_value = "control")]
    access: Access,
    /// Built-in tools exposed to the model. Omit for text-only conversations.
    #[arg(long, value_delimiter = ',', value_parser = clap::builder::PossibleValuesParser::new(RELAY_TOOLS))]
    tools: Vec<String>,
    /// Sandbox mode for relay worker sessions. Defaults to workspace-write when
    /// mutating tools are enabled, or read-only otherwise.
    #[arg(long, value_name = "MODE", value_parser = ["read-only", "workspace-write"])]
    sandbox_mode: Option<String>,
    /// Put the relay token in the pairing link for one-step setup.
    #[arg(long)]
    include_token: bool,
    /// Revoke all previously paired devices before creating a new invitation.
    #[arg(long)]
    revoke_all: bool,
}

struct Signal {
    url: Url,
    token: String,
}

impl Signal {
    fn load(explicit: Option<String>) -> Result<Self> {
        let raw = explicit
            .or_else(|| env::var(SIGNAL_ENV).ok())
            .or_else(|| env::var("VANORA_RELAY_SELF_SIGNAL_URL").ok())
            .with_context(|| format!("set --signal-url or {SIGNAL_ENV}"))?;
        let token = env::var(TOKEN_ENV)
            .or_else(|_| env::var("VANORA_RELAY_SELF_TOKEN"))
            .with_context(|| format!("read {TOKEN_ENV}"))?;
        ensure!(
            (32..=512).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "{TOKEN_ENV} must contain 32 to 512 visible ASCII characters"
        );
        Ok(Self {
            url: signal_url(&raw)?,
            token,
        })
    }
}

fn signal_url(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw).context("invalid relay signal URL")?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none(),
        "relay signal URL must not contain user-info, a query, or a fragment"
    );
    let loopback = match url.host().context("relay signal URL needs a hostname")? {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
    };
    ensure!(
        url.scheme() == "wss" || (url.scheme() == "ws" && loopback),
        "relay signal URL must use wss (ws is accepted for loopback hosts)"
    );
    if matches!(url.path(), "" | "/") {
        url.set_path("/v1/signal");
    }
    Ok(url)
}

fn workspace_id(workspace: &str) -> String {
    let hash = Sha256::digest(workspace.as_bytes());
    let suffix: String = hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("workspace-{suffix}")
}

pub(super) async fn run(args: RelayArgs) -> Result<()> {
    let signal = Signal::load(args.signal_url)?;
    let workspace = args
        .workspace
        .canonicalize()
        .context("resolve shared workspace")?;
    ensure!(workspace.is_dir(), "shared workspace must be a directory");
    let workspace_name = workspace
        .to_str()
        .context("shared workspace must be valid UTF-8")?;
    let workspace_id = workspace_id(workspace_name);
    let state_dir = match args.state_dir {
        Some(directory) => directory,
        None => super::user_config_dir()?.join("relay"),
    }
    .join(&workspace_id);
    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory
        .create(&state_dir)
        .context("create relay profile")?;
    let state_dir = state_dir.canonicalize().context("resolve relay profile")?;
    let v3_dir = state_dir.join("shared");
    let mut config = tempfile::Builder::new()
        .prefix("desktop-")
        .suffix(".json")
        .tempfile_in(&state_dir)
        .context("create desktop adapter configuration")?;
    serde_json::to_writer(config.as_file_mut(), &json!({
        "executable": env::current_exe().context("locate Vanora executable")?,
        "workspaces": [{
            "id": workspace_id,
            "title": workspace.file_name().and_then(|name| name.to_str()).unwrap_or(workspace_name),
            "working_dir": workspace,
            "session_dir": v3_dir,
            "owner": "local",
            "relay_access": true,
            "tools": args.tools,
        }],
    })).context("write desktop adapter configuration")?;

    let mut command = Command::new(&args.adapter);
    command
        .env_remove(vanora_core::OSC7577_TOKEN_ENV)
        .args([
            "serve",
            "-sidecar",
            "-relay=false",
            "-identity=",
            "-ca-hex=",
            "-signal=",
        ])
        .arg("-config")
        .arg(config.path())
        .arg("-state-dir")
        .arg(&state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    if let Some(name) = args.name {
        command.arg("-name").arg(name);
    }
    // The upstream adapter passes its environment to model subprocesses.
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|key| {
            let key = key.to_ascii_uppercase();
            key.starts_with("VANORA_RELAY_") || key == "VANORA_CLIENT_TOKEN"
        }) {
            command.env_remove(key);
        }
    }
    command.env(WORKER_STATE_ENV, &state_dir);
    if let Some(sandbox_mode) = args.sandbox_mode.as_deref() {
        command.env(WORKER_SANDBOX_MODE_ENV, sandbox_mode);
    }
    let mut child = command.spawn().with_context(|| {
        format!(
            "start the upstream vanora-desktop adapter at {}",
            args.adapter.display()
        )
    })?;
    let mut input = child.stdin.take().context("open desktop adapter input")?;
    let mut events =
        AsyncReader::new(child.stdout.take().context("open desktop adapter output")?).lines();
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    let startup = async {
        loop {
            let event = next_event(&mut events, &signal.token).await?;
            if event_type(&event) == "ready" {
                ensure!(
                    event.get("relay_auth").is_some_and(Value::is_string),
                    "desktop adapter uses an older Sidecar API; install a current vanora-desktop"
                );
                break;
            }
        }
        send(
            &mut input,
            json!({
                "type": "access.relay.set", "request_id": "enable-relay",
                "auth": "token", "enabled": true,
                "signal_url": signal.url.as_str(), "access_token": signal.token,
            }),
        )
        .await?;
        let (mut ready, mut online) = (false, false);
        while !ready || !online {
            let event = next_event(&mut events, &signal.token).await?;
            ready |= event_type(&event) == "access.ok"
                && event.get("request_id").and_then(Value::as_str) == Some("enable-relay");
            if is_token_relay_event(&event) {
                online = match event_type(&event) {
                    "online" => true,
                    "offline" => false,
                    _ => online,
                };
            }
        }
        if args.revoke_all {
            // Enabling selects the requested server's roster in the shared token vault.
            send(
                &mut input,
                json!({"type":"access.relay.clients.revoke","request_id":"revoke-all","auth":"token"}),
            )
            .await?;
            await_reply(&mut events, "revoke-all", &signal.token).await?;
        }
        send(
            &mut input,
            json!({
                "type": "access.relay.invite.create", "request_id": "invite",
                "access": args.access.as_str(), "include_token": args.include_token,
            }),
        )
        .await?;
        let invite = await_reply(&mut events, "invite", &signal.token).await?;
        ensure!(
            event_type(&invite) == "access.relay.invite.created" && is_token_relay_event(&invite),
            "unexpected desktop adapter invitation reply"
        );
        let link = invite
            .get("link")
            .and_then(Value::as_str)
            .context("desktop adapter returned no pairing link")?;
        println!("{link}");
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = timeout(STARTUP_TIMEOUT, startup) => result.context("timed out starting self-hosted relay")??,
        result = &mut shutdown => {
            result.context("listen for Ctrl-C")?;
            drop(input);
            timeout(Duration::from_secs(5), child.wait()).await.context("wait for desktop adapter shutdown")??;
            return Ok(());
        }
    }
    eprintln!("Vanora Relay is online. Pair from the mobile app while this command is running.");
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status.context("wait for desktop adapter")?;
                ensure!(status.success(), "desktop adapter exited with {status}");
                return Ok(());
            }
            event = events.next_line() => {
                let Some(line) = event.context("read desktop adapter output")? else {
                    let status = timeout(Duration::from_secs(5), child.wait()).await
                        .context("wait for desktop adapter")??;
                    ensure!(status.success(), "desktop adapter exited with {status}");
                    return Ok(());
                };
                if let Ok(event) = serde_json::from_str::<Value>(&line)
                    && is_token_relay_event(&event)
                    && matches!(event_type(&event), "online" | "offline")
                {
                    eprintln!("Vanora Relay is {}.", event_type(&event));
                }
            }
            result = &mut shutdown => {
                result.context("listen for Ctrl-C")?;
                drop(input);
                let status = timeout(Duration::from_secs(5), child.wait()).await
                    .context("wait for desktop adapter shutdown")??;
                ensure!(status.success(), "desktop adapter exited with {status}");
                return Ok(());
            }
        }
    }
}

async fn send(input: &mut tokio::process::ChildStdin, value: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&value).context("encode desktop adapter command")?;
    line.push(b'\n');
    input
        .write_all(&line)
        .await
        .context("send desktop adapter command")
}

fn event_type(event: &Value) -> &str {
    event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn is_token_relay_event(event: &Value) -> bool {
    event.get("mode").and_then(Value::as_str) == Some("relay")
        && event.get("auth").and_then(Value::as_str) == Some("token")
}

async fn next_event(events: &mut Lines<AsyncReader<ChildStdout>>, token: &str) -> Result<Value> {
    let line = events
        .next_line()
        .await
        .context("read desktop adapter output")?
        .context("desktop adapter closed before finishing relay setup")?;
    let event = serde_json::from_str(&line).context("decode desktop adapter event")?;
    let kind = event_type(&event);
    let reason = event.get("error").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "error" | "access.error")
        || (kind == "offline" && is_token_relay_event(&event) && !reason.is_empty())
    {
        let reason = reason.replace(token, "[redacted]");
        bail!("desktop adapter reported {kind} during relay setup: {reason}");
    }
    Ok(event)
}

async fn await_reply(
    events: &mut Lines<AsyncReader<ChildStdout>>,
    request_id: &str,
    token: &str,
) -> Result<Value> {
    loop {
        let event = next_event(events, token).await?;
        if event.get("request_id").and_then(Value::as_str) == Some(request_id) {
            return Ok(event);
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "vanora", hide = true)]
struct RelayRpcArgs {
    #[arg(long)]
    session: PathBuf,
    #[arg(long, value_parser = ["rpc"])]
    mode: String,
    #[arg(long, conflicts_with = "tools")]
    no_tools: bool,
    #[arg(long, value_delimiter = ',', value_parser = clap::builder::PossibleValuesParser::new(RELAY_TOOLS))]
    tools: Vec<String>,
    #[arg(long)]
    no_extensions: bool,
    #[arg(long)]
    no_mcp: bool,
    #[arg(long)]
    no_skills: bool,
    #[arg(long)]
    no_prompt_templates: bool,
    #[arg(long)]
    no_approve: bool,
}

pub(super) enum WorkerProfile {
    Cli(PathBuf),
    Desktop(PathBuf),
}

pub(super) fn worker_profile(argv: &[OsString]) -> Option<WorkerProfile> {
    if !argv.iter().any(|arg| arg == "--no-extensions") {
        return None;
    }
    if let Some(path) = env::var_os(DESKTOP_PROFILE_ENV) {
        return Some(WorkerProfile::Desktop(path.into()));
    }
    env::var_os(WORKER_STATE_ENV).map(|path| WorkerProfile::Cli(path.into()))
}

fn rpc_cli_args(args: &RelayRpcArgs, configured_sandbox_mode: Option<&str>) -> Result<super::Args> {
    let allows_writes = !args.no_tools
        && args
            .tools
            .iter()
            .any(|tool| matches!(tool.as_str(), "edit" | "write" | "bash"));
    let default_sandbox_mode = if allows_writes {
        "workspace-write"
    } else {
        "read-only"
    };
    let sandbox_mode = match configured_sandbox_mode {
        None => default_sandbox_mode,
        Some("read-only") => "read-only",
        Some("workspace-write") => default_sandbox_mode,
        Some(other) => bail!("unsupported relay sandbox mode: {other}"),
    };
    // Always supply --sandbox-mode explicitly so headless relay workers never
    // silently inherit a global full-access preset from ~/.vanora/settings.json.
    Ok(super::Args::try_parse_from([
        "vanora",
        "--mode",
        "rpc",
        "--no-plugins",
        "--no-skills",
        "--no-prompt-templates",
        "--sandbox-mode",
        sandbox_mode,
        "--approval-policy",
        "never",
    ])?)
}

pub(super) async fn run_rpc(
    argv: Vec<OsString>,
    profile: WorkerProfile,
) -> Result<std::process::ExitCode> {
    let args = RelayRpcArgs::try_parse_from(argv)?;
    ensure!(
        args.mode == "rpc"
            && args.no_extensions
            && args.no_mcp
            && args.no_skills
            && args.no_prompt_templates
            && args.no_approve,
        "unexpected desktop adapter RPC options"
    );
    ensure!(
        args.no_tools || !args.tools.is_empty(),
        "desktop adapter must specify its tool allowlist"
    );
    let workspace = env::current_dir()
        .context("read relay workspace")?
        .canonicalize()?;
    let session = WorkerSession::open(profile, &workspace, &args.session)?;
    let configured_sandbox_mode = env::var(WORKER_SANDBOX_MODE_ENV).ok();
    let mut cli = rpc_cli_args(&args, configured_sandbox_mode.as_deref())?;
    if session.store().session_path(session.id()).try_exists()? {
        cli.runtime.session = Some(session.id().to_string());
    }
    cli.runtime.tool_dir = Some(workspace);
    super::run_agent(
        cli,
        session.store().clone(),
        Some((&session, args.tools.into_iter().collect())),
    )
    .await
}

#[derive(Deserialize, Serialize)]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    id: SessionId,
    timestamp: String,
    cwd: PathBuf,
}

/// The adapter reads Pi v3 records for its mobile transcript. Vanora retains
/// native history and atomically projects its active message branch for the adapter.
pub(super) struct RelaySession {
    id: SessionId,
    path: PathBuf,
    store: SessionStore,
    header: SessionHeader,
}

impl RelaySession {
    fn open(state_dir: &Path, workspace: &Path, path: PathBuf) -> Result<Self> {
        let file = fs::File::open(&path).context("open relay conversation file")?;
        let mut input = BufReader::new(file);
        let mut first = String::new();
        input
            .read_line(&mut first)
            .context("read relay conversation header")?;
        let header: SessionHeader =
            serde_json::from_str(&first).context("decode relay conversation header")?;
        ensure!(
            header.kind == "session" && header.version == 3,
            "expected a Pi v3 relay conversation"
        );
        ensure!(
            header.cwd.canonicalize()? == workspace,
            "relay conversation belongs to a different workspace"
        );
        let id = header.id;
        let store = SessionStore::from_data_dir(state_dir.join("native"));
        let existing = store.session_path(id).try_exists()?;
        if existing {
            validate_workspace(&store, id, workspace)?;
        } else {
            let mut remainder = String::new();
            ensure!(
                input.read_line(&mut remainder)? == 0,
                "relay history has no corresponding native Vanora session"
            );
        }
        // Windows can reject replacing the transcript while its read handle is open.
        drop(input);
        let projection = Self {
            id,
            path,
            store,
            header,
        };
        if existing {
            projection.sync()?;
        }
        Ok(projection)
    }

    fn sync(&self) -> Result<()> {
        let snapshot = self.store.load_shared(self.id)?;
        let parent = self
            .path
            .parent()
            .context("relay conversation has no parent directory")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut file, &self.header)?;
        file.write_all(b"\n")?;
        let mut previous = Value::Null;
        for entry in snapshot.active_branch()? {
            if entry.kind != "message" {
                continue;
            }
            let mut message =
                SessionHistoryFormat::PiJsonl.encode_entry(serde_json::to_value(entry)?);
            if message.get("type").and_then(Value::as_str) == Some("message") {
                message["parentId"] = previous;
                previous = message["id"].clone();
                serde_json::to_writer(&mut file, &message)?;
                file.write_all(b"\n")?;
            }
        }
        file.as_file().sync_all()?;
        file.persist(&self.path)
            .context("publish relay conversation snapshot")?;
        Ok(())
    }
}

pub(super) enum WorkerSession {
    Native { id: SessionId, store: SessionStore },
    Projected(RelaySession),
}

impl WorkerSession {
    fn open(profile: WorkerProfile, workspace: &Path, path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("resolve relay conversation file")?;
        let parent = path
            .parent()
            .context("relay conversation has no parent directory")?;
        let state_dir = match profile {
            WorkerProfile::Cli(state_dir) => {
                ensure!(
                    parent == state_dir.join("shared").canonicalize()?,
                    "conversation is outside this relay workspace"
                );
                state_dir
            }
            WorkerProfile::Desktop(state_dir) => {
                // Native sessions use <id>.jsonl. Sidecar-created Pi projections
                // use a timestamp prefix and keep their Rust history in the profile.
                let id = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<SessionId>().ok());
                if let Some(id) = id {
                    let store = SessionStore::from_sessions_dir(parent);
                    ensure!(
                        store.session_path(id) == path,
                        "invalid native session path"
                    );
                    validate_workspace(&store, id, workspace)?;
                    return Ok(Self::Native { id, store });
                }
                state_dir
            }
        };
        Ok(Self::Projected(RelaySession::open(
            &state_dir, workspace, path,
        )?))
    }

    pub(super) fn id(&self) -> SessionId {
        match self {
            Self::Native { id, .. } => *id,
            Self::Projected(session) => session.id,
        }
    }

    fn store(&self) -> &SessionStore {
        match self {
            Self::Native { store, .. } => store,
            Self::Projected(session) => &session.store,
        }
    }

    pub(super) fn sync(&self) -> Result<()> {
        match self {
            Self::Native { .. } => Ok(()),
            Self::Projected(session) => session.sync(),
        }
    }
}

fn validate_workspace(store: &SessionStore, id: SessionId, workspace: &Path) -> Result<()> {
    let snapshot = store.load_shared(id)?;
    let cwd = snapshot
        .metadata
        .cwd()
        .context("relay conversation has no workspace")?;
    ensure!(
        cwd.canonicalize()? == workspace,
        "relay conversation belongs to a different workspace"
    );
    Ok(())
}

pub(super) type SessionOptions<'a> = (&'a WorkerSession, HashSet<String>);

async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sighup = signal(SignalKind::hangup())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = sigterm.recv() => Ok(()),
            _ = sighup.recv() => Ok(()),
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close};
        let mut ctrl_break_sig = ctrl_break()?;
        let mut ctrl_close_sig = ctrl_close()?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = ctrl_break_sig.recv() => Ok(()),
            _ = ctrl_close_sig.recv() => Ok(()),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_url_defaults_to_native_route_and_requires_tls_off_loopback() -> Result<()> {
        assert_eq!(signal_url("wss://relay.example")?.path(), "/v1/signal");
        assert_eq!(signal_url("wss://relay.example/custom")?.path(), "/custom");
        assert!(signal_url("ws://127.0.0.1:8787").is_ok());
        assert!(signal_url("ws://[::1]:8787").is_ok());
        assert!(signal_url("ws://relay.example").is_err());
        assert!(signal_url("wss://relay.example?token=secret").is_err());
        assert!(signal_url("wss://user:secret@relay.example").is_err());
        Ok(())
    }

    #[test]
    fn projects_only_active_messages_and_reopens_native_history() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let cwd = workspace.path().canonicalize()?;
        let dir = profile.path().join("shared");
        fs::create_dir_all(&dir)?;
        let path = dir.join("conversation.jsonl");
        let id = SessionId::new();
        let header = json!({
            "type": "session", "version": 3, "id": id,
            "timestamp": "2026-11-24T12:00:00Z", "cwd": cwd,
        });
        let header_line = format!("{header}\n");
        fs::write(&path, &header_line)?;
        let relay = RelaySession::open(profile.path(), &cwd, path.clone())?;
        let store = &relay.store;
        store.create_with_id(
            id,
            vanora_core::SessionMetadata::new(json!({"cwd":cwd})),
            None,
        )?;
        let first = store.append(id, "message", json!({"type":"user","payload":"first"}))?;
        store.append(
            id,
            "message",
            json!({"type":"user","payload":"other branch"}),
        )?;
        store.fork(id, first.id)?;
        store.append(id, "thinking_level_change", json!({"thinkingLevel":"high"}))?;
        store.append(id, "message", json!({"type":"user","payload":"second"}))?;
        relay.sync()?;

        // Simulate a worker stopping before it publishes the transcript.
        let expected_transcript = fs::read_to_string(&path)?;
        fs::write(&path, &header_line)?;
        let restored = RelaySession::open(profile.path(), &cwd, path.clone())?;
        assert_eq!(restored.store.load(id)?.entries.len(), 4);
        let transcript = fs::read_to_string(&path)?;
        assert_eq!(transcript, expected_transcript);
        let records = transcript
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<serde_json::Result<Vec<_>>>()?;
        assert_eq!(records.len(), 3);
        assert_eq!(records[0], header);
        assert_eq!(records[1]["message"]["content"], "first");
        assert!(records[1]["parentId"].is_null());
        assert_eq!(records[2]["message"]["content"], "second");
        assert_eq!(records[2]["parentId"], records[1]["id"]);
        Ok(())
    }

    #[test]
    fn rpc_worker_explicitly_sets_safe_sandbox_mode() -> Result<()> {
        let base = [
            "vanora",
            "--session",
            "conversation.jsonl",
            "--mode",
            "rpc",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-approve",
        ];

        let no_tools = RelayRpcArgs::try_parse_from(base.into_iter().chain(["--no-tools"]))?;
        let cli = rpc_cli_args(&no_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        assert_eq!(
            cli.runtime.approval_policy,
            Some(vanora_core::permissions::ApprovalPolicy::Never)
        );

        let read_only_tools =
            RelayRpcArgs::try_parse_from(base.into_iter().chain(["--tools", "read,grep,find,ls"]))?;
        let cli = rpc_cli_args(&read_only_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        let cli = rpc_cli_args(&read_only_tools, Some("workspace-write"))?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));

        let write_tools =
            RelayRpcArgs::try_parse_from(base.into_iter().chain(["--tools", "read,edit,bash"]))?;
        let cli = rpc_cli_args(&write_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("workspace-write"));
        let cli = rpc_cli_args(&write_tools, Some("read-only"))?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        assert!(rpc_cli_args(&write_tools, Some("danger-full-access")).is_err());

        let parsed = RelayArgs::try_parse_from([
            "relay",
            "--workspace",
            ".",
            "--sandbox-mode",
            "read-only",
        ])?;
        assert_eq!(parsed.sandbox_mode.as_deref(), Some("read-only"));
        assert!(
            RelayArgs::try_parse_from([
                "relay",
                "--workspace",
                ".",
                "--sandbox-mode",
                "danger-full-access",
            ])
            .is_err()
        );
        Ok(())
    }
}
