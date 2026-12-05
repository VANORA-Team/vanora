//! Restricted JSONL session workers and transcript projection for Desktop.

use std::{
    collections::HashSet,
    env,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vanora_core::{SessionId, SessionStore, session_rpc::SessionHistoryFormat};

const DESKTOP_PROFILE_ENV: &str = "VANORA_RELAY_DESKTOP_PROFILE";
const WORKER_SANDBOX_MODE_ENV: &str = "VANORA_RELAY_WORKER_SANDBOX_MODE";
const DESKTOP_TOOLS: [&str; 7] = ["read", "grep", "find", "ls", "edit", "write", "bash"];

#[derive(Debug, Parser)]
#[command(name = "vanora", hide = true)]
struct DesktopRpcArgs {
    #[arg(long)]
    session: PathBuf,
    #[arg(long, value_parser = ["rpc"])]
    mode: String,
    #[arg(long, conflicts_with = "tools")]
    no_tools: bool,
    #[arg(long, value_delimiter = ',', value_parser = clap::builder::PossibleValuesParser::new(DESKTOP_TOOLS))]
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

/// Desktop sets its profile when invoking the restricted session worker.
pub(super) fn worker_profile(argv: &[OsString]) -> Option<PathBuf> {
    if !argv.iter().any(|arg| arg == "--no-extensions") {
        return None;
    }
    env::var_os(DESKTOP_PROFILE_ENV).map(PathBuf::from)
}

fn rpc_cli_args(
    args: &DesktopRpcArgs,
    configured_sandbox_mode: Option<&str>,
) -> Result<super::Args> {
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
        Some(other) => bail!("unsupported Desktop worker sandbox mode: {other}"),
    };
    // Always supply --sandbox-mode explicitly so headless Desktop workers never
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
    profile: PathBuf,
) -> Result<std::process::ExitCode> {
    let args = DesktopRpcArgs::try_parse_from(argv)?;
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
        .context("read Desktop worker workspace")?
        .canonicalize()?;
    let session = WorkerSession::open(&profile, &workspace, &args.session)?;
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

/// The adapter reads Pi v3 transcript records. Vanora retains native history
/// and atomically projects its active message branch for the adapter.
pub(super) struct ProjectedSession {
    id: SessionId,
    path: PathBuf,
    store: SessionStore,
    header: SessionHeader,
}

impl ProjectedSession {
    fn open(state_dir: &Path, workspace: &Path, path: PathBuf) -> Result<Self> {
        let file = fs::File::open(&path).context("open Desktop conversation file")?;
        let mut input = BufReader::new(file);
        let mut first = String::new();
        input
            .read_line(&mut first)
            .context("read Desktop conversation header")?;
        let header: SessionHeader =
            serde_json::from_str(&first).context("decode Desktop conversation header")?;
        ensure!(
            header.kind == "session" && header.version == 3,
            "expected a Pi v3 Desktop conversation"
        );
        ensure!(
            header.cwd.canonicalize()? == workspace,
            "Desktop conversation belongs to a different workspace"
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
                "Desktop transcript has no corresponding native Vanora session"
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
            .context("Desktop conversation has no parent directory")?;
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
            .context("publish Desktop conversation snapshot")?;
        Ok(())
    }
}

pub(super) enum WorkerSession {
    Native { id: SessionId, store: SessionStore },
    Projected(ProjectedSession),
}

impl WorkerSession {
    fn open(profile: &Path, workspace: &Path, path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("resolve Desktop conversation file")?;
        let parent = path
            .parent()
            .context("Desktop conversation has no parent directory")?;
        // Desktop's native sessions use <id>.jsonl. Pi transcripts created by
        // the adapter keep their native history in the Desktop profile.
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
        Ok(Self::Projected(ProjectedSession::open(
            profile, workspace, path,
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
        .context("Desktop conversation has no workspace")?;
    ensure!(
        cwd.canonicalize()? == workspace,
        "Desktop conversation belongs to a different workspace"
    );
    Ok(())
}

pub(super) type SessionOptions<'a> = (&'a WorkerSession, HashSet<String>);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let projection = ProjectedSession::open(profile.path(), &cwd, path.clone())?;
        let store = &projection.store;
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
        projection.sync()?;

        // Simulate a worker stopping before it publishes the transcript.
        let expected_transcript = fs::read_to_string(&path)?;
        fs::write(&path, &header_line)?;
        let restored = ProjectedSession::open(profile.path(), &cwd, path.clone())?;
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

        let no_tools = DesktopRpcArgs::try_parse_from(base.into_iter().chain(["--no-tools"]))?;
        let cli = rpc_cli_args(&no_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        assert_eq!(
            cli.runtime.approval_policy,
            Some(vanora_core::permissions::ApprovalPolicy::Never)
        );

        let read_only_tools = DesktopRpcArgs::try_parse_from(
            base.into_iter().chain(["--tools", "read,grep,find,ls"]),
        )?;
        let cli = rpc_cli_args(&read_only_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        let cli = rpc_cli_args(&read_only_tools, Some("workspace-write"))?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));

        let write_tools =
            DesktopRpcArgs::try_parse_from(base.into_iter().chain(["--tools", "read,edit,bash"]))?;
        let cli = rpc_cli_args(&write_tools, None)?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("workspace-write"));
        let cli = rpc_cli_args(&write_tools, Some("read-only"))?;
        assert_eq!(cli.runtime.sandbox_mode.as_deref(), Some("read-only"));
        assert!(rpc_cli_args(&write_tools, Some("danger-full-access")).is_err());

        Ok(())
    }
}
