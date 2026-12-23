//! Sessionless JSON and JSONL administrative subcommands for GUI and automation frontends.
//!
//! Exposes:
//! - `vanora auth <list|login|logout>`
//! - `vanora plugin-trust <status|trust|revoke>`
//! - `vanora im-setup <platforms|verify|pair|save|inspect>`

use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::runtime::{
    CancellationToken, LoginAuthType, LoginInteraction, LoginNotice, LoginOptions, LoginOutcome,
    LoginPrompt, all_providers, login_device_id_at, login_provider_name, login_providers,
    match_login_provider, perform_login,
    plugins::{merge_trusted_plugins, project_plugin_trust, remove_trusted_plugins},
    remove_provider_credential,
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, oneshot},
};

use crate::cli::{spawn_stdin_reader, user_config_dir, write_json_line};

// ============================================================================
// `vanora auth <list|login|logout>`
// ============================================================================

#[derive(Debug, Parser)]
#[command(
    name = "vanora auth",
    version,
    about = "List providers or run interactive OAuth / API-key authentication over JSONL"
)]
pub(crate) struct AuthArgs {
    /// Directory for Vanora configuration and credentials. Overrides VANORA_AGENT_DIR and ~/.vanora.
    #[arg(long, global = true, value_name = "DIR")]
    pub agent_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum AuthTypeArg {
    Oauth,
    #[value(name = "api_key", alias = "api-key")]
    ApiKey,
}

impl AuthTypeArg {
    fn into_core(self) -> LoginAuthType {
        match self {
            Self::Oauth => LoginAuthType::OAuth,
            Self::ApiKey => LoginAuthType::ApiKey,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommand {
    /// List all built-in and custom providers with their authentication capabilities and status.
    List,
    /// Authenticate a provider via OAuth or API key over stdio JSONL.
    Login {
        /// Provider ID or unique prefix (e.g. `anthropic`, `openai`, `github-copilot`).
        provider: String,
        /// Authentication method (`oauth` or `api_key`). Prompts when omitted and multiple exist.
        #[arg(long, value_enum)]
        auth_type: Option<AuthTypeArg>,
        /// Do not automatically open the authorization URL in the system browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Remove stored credentials for a provider from auth.json.
    Logout {
        /// Provider ID or unique prefix.
        provider: String,
    },
}

pub(crate) async fn run_auth(args: AuthArgs) -> Result<ExitCode> {
    if args.agent_dir.is_some() {
        crate::runtime::set_agent_dir_override(args.agent_dir.clone());
    }
    let config_dir = user_config_dir()?;
    match args.command {
        AuthCommand::List => run_auth_list(&config_dir),
        AuthCommand::Login {
            provider,
            auth_type,
            no_browser,
        } => run_auth_login(&config_dir, &provider, auth_type, no_browser).await,
        AuthCommand::Logout { provider } => run_auth_logout(&provider).await,
    }
}

fn run_auth_list(config_dir: &Path) -> Result<ExitCode> {
    let login_entries = login_providers(None)?;
    let mut rows = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for spec in all_providers() {
        seen_ids.insert(spec.id.to_owned());
        let oauth_entry = login_entries
            .iter()
            .find(|entry| entry.id == spec.id && entry.auth_type == LoginAuthType::OAuth);
        let api_key_entry = login_entries
            .iter()
            .find(|entry| entry.id == spec.id && entry.auth_type == LoginAuthType::ApiKey);
        let status = oauth_entry
            .and_then(|entry| entry.status.clone())
            .or_else(|| api_key_entry.and_then(|entry| entry.status.clone()));

        let mut item = json!({
            "id": spec.id,
            "name": spec.name,
            "baseUrl": spec.base_url,
            "chatApis": spec.chat_apis.iter().map(|api| api.as_str()).collect::<Vec<_>>(),
            "apiKeyEnv": spec.api_key_env,
            "oauthSupported": oauth_entry.is_some(),
            "apiKeySupported": api_key_entry.is_some(),
            "subscription": oauth_entry.is_some_and(|entry| entry.subscription),
            "loginLabel": oauth_entry.and_then(|entry| entry.login_label.clone()),
            "configured": status.is_some(),
            "custom": false,
        });
        if let Some(status) = status {
            item["authType"] = json!(status.auth_type.as_str());
            item["source"] = json!(status.source);
            item["status"] = json!({
                "auth_type": status.auth_type.as_str(),
                "source": status.source,
            });
        }
        rows.push(item);
    }

    // Include custom providers declared in models.json so Settings sees the complete catalog.
    let models_path = env::var_os("VANORA_MODELS_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir.join("models.json"));
    if let Ok(bytes) = fs::read(&models_path)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
        && let Some(providers) = parsed.get("providers").and_then(Value::as_object)
    {
        for (id, entry) in providers {
            if seen_ids.contains(id) {
                continue;
            }
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id.as_str());
            let base_url = entry.get("baseUrl").and_then(Value::as_str);
            let api = entry.get("api").and_then(Value::as_str);
            let has_api_key = entry
                .get("apiKey")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.trim().is_empty());
            let mut item = json!({
                "id": id,
                "name": name,
                "baseUrl": base_url,
                "chatApis": api.into_iter().collect::<Vec<_>>(),
                "apiKeyEnv": Vec::<&str>::new(),
                "oauthSupported": false,
                "apiKeySupported": true,
                "subscription": false,
                "loginLabel": Value::Null,
                "configured": has_api_key,
                "custom": true,
            });
            if has_api_key {
                item["authType"] = json!("api_key");
                item["source"] = json!("models.json");
                item["status"] = json!({
                    "auth_type": "api_key",
                    "source": "models.json",
                });
            }
            rows.push(item);
        }
    }

    let mut out = io::stdout().lock();
    write_json_line(&mut out, &json!({ "providers": rows }))?;
    Ok(ExitCode::SUCCESS)
}

fn resolve_provider_id(raw: &str) -> std::result::Result<&'static str, String> {
    let matches = match_login_provider(raw);
    match matches.as_slice() {
        [single] => Ok(*single),
        [] => Err(format!("Unknown provider {raw:?}.")),
        many => Err(format!(
            "Ambiguous provider {raw:?}; matches: {}.",
            many.join(", ")
        )),
    }
}

async fn run_auth_logout(raw_provider: &str) -> Result<ExitCode> {
    let mut out = io::stdout().lock();
    let provider_id = match resolve_provider_id(raw_provider) {
        Ok(id) => id,
        Err(message) => {
            write_json_line(
                &mut out,
                &json!({
                    "type": "failed",
                    "message": message,
                    "error": message,
                }),
            )?;
            return Ok(ExitCode::FAILURE);
        }
    };
    let removed = remove_provider_credential(provider_id).await?;
    write_json_line(
        &mut out,
        &json!({
            "type": "logged_out",
            "provider": provider_id,
            "removed": removed,
        }),
    )?;
    Ok(ExitCode::SUCCESS)
}

enum LoginWireEvent {
    Prompt(LoginPrompt, oneshot::Sender<String>),
    Notice(LoginNotice),
}

#[derive(Debug, Deserialize)]
struct StdinAnswerLine {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    answer: Option<String>,
}

struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn cancel(&mut self) {
        self.armed = false;
        self.token.cancel();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

fn write_stdout_event(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    write_json_line(&mut out, value)
}

fn format_prompt_record(id: u64, prompt: &LoginPrompt) -> Value {
    match prompt {
        LoginPrompt::Secret {
            message,
            placeholder,
        } => json!({
            "type": "prompt",
            "id": id,
            "kind": "secret",
            "message": message,
            "placeholder": placeholder,
            "secret": true,
            "allowEmpty": false,
            "prompt": prompt,
        }),
        LoginPrompt::Text {
            message,
            placeholder,
        } => json!({
            "type": "prompt",
            "id": id,
            "kind": "text",
            "message": message,
            "placeholder": placeholder,
            "secret": false,
            "allowEmpty": false,
            "prompt": prompt,
        }),
        LoginPrompt::Select { message, options } => json!({
            "type": "prompt",
            "id": id,
            "kind": "select",
            "message": message,
            "secret": false,
            "allowEmpty": false,
            "options": options.iter().map(|opt| json!({
                "id": opt.id,
                "value": opt.id,
                "label": opt.label,
                "description": opt.description,
            })).collect::<Vec<_>>(),
            "prompt": prompt,
        }),
        LoginPrompt::ManualCode {
            message,
            placeholder,
        } => json!({
            "type": "prompt",
            "id": id,
            "kind": "manual_code",
            "message": message,
            "placeholder": placeholder,
            "secret": true,
            "allowEmpty": false,
            "prompt": prompt,
        }),
    }
}

fn format_notice_record(notice: &LoginNotice) -> Value {
    match notice {
        LoginNotice::Info { message, links } => json!({
            "type": "notice",
            "kind": "info",
            "message": message,
            "links": links,
            "notice": notice,
        }),
        LoginNotice::AuthUrl { url, instructions } => {
            let text = instructions.clone().unwrap_or_else(|| {
                "Open the authorization URL in your browser to continue sign-in.".to_owned()
            });
            json!({
                "type": "notice",
                "kind": "auth_url",
                "message": text,
                "url": url,
                "instructions": instructions,
                "notice": notice,
            })
        }
        LoginNotice::DeviceCode {
            user_code,
            verification_uri,
            expires_in_seconds,
        } => json!({
            "type": "notice",
            "kind": "device_code",
            "message": format!("Open {verification_uri} and enter code {user_code}"),
            "url": verification_uri,
            "verificationUri": verification_uri,
            "code": user_code,
            "userCode": user_code,
            "expiresInSeconds": expires_in_seconds,
            "notice": notice,
        }),
        LoginNotice::Progress(message) => json!({
            "type": "notice",
            "kind": "progress",
            "message": message,
            "notice": notice,
        }),
        LoginNotice::ClearPrompt => json!({
            "type": "notice",
            "kind": "clear_prompt",
            "message": "",
            "clearPrompt": true,
            "notice": notice,
        }),
    }
}

async fn run_auth_login(
    config_dir: &Path,
    raw_provider: &str,
    auth_type_arg: Option<AuthTypeArg>,
    no_browser: bool,
) -> Result<ExitCode> {
    let provider_id = match resolve_provider_id(raw_provider) {
        Ok(id) => id,
        Err(message) => {
            write_stdout_event(&json!({
                "type": "failed",
                "message": message,
                "error": message,
            }))?;
            return Ok(ExitCode::FAILURE);
        }
    };
    if login_provider_name(provider_id).is_none() {
        let message = format!("Unknown login provider {provider_id:?}.");
        write_stdout_event(&json!({
            "type": "failed",
            "message": message,
            "error": message,
        }))?;
        return Ok(ExitCode::FAILURE);
    }

    let choices = login_providers(None)?
        .into_iter()
        .filter(|entry| entry.id == provider_id)
        .collect::<Vec<_>>();
    if choices.is_empty() {
        let message = format!("Provider {provider_id:?} does not support interactive login.");
        write_stdout_event(&json!({
            "type": "failed",
            "message": message,
            "error": message,
        }))?;
        return Ok(ExitCode::FAILURE);
    }

    let resolved_auth_type = if let Some(explicit) = auth_type_arg {
        let desired = explicit.into_core();
        if !choices.iter().any(|entry| entry.auth_type == desired) {
            let message = format!(
                "Provider {provider_id:?} does not support {} sign-in.",
                desired.as_str()
            );
            write_stdout_event(&json!({
                "type": "failed",
                "message": message,
                "error": message,
            }))?;
            return Ok(ExitCode::FAILURE);
        }
        Some(desired)
    } else if choices.len() == 1 {
        Some(choices[0].auth_type)
    } else {
        None
    };

    let cancel = CancellationToken::new();
    let mut cancel_guard = CancelOnDrop::new(cancel.clone());
    let (events_tx, mut events_rx) = mpsc::channel::<LoginWireEvent>(32);
    let prompt_tx = events_tx.clone();
    let interaction = LoginInteraction::new(
        cancel,
        move |prompt| {
            let tx = prompt_tx.clone();
            async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                tx.send(LoginWireEvent::Prompt(prompt, reply_tx)).await?;
                Ok(reply_rx.await?)
            }
        },
        move |notice| {
            let _ = events_tx.try_send(LoginWireEvent::Notice(notice));
        },
    );

    let settings_path = config_dir.join("settings.json");
    let auth_path = config_dir.join("auth.json");
    let open_browser = !no_browser;

    let flow = async {
        let selected_auth_type = match resolved_auth_type {
            Some(kind) => kind,
            None => {
                let options = choices
                    .iter()
                    .map(|choice| {
                        let label =
                            choice
                                .login_label
                                .as_deref()
                                .unwrap_or(match choice.auth_type {
                                    LoginAuthType::OAuth => "Sign in with OAuth",
                                    LoginAuthType::ApiKey => "Enter API key",
                                });
                        (choice.auth_type.as_str(), label)
                    })
                    .collect::<Vec<_>>();
                let picked = interaction
                    .prompt(LoginPrompt::select("Choose a sign-in method", &options))
                    .await?;
                match picked.trim() {
                    "oauth" => LoginAuthType::OAuth,
                    "api_key" | "api-key" => LoginAuthType::ApiKey,
                    other => bail!("unsupported authentication method {other:?}"),
                }
            }
        };

        let options = LoginOptions {
            device_id: (provider_id == "openai" && selected_auth_type == LoginAuthType::OAuth)
                .then(|| login_device_id_at(&settings_path))
                .transpose()?,
            radius_gateway: None,
            open_browser,
            callback_host: Some("127.0.0.1".to_owned()),
            auth_path: Some(auth_path),
        };
        perform_login(provider_id, selected_auth_type, &interaction, &options).await
    };
    tokio::pin!(flow);

    let mut stdin_lines = BufReader::new(spawn_stdin_reader()).lines();
    let mut stdin_open = true;
    let mut next_id = 1u64;
    let mut pending: Option<(u64, bool, oneshot::Sender<String>)> = None;

    let outcome: Result<LoginOutcome> = loop {
        tokio::select! {
            biased;
            result = &mut flow => {
                cancel_guard.disarm();
                drop(pending.take());
                while let Ok(trailing) = events_rx.try_recv() {
                    if let LoginWireEvent::Notice(notice) = trailing {
                        write_stdout_event(&format_notice_record(&notice))?;
                    }
                }
                break result;
            }
            Some(wire_event) = events_rx.recv() => {
                match wire_event {
                    LoginWireEvent::Prompt(prompt, reply) => {
                        let id = next_id;
                        next_id += 1;
                        let is_manual_code = matches!(prompt, LoginPrompt::ManualCode { .. });
                        let record = format_prompt_record(id, &prompt);
                        write_stdout_event(&record)?;
                        if !stdin_open && !(is_manual_code && open_browser) {
                            drop(reply);
                        } else {
                            pending = Some((id, is_manual_code, reply));
                        }
                    }
                    LoginWireEvent::Notice(notice) => {
                        if matches!(notice, LoginNotice::ClearPrompt) {
                            pending = None;
                        }
                        write_stdout_event(&format_notice_record(&notice))?;
                    }
                }
            }
            line_result = stdin_lines.next_line(), if stdin_open => {
                match line_result {
                    Ok(Some(raw_line)) => {
                        let trimmed = raw_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let parsed = match serde_json::from_str::<StdinAnswerLine>(trimmed) {
                            Ok(parsed) => parsed,
                            Err(_) => StdinAnswerLine {
                                kind: Some("answer".to_owned()),
                                id: None,
                                value: Some(trimmed.to_owned()),
                                answer: None,
                            },
                        };
                        if parsed.kind.as_deref() == Some("cancel") {
                            cancel_guard.cancel();
                            break Err(anyhow::anyhow!("Login cancelled"));
                        }
                        let value = parsed.value.or(parsed.answer).unwrap_or_default();
                        let matches_pending = pending.as_ref().is_some_and(|(prompt_id, _, _)| {
                            parsed.id.is_none_or(|id| id == *prompt_id)
                        });
                        if matches_pending
                            && let Some((_, _, sender)) = pending.take()
                        {
                            let _ = sender.send(value);
                        }
                    }
                    Ok(None) => {
                        stdin_open = false;
                        // Drop non-callback prompts immediately on stdin EOF so callers do not hang.
                        if pending
                            .as_ref()
                            .is_some_and(|(_, is_manual_code, _)| !(*is_manual_code && open_browser))
                        {
                            pending.take();
                        }
                    }
                    Err(error) => {
                        cancel_guard.cancel();
                        break Err(error).context("read authentication answer from stdin");
                    }
                }
            }
        }
    };

    match outcome {
        Ok(completed) => {
            write_stdout_event(&json!({
                "type": "logged_in",
                "provider": completed.provider_id,
                "providerName": completed.provider_name,
                "authType": completed.auth_type.as_str(),
                "outcome": completed,
            }))?;
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => {
            let message = format!("{error:#}");
            write_stdout_event(&json!({
                "type": "failed",
                "message": message,
                "error": message,
            }))?;
            Ok(ExitCode::FAILURE)
        }
    }
}

// ============================================================================
// `vanora plugin-trust <status|trust|revoke>`
// ============================================================================

#[derive(Debug, Parser)]
#[command(
    name = "vanora plugin-trust",
    version,
    about = "Inspect and update SHA-256 package trust for project plugins"
)]
pub(crate) struct PluginTrustArgs {
    /// Directory for Vanora configuration and settings.json. Overrides VANORA_AGENT_DIR.
    #[arg(long, global = true, value_name = "DIR")]
    pub agent_dir: Option<PathBuf>,

    #[arg(value_enum)]
    pub action: PluginTrustAction,

    /// Workspace directory containing `.vanora/plugins`.
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,

    /// Optional positional workspace path when `--workspace` is omitted.
    #[arg(value_name = "PATH")]
    pub workspace_pos: Option<PathBuf>,

    /// Restrict `trust` or `revoke` to a single project plugin name.
    #[arg(long, value_name = "NAME")]
    pub plugin: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum PluginTrustAction {
    Status,
    Trust,
    Revoke,
}

pub(crate) fn run_plugin_trust(args: PluginTrustArgs) -> Result<ExitCode> {
    if args.agent_dir.is_some() {
        crate::runtime::set_agent_dir_override(args.agent_dir.clone());
    }
    let config_dir = user_config_dir()?;
    let settings_path = config_dir.join("settings.json");
    let raw_workspace = args
        .workspace
        .or(args.workspace_pos)
        .unwrap_or_else(|| PathBuf::from("."));
    let workspace = crate::runtime::workspace_trust::resolve_workspace(&raw_workspace)
        .unwrap_or_else(|_| raw_workspace.clone());

    let initial = project_plugin_trust(&workspace, &settings_path)?;
    match args.action {
        PluginTrustAction::Status => {}
        PluginTrustAction::Trust => {
            let targets = if let Some(target_name) = args
                .plugin
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let filtered = initial
                    .plugins
                    .iter()
                    .filter(|(name, _)| name == target_name)
                    .cloned()
                    .collect::<Vec<_>>();
                if filtered.is_empty() {
                    bail!(
                        "project plugin {target_name:?} was not found in {}",
                        workspace.display()
                    );
                }
                filtered
            } else {
                initial.plugins.clone()
            };
            if !targets.is_empty() {
                merge_trusted_plugins(&settings_path, &targets)?;
            }
        }
        PluginTrustAction::Revoke => {
            let names = if let Some(target_name) = args
                .plugin
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                vec![target_name.to_owned()]
            } else {
                initial
                    .plugins
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>()
            };
            if !names.is_empty() {
                remove_trusted_plugins(&settings_path, &names)?;
            }
        }
    }

    let updated = project_plugin_trust(&workspace, &settings_path)?;
    let plugins = updated
        .plugins
        .iter()
        .map(|(name, hash)| {
            let trusted = updated.trusted.get(name) == Some(hash);
            json!({
                "name": name,
                "hash": hash,
                "trusted": trusted,
            })
        })
        .collect::<Vec<_>>();

    let mut out = io::stdout().lock();
    write_json_line(
        &mut out,
        &json!({
            "workspace": updated.workspace,
            "plugins": plugins,
            "trusted": updated.trusted,
        }),
    )?;
    Ok(ExitCode::SUCCESS)
}

// ============================================================================
// `vanora im-setup <platforms|verify|pair|save|inspect>`
// ============================================================================

#[derive(Debug, Parser)]
#[command(
    name = "vanora im-setup",
    version,
    about = "Non-interactive JSON/JSONL helpers for the IM bridge setup wizard"
)]
pub(crate) struct ImSetupArgs {
    #[command(subcommand)]
    pub command: ImSetupCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ImSetupCommand {
    /// Emit the supported IM platform catalog and credential field schemas as JSON.
    Platforms,
    /// Inspect an existing im.json configuration file and report channels/owners as JSON.
    Inspect {
        #[arg(long, value_name = "FILE", default_value = "~/.vanora/im.json")]
        config: PathBuf,
    },
    /// Validate and verify platform credentials passed as JSON on stdin.
    Verify {
        /// Platform key (`telegram`, `discord`, `feishu`, `lark`, `wecom`).
        #[arg(long)]
        platform: Option<String>,
        /// Positional platform key when `--platform` is omitted.
        #[arg(value_name = "PLATFORM")]
        platform_pos: Option<String>,
    },
    /// Run a live adapter pairing probe and stream JSONL events (`code`, `log`, `paired`, `error`).
    Pair {
        /// Platform key (`telegram`, `discord`, `feishu`, `lark`, `wecom`).
        #[arg(long)]
        platform: Option<String>,
        /// Positional platform key when `--platform` is omitted.
        #[arg(value_name = "PLATFORM")]
        platform_pos: Option<String>,
    },
    /// Merge a verified setup plan read from stdin into `im.json` with permissions and backup.
    Save {
        /// Platform key (`telegram`, `discord`, `feishu`, `lark`, `wecom`).
        #[arg(long)]
        platform: Option<String>,
        #[arg(long, value_name = "FILE", default_value = "~/.vanora/im.json")]
        config: PathBuf,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImSetupStdinPayload {
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    values: Option<BTreeMap<String, String>>,
    #[serde(default)]
    learned: BTreeMap<String, String>,
    #[serde(default)]
    owners: Vec<String>,
    #[serde(default)]
    storage: Option<String>,
    #[serde(default)]
    telegram_username: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl ImSetupStdinPayload {
    fn into_values(self) -> (BTreeMap<String, String>, Option<String>) {
        let telegram_username = self.telegram_username;
        if let Some(values) = self.values {
            return (values, telegram_username);
        }
        let mut flat = BTreeMap::new();
        for (key, value) in self.extra {
            if let Some(text) = value.as_str() {
                flat.insert(key, text.to_owned());
            }
        }
        (flat, telegram_username)
    }
}

async fn read_stdin_payload() -> Result<ImSetupStdinPayload> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .context("read JSON input from stdin")?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return serde_json::from_str(trimmed).context("parse JSON payload from stdin");
    }
    Ok(ImSetupStdinPayload::default())
}

fn field_kind_str(kind: crate::im::setup::FieldKind) -> &'static str {
    match kind {
        crate::im::setup::FieldKind::Secret => "secret",
        crate::im::setup::FieldKind::Text => "text",
        crate::im::setup::FieldKind::Integer => "integer",
        crate::im::setup::FieldKind::ListenAddress => "listen_address",
    }
}

pub(crate) async fn run_im_setup(args: ImSetupArgs) -> Result<ExitCode> {
    match args.command {
        ImSetupCommand::Platforms => {
            let platforms = crate::im::setup::PLATFORMS
                .iter()
                .map(|platform| {
                    let fields = platform
                        .fields
                        .iter()
                        .map(|field| {
                            json!({
                                "key": field.env,
                                "env": field.env,
                                "label": field.label,
                                "help": field.help,
                                "kind": field_kind_str(field.kind),
                                "secret": field.kind == crate::im::setup::FieldKind::Secret,
                                "required": field.required,
                                "defaultValue": field.default,
                            })
                        })
                        .collect::<Vec<_>>();
                    let presets = platform
                        .presets
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect::<BTreeMap<_, _>>();
                    let mut entry = json!({
                        "id": platform.key,
                        "key": platform.key,
                        "adapter": platform.adapter,
                        "name": platform.name,
                        "summary": platform.summary,
                        "steps": platform.steps,
                        "fields": fields,
                        "presets": presets,
                        "learned": platform.learned,
                        "instanceEnv": platform.instance_env,
                        "senderIdHelp": platform.sender_id_help,
                    });
                    if let Some(callback) = &platform.callback {
                        entry["callbackPath"] = json!(callback.path);
                        entry["listenEnv"] = json!(callback.listen_env);
                    }
                    entry
                })
                .collect::<Vec<_>>();
            write_stdout_event(&json!({ "platforms": platforms }))?;
            Ok(ExitCode::SUCCESS)
        }
        ImSetupCommand::Inspect { config } => {
            let existing = crate::im::setup::inspect(&config);
            let channels = existing
                .channels
                .iter()
                .map(|ch| {
                    json!({
                        "name": ch.name,
                        "adapter": ch.adapter,
                        "enabled": ch.enabled,
                    })
                })
                .collect::<Vec<_>>();
            write_stdout_event(&json!({
                "path": existing.path,
                "exists": existing.exists,
                "owners": existing.owners,
                "channels": channels,
                "problem": existing.problem,
            }))?;
            Ok(ExitCode::SUCCESS)
        }
        ImSetupCommand::Verify {
            platform,
            platform_pos,
        } => {
            let payload = read_stdin_payload().await?;
            let key = platform
                .or(platform_pos)
                .or_else(|| payload.platform.clone())
                .unwrap_or_default();
            let Some(spec) = crate::im::setup::platform(&key) else {
                write_stdout_event(&json!({
                    "ok": false,
                    "error": format!("Unsupported IM platform {key:?}."),
                }))?;
                return Ok(ExitCode::SUCCESS);
            };
            let (values, _) = payload.into_values();
            if let Err((focus, message)) = crate::im::setup::check_values(spec, &values) {
                write_stdout_event(&json!({
                    "ok": false,
                    "focus": focus,
                    "error": message,
                }))?;
                return Ok(ExitCode::SUCCESS);
            }
            match crate::im::setup::verify(spec, &values).await {
                Ok(verified) => {
                    write_stdout_event(&json!({
                        "ok": true,
                        "botName": verified.identity,
                        "identity": verified.identity,
                        "summary": format!("Verified {}", verified.identity),
                        "notes": verified.notes,
                        "telegramUsername": verified.telegram_username,
                        "discordInvite": verified.discord_invite,
                        "learned": verified.learned,
                    }))?;
                }
                Err(error) => {
                    write_stdout_event(&json!({
                        "ok": false,
                        "error": error,
                    }))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        ImSetupCommand::Pair {
            platform,
            platform_pos,
        } => {
            let payload = read_stdin_payload().await?;
            let key = platform
                .or(platform_pos)
                .or_else(|| payload.platform.clone())
                .unwrap_or_default();
            let Some(spec) = crate::im::setup::platform(&key) else {
                write_stdout_event(&json!({
                    "type": "error",
                    "error": format!("Unsupported IM platform {key:?}."),
                }))?;
                return Ok(ExitCode::FAILURE);
            };
            let (mut values, mut telegram_username) = payload.into_values();
            for (preset_key, preset_val) in spec.presets {
                values
                    .entry((*preset_key).to_owned())
                    .or_insert_with(|| (*preset_val).to_owned());
            }
            if let Err((_, message)) = crate::im::setup::check_values(spec, &values) {
                write_stdout_event(&json!({
                    "type": "error",
                    "error": message,
                }))?;
                return Ok(ExitCode::FAILURE);
            }
            if spec.adapter == "telegram"
                && telegram_username.is_none()
                && let Ok(verified) = crate::im::setup::verify(spec, &values).await
            {
                telegram_username = verified.telegram_username;
                for (k, v) in verified.learned {
                    values.entry(k).or_insert(v);
                }
            }

            let code = crate::im::setup::pairing_code();
            let link = telegram_username
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .map(|u| crate::im::setup::telegram_start_url(u, &code));
            write_stdout_event(&json!({
                "type": "code",
                "code": code,
                "link": link,
            }))?;

            let mut probe =
                match crate::im::setup::Probe::adapter_for_pairing(spec.adapter, values, &code) {
                    Ok(probe) => probe,
                    Err(error) => {
                        write_stdout_event(&json!({
                            "type": "error",
                            "error": format!("{error:#}"),
                        }))?;
                        return Ok(ExitCode::FAILURE);
                    }
                };

            let mut active_instance = spec.default_instance().to_owned();
            let mut paired = false;

            loop {
                tokio::select! {
                    biased;
                    _ = tokio::signal::ctrl_c() => {
                        drop(probe);
                        return Ok(ExitCode::FAILURE);
                    }
                    event = probe.next() => {
                        let Some(event) = event else {
                            break;
                        };
                        match event {
                            crate::im::setup::ProbeEvent::Ready { instance, account } => {
                                active_instance = instance.clone();
                                let line = match account {
                                    Some(acc) => format!("Adapter {instance} ({acc}) ready; waiting for direct message..."),
                                    None => format!("Adapter {instance} ready; waiting for direct message..."),
                                };
                                write_stdout_event(&json!({
                                    "type": "log",
                                    "line": line,
                                }))?;
                            }
                            crate::im::setup::ProbeEvent::Log(line) => {
                                write_stdout_event(&json!({
                                    "type": "log",
                                    "line": line,
                                }))?;
                            }
                            crate::im::setup::ProbeEvent::Notice(notice) => {
                                write_stdout_event(&json!({
                                    "type": "log",
                                    "line": notice.message,
                                }))?;
                            }
                            crate::im::setup::ProbeEvent::Message(message) => {
                                let owner = crate::im::setup::owner_entry(&active_instance, &message.sender.id);
                                probe.post(message.chat.clone(), "Paired with Vanora.");
                                write_stdout_event(&json!({
                                    "type": "paired",
                                    "owner": owner,
                                    "senderId": message.sender.id,
                                    "instance": active_instance,
                                    "displayName": message.sender.name,
                                }))?;
                                paired = true;
                            }
                            crate::im::setup::ProbeEvent::Stopped(reason) => {
                                if !paired
                                    && let Some(error) = reason
                                {
                                    write_stdout_event(&json!({
                                        "type": "error",
                                        "error": error,
                                    }))?;
                                    return Ok(ExitCode::FAILURE);
                                }
                                break;
                            }
                        }
                    }
                }
            }

            Ok(if paired {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        ImSetupCommand::Save { platform, config } => {
            let payload = read_stdin_payload().await?;
            let key = platform.or(payload.platform.clone()).unwrap_or_default();
            let Some(spec) = crate::im::setup::platform(&key) else {
                bail!("Unsupported IM platform {key:?}");
            };
            let storage = match payload.storage.as_deref() {
                Some("environment" | "env") => crate::im::setup::SecretStorage::Environment,
                _ => crate::im::setup::SecretStorage::ConfigFile,
            };
            let learned = payload.learned.clone();
            let owners = payload.owners.clone();
            let (values, _) = payload.into_values();
            let plan = crate::im::setup::SetupPlan {
                platform: spec,
                values,
                learned,
                owners,
                storage,
            };
            let saved = crate::im::setup::save(&config, &plan)?;
            write_stdout_event(&json!({
                "ok": true,
                "path": saved.path,
                "created": saved.created,
                "backup": saved.backup,
                "replacedChannel": saved.replaced_channel,
                "addedOwners": saved.added_owners,
                "serveCommand": crate::im::setup::serve_command(&saved.path),
            }))?;
            Ok(ExitCode::SUCCESS)
        }
    }
}
