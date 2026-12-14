//! Workspace-scoped ACP session construction, history, and configuration.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::runtime::McpServerConfig;
use crate::runtime::{
    AgentSession, InteractionClient, SessionId, SessionSnapshot, SessionStore, ThinkingSelection,
    is_signed_out_model, session_additional_workspace_directories, session_working_directory,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cli::{
    RunConfigMode, RuntimeArgs, build_run_config, refresh_model_catalog_for_run_config,
    restore_session_model_selection, rpc, user_config_dir, workspace_resource_options,
};

const PAGE_SIZE: usize = 50;

#[derive(Debug)]
pub(super) enum OpenError {
    InvalidParams(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for OpenError {}

pub(super) struct SessionFactory {
    runtime: RuntimeArgs,
    store: SessionStore,
}

pub(super) struct SessionPage {
    pub(super) rows: Vec<SessionRow>,
    pub(super) next_cursor: Option<String>,
}

pub(super) struct SessionRow {
    pub(super) id: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) title: Option<String>,
    pub(super) updated_at_ms: u64,
    pub(super) additional_directories: Vec<PathBuf>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct ForwardedMcpServer {
    name: String,
    #[serde(rename = "type")]
    transport: Option<String>,
    command: Option<PathBuf>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<NamedValue>,
    url: Option<String>,
    #[serde(default)]
    headers: Vec<NamedValue>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct NamedValue {
    name: String,
    value: String,
}

pub(super) struct OpenedSession {
    pub(super) agent: AgentSession,
    pub(super) cwd: PathBuf,
    pub(super) additional_directories: Vec<PathBuf>,
}

impl SessionFactory {
    pub(super) fn new(runtime: RuntimeArgs, store: SessionStore) -> Self {
        Self { runtime, store }
    }

    pub(super) async fn open(
        &self,
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        forwarded_servers: Vec<ForwardedMcpServer>,
        id: Option<SessionId>,
        interaction: InteractionClient,
    ) -> Result<OpenedSession> {
        let cwd = canonical_directory(&cwd)?;
        let mut additional_directories = canonical_roots(&cwd, additional_directories)?;
        if let Some(id) = id {
            let snapshot = self.snapshot(id)?;
            if let Some(original) = session_working_directory(&snapshot)
                && canonical_directory(&original)? != cwd
            {
                return Err(OpenError::InvalidParams(
                    "the session belongs to a different working directory".into(),
                )
                .into());
            }
            let recorded = session_additional_workspace_directories(&snapshot)?;
            if additional_directories.is_empty() {
                additional_directories = canonical_roots(&cwd, recorded)?;
            }
        }
        let forwarded = forwarded_config(forwarded_servers)
            .map_err(|error| OpenError::InvalidParams(error.to_string()))?;
        let user_dir = user_config_dir()?;
        let mut args = self.runtime.clone();
        args.tool_dir = Some(cwd.clone());
        if let Some(id) = id {
            args.session = Some(id.to_string());
            restore_session_model_selection(&mut args, &self.store, id)?;
        }
        let options = workspace_resource_options(&args, user_dir.clone());
        let resources = options.load(&cwd).await?;
        let mut config = build_run_config(
            &args,
            &resources.settings,
            &user_dir,
            resources.trusted,
            RunConfigMode::Acp,
        )
        .await?;
        if is_signed_out_model(config.provider.id(), &config.model) {
            return Err(super::ProviderSignInRequired.into());
        }
        resources.configure(&mut config);
        if !additional_directories.is_empty() {
            config.append_system_prompt.push(format!(
                "Additional workspace directories for absolute file-tool paths: {}",
                serde_json::to_string(&additional_directories)?
            ));
        }
        config
            .mcp
            .stage_client_servers(&cwd, forwarded)
            .map_err(|error| OpenError::InvalidParams(error.to_string()))?;
        refresh_model_catalog_for_run_config(&config).await;
        let defaults = resources
            .settings
            .session_defaults_for_model(config.provider.id(), &config.model);
        let mut agent = if let Some(id) = id {
            AgentSession::resume_with_exclusive_writer(config, self.store.clone(), id)?
        } else if args.no_session {
            AgentSession::new(config.with_session_defaults(defaults))?
        } else {
            AgentSession::create(config.with_session_defaults(defaults), self.store.clone())?
        };
        resources.install(&mut agent);
        if let Some(mode) = args.action_review_override() {
            agent.set_action_review_mode(mode);
        }
        agent.hold_session_writer()?;
        agent.set_additional_workspace_directories(additional_directories.clone())?;
        agent.set_workspace_resource_options(options);
        agent.enable_session_search();
        agent.set_interaction_client(interaction);
        Ok(OpenedSession {
            agent,
            cwd,
            additional_directories,
        })
    }

    pub(super) fn list(&self, cwd: Option<&Path>, cursor: Option<&str>) -> Result<SessionPage> {
        if cwd.is_some_and(|path| !path.is_absolute()) {
            return Err(OpenError::InvalidParams("cwd filter must be absolute".into()).into());
        }
        let cwd = cwd.map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
        let cursor = cursor.map(parse_cursor).transpose()?;
        let mut rows = self
            .store
            .list_sessions()?
            .into_iter()
            .filter_map(|summary| {
                let path = PathBuf::from(summary.cwd?);
                if !path.is_absolute() {
                    return None;
                }
                if cwd.as_ref().is_some_and(|cwd| {
                    path != *cwd && path.canonicalize().ok().as_ref() != Some(cwd)
                }) {
                    return None;
                }
                let updated_at_ms = summary.last_message_at_ms.unwrap_or(summary.created_at_ms);
                Some(SessionRow {
                    id: summary.id,
                    cwd: path,
                    title: summary.display_name.or(summary.first_message_preview),
                    updated_at_ms,
                    additional_directories: Vec::new(),
                })
            })
            .collect::<Vec<_>>();
        rows.sort_unstable_by_key(|row| std::cmp::Reverse((row.updated_at_ms, row.id.to_string())));
        let mut page = rows
            .into_iter()
            .filter(|row| {
                cursor.as_ref().is_none_or(|(time, id)| {
                    (row.updated_at_ms, row.id.to_string()) < (*time, id.to_string())
                })
            })
            .take(PAGE_SIZE + 1)
            .collect::<Vec<_>>();
        let next_cursor = if page.len() > PAGE_SIZE {
            page.pop();
            page.last()
                .map(|row| format!("{}:{}", row.updated_at_ms, row.id))
        } else {
            None
        };
        for row in &mut page {
            if let Ok(snapshot) = self.snapshot(row.id) {
                row.additional_directories =
                    session_additional_workspace_directories(&snapshot).unwrap_or_default();
            }
        }
        Ok(SessionPage {
            rows: page,
            next_cursor,
        })
    }

    pub(super) fn snapshot(&self, id: SessionId) -> Result<SessionSnapshot> {
        Ok(self.store.load(id)?)
    }

    pub(super) fn delete(&self, id: SessionId) -> Result<()> {
        match self.store.delete_session(id) {
            Ok(()) | Err(crate::runtime::SessionError::SessionNotFound(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn parse_cursor(value: &str) -> Result<(u64, SessionId)> {
    let parsed = value
        .split_once(':')
        .and_then(|(time, id)| Some((time.parse().ok()?, id.parse().ok()?)));
    parsed
        .ok_or_else(|| OpenError::InvalidParams("invalid session pagination cursor".into()).into())
}

fn canonical_directory(path: &Path) -> Result<PathBuf> {
    let invalid = || OpenError::InvalidParams("cwd must be an existing absolute directory".into());
    if !path.is_absolute() {
        return Err(invalid().into());
    }
    let path = path.canonicalize().map_err(|_| invalid())?;
    if !path.is_dir() {
        return Err(invalid().into());
    }
    Ok(path)
}

pub(super) fn canonical_roots(cwd: &Path, roots: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if roots.len() > 32 {
        return Err(OpenError::InvalidParams(
            "a session supports up to 32 additional directories".into(),
        )
        .into());
    }
    let mut canonical = Vec::new();
    for root in roots {
        let root = canonical_directory(&root)?;
        if root != cwd && !canonical.contains(&root) {
            canonical.push(root);
        }
    }
    Ok(canonical)
}

fn forwarded_config(servers: Vec<ForwardedMcpServer>) -> Result<BTreeMap<String, McpServerConfig>> {
    let mut configured = BTreeMap::new();
    for server in servers {
        ensure!(
            !server.name.trim().is_empty(),
            "MCP server name must not be empty"
        );
        let transport = server.transport.as_deref().unwrap_or("stdio");
        let mut config = McpServerConfig::default();
        match transport {
            "stdio" => {
                let command = server
                    .command
                    .context("stdio MCP server requires a command")?;
                ensure!(
                    command.is_absolute() && server.url.is_none() && server.headers.is_empty(),
                    "invalid stdio MCP server configuration"
                );
                config.command = Some(
                    command
                        .into_os_string()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("MCP command must be valid UTF-8"))?,
                );
                config.args = server.args;
                config.env = unique_fields(server.env)?;
            }
            "http" => {
                ensure!(
                    server.command.is_none() && server.args.is_empty() && server.env.is_empty(),
                    "invalid HTTP MCP server configuration"
                );
                let endpoint = server.url.context("HTTP MCP server requires a URL")?;
                let url = url::Url::parse(&endpoint)
                    .map_err(|_| anyhow::anyhow!("invalid MCP endpoint URL"))?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "invalid MCP endpoint URL"
                );
                config.transport_type = Some("http".into());
                config.url = Some(endpoint);
                config.headers = unique_fields(server.headers)?;
            }
            _ => bail!("unsupported MCP server transport"),
        }
        ensure!(
            configured.insert(server.name, config).is_none(),
            "duplicate MCP server name"
        );
    }
    Ok(configured)
}

fn unique_fields(fields: Vec<NamedValue>) -> Result<BTreeMap<String, String>> {
    let mut configured = BTreeMap::new();
    for field in fields {
        ensure!(
            configured.insert(field.name, field.value).is_none(),
            "duplicate MCP environment variable or header"
        );
    }
    Ok(configured)
}

pub(super) async fn close(mut agent: AgentSession) {
    rpc::settle_outgoing_session(&mut agent).await;
}

pub(super) async fn config(agent: &AgentSession) -> Result<Vec<Value>> {
    let model = agent.model_info()?;
    let current_model =
        model_value(&model).context("active model does not have a provider and ID")?;
    let mut model_choices = agent
        .available_models()
        .await?
        .iter()
        .filter_map(model_choice)
        .collect::<Vec<_>>();
    if !model_choices
        .iter()
        .any(|choice| choice["value"] == current_model)
        && let Some(choice) = model_choice(&model)
    {
        model_choices.insert(0, choice);
    }
    let current_thinking = match agent.thinking_selection() {
        ThinkingSelection::Unspecified => "default".to_owned(),
        ThinkingSelection::Off => "off".to_owned(),
        ThinkingSelection::Persistent => "persistent".to_owned(),
        ThinkingSelection::Level(level) => serde_json::from_value(serde_json::to_value(level)?)?,
    };
    let mut thinking_choices = vec![json!({"value": "default", "name": "Default"})];
    thinking_choices.extend(
        agent
            .available_thinking_levels()?
            .into_iter()
            .map(|level| json!({"value": level, "name": level})),
    );
    if !thinking_choices
        .iter()
        .any(|choice| choice["value"] == current_thinking)
    {
        thinking_choices.push(json!({"value": current_thinking, "name": current_thinking}));
    }
    Ok(vec![
        option("model", "Model", "model", &current_model, model_choices),
        option(
            "thought_level",
            "Thinking",
            "thought_level",
            &current_thinking,
            thinking_choices,
        ),
        option(
            "mode",
            "Mode",
            "mode",
            if agent.plan_state().is_active() {
                "plan"
            } else {
                "code"
            },
            vec![
                json!({"value": "code", "name": "Code"}),
                json!({"value": "plan", "name": "Plan"}),
            ],
        ),
    ])
}

fn model_value(model: &Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        model["provider"].as_str()?,
        model["id"].as_str()?
    ))
}

fn model_choice(model: &Value) -> Option<Value> {
    let value = model_value(model)?;
    let name = model["name"].as_str().unwrap_or(&value);
    let name = match model["label"]
        .as_str()
        .filter(|label| !label.trim().is_empty())
    {
        Some(label) => format!("{name} · {label}"),
        None => name.to_owned(),
    };
    Some(json!({"value": value, "name": name}))
}

fn option(id: &str, name: &str, category: &str, current: &str, choices: Vec<Value>) -> Value {
    json!({"id": id, "name": name, "category": category, "type": "select", "currentValue": current, "options": choices})
}

pub(super) async fn set_config(
    agent: &mut AgentSession,
    id: &str,
    value: Value,
) -> Result<Vec<Value>> {
    let value = value
        .as_str()
        .context("configuration option value must be a string")?;
    match id {
        "model" => {
            let (provider, model) = value.split_once('/').context("invalid model selection")?;
            agent.set_model(provider, model).await?;
        }
        "thought_level" => {
            let selection = match value {
                "default" => ThinkingSelection::Unspecified,
                "off" => ThinkingSelection::Off,
                "persistent" => ThinkingSelection::Persistent,
                level
                    if agent
                        .available_thinking_levels()?
                        .iter()
                        .any(|item| item == level) =>
                {
                    ThinkingSelection::Level(serde_json::from_value(json!(level))?)
                }
                _ => bail!("thinking level is not available for the active model"),
            };
            agent.set_thinking_selection(selection)?;
        }
        "mode" => {
            let action = match value {
                "code" => "off",
                "plan" => "on",
                _ => bail!("unknown session mode"),
            };
            agent.apply_plan_action(&json!({"action": action}))?;
        }
        _ => bail!("unknown session configuration option"),
    }
    config(agent).await
}
