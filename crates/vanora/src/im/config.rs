//! Configuration for the chat IM bridge.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use url::Url;

const DEFAULT_CONFIG_PATH: &str = "~/.vanora/im.json";
const DEFAULT_STATE_PATH: &str = "~/.vanora/im/state.sqlite";
const USER_PLUGIN_DIR: &str = "~/.vanora/im/plugins";

/// Top-level bridge configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImConfig {
    /// The Vanora server the bridge drives. Required for `vanora im`;
    /// `vanora serve --im` connects the bridge to its own server, and then
    /// only `server.url` is read, when present.
    #[serde(default)]
    pub server: Option<ServerConfig>,
    /// `instance:sender_id` entries allowed to control agent sessions.
    pub owners: Vec<String>,
    #[serde(default = "default_state_path")]
    pub state: PathBuf,
    #[serde(default = "default_locale")]
    pub locale: String,
    /// Days a downloaded attachment stays in the spool directory. `0` keeps
    /// attachments forever.
    #[serde(default = "default_spool_retention_days")]
    pub spool_retention_days: u64,
    pub channels: Vec<ChannelConfig>,
    /// Multi-user group chats where listed (or any, when opted in) members
    /// collaborate in a shared session using per-member `message` or `view`
    /// grants.
    #[serde(default)]
    pub groups: Vec<GroupConfig>,
}

/// Permission assigned to non-owner members of a configured IM group.
///
/// Deliberately excludes `full` and `owner`: IM group configuration can never
/// grant host-control privileges to non-owner members.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupMemberRole {
    #[default]
    Message,
    View,
}

/// One allowlisted member inside a multi-user IM group chat.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupMemberConfig {
    pub sender_id: String,
    pub name: String,
    #[serde(default)]
    pub role: Option<GroupMemberRole>,
}

/// Multi-user collaboration policy for one group chat (or topic thread).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupConfig {
    /// Channel instance name matching a configured entry in `channels`.
    pub channel: String,
    /// Platform chat ID of the group.
    pub chat_id: String,
    /// Optional thread/topic ID scoping this policy to one thread inside `chat_id`.
    #[serde(default)]
    pub thread_id: Option<String>,
    /// Explicitly allowlisted members and their server-bound participant names.
    #[serde(default)]
    pub members: Vec<GroupMemberConfig>,
    /// When `true`, any non-bot user in this group may participate with
    /// `default_member_role` (defaults to `false`).
    #[serde(default)]
    pub allow_any_member: bool,
    /// Role used for unlisted members (when `allow_any_member` is `true`) and
    /// listed members whose `role` is omitted. Defaults to `message`.
    #[serde(default)]
    pub default_member_role: GroupMemberRole,
    /// Optional Host Owner DM chat ID on the same channel where `Permission`
    /// and `PlanApproval` button cards are routed privately.
    #[serde(default)]
    pub owner_dm_chat_id: Option<String>,
}

/// Resolved identity and scoped role for a non-owner sender in a configured group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedGroupMember {
    pub sender_id: String,
    pub name: String,
    pub role: GroupMemberRole,
}

/// The Vanora server the bridge drives.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerConfig {
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub token_env: Option<String>,
}

/// Marks an `adapter` value as the ID of an installed plugin package, for
/// example `plugin:vanora-telegram-adapter`.
const PLUGIN_ADAPTER_PREFIX: &str = "plugin:";

/// One adapter process.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChannelConfig {
    pub name: String,
    /// ID of an installed channel plugin. Set this or `command`. A
    /// `plugin:<id>` value names an installed plugin package instead of a
    /// native adapter binary.
    #[serde(default)]
    pub adapter: Option<String>,
    /// Program and arguments of an external adapter. The adapter speaks the
    /// channel protocol on standard input and output.
    #[serde(default)]
    pub command: Vec<String>,
    /// Optional service from an enabled Vanora plugin to render final replies.
    #[serde(default)]
    pub presentation_service: Option<String>,
    /// Optional service from an enabled Vanora plugin that decides small IM
    /// behavior questions, such as live rendering, numbering, aliases, and
    /// group addressing.
    #[serde(default)]
    pub behavior_service: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Inherit the bridge process environment. Disable it for third-party
    /// adapters that should only see `env` plus a small safe base.
    #[serde(default = "enabled_by_default")]
    pub inherit_env: bool,
}

impl ImConfig {
    /// Read and validate a configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let path = expand_home(path);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
                "there is no IM bridge configuration at {}; run `vanora` and type /im to set \
                 one up step by step, or see docs/im.md",
                path.display()
            ),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read IM bridge configuration {}", path.display()));
            }
        };
        let config: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("decode IM bridge configuration {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    /// The default configuration path.
    pub fn default_path() -> PathBuf {
        expand_home(Path::new(DEFAULT_CONFIG_PATH))
    }

    /// Validate the configuration before any adapter starts.
    pub fn validate(&self) -> Result<()> {
        if self.owners.is_empty() {
            bail!("owners must contain at least one `instance:sender_id` entry");
        }
        if self.owners.iter().any(|owner| owner.trim().is_empty()) {
            bail!("owners must not contain blank entries");
        }
        if self.owners.iter().any(|owner| {
            owner
                .split_once(':')
                .is_none_or(|(instance, sender)| instance.trim().is_empty() || sender.is_empty())
        }) {
            bail!("owners must use `instance:sender_id` with both parts non-empty");
        }
        if self.channels.iter().all(|channel| !channel.enabled) {
            bail!("at least one channel must be enabled");
        }
        if let Some(server) = &self.server {
            server.validate_url()?;
        }
        let mut names = std::collections::HashSet::new();
        for channel in self.channels.iter().filter(|channel| channel.enabled) {
            if channel.name.trim().is_empty() {
                bail!("channel name must not be empty");
            }
            if !names.insert(channel.name.as_str()) {
                bail!("duplicate channel name {:?}", channel.name);
            }
            channel.validate()?;
        }
        let mut group_keys = std::collections::HashSet::new();
        for group in &self.groups {
            group.validate()?;
            let key = (
                group.channel.as_str(),
                group.chat_id.as_str(),
                group.thread_id.as_deref(),
            );
            if !group_keys.insert(key) {
                bail!(
                    "duplicate group configuration for channel {:?} chat {:?}",
                    group.channel,
                    group.chat_id
                );
            }
        }
        Ok(())
    }

    /// Find the multi-user group policy matching `(instance, chat_id, thread_id)`.
    /// Prefers an exact `thread_id` entry before falling back to a group-wide
    /// entry (`thread_id: None`).
    pub fn group_for(
        &self,
        instance: &str,
        chat_id: &str,
        thread_id: &str,
    ) -> Option<&GroupConfig> {
        group_for(&self.groups, instance, chat_id, thread_id)
    }

    /// The configured server, which `vanora im` requires.
    pub fn require_server(&self) -> Result<&ServerConfig> {
        let server = self.server.as_ref().context(
            "the IM configuration has no `server`; add one, or run the bridge \
             inside the server with `vanora serve --im`",
        )?;
        if server.token.as_deref().unwrap_or_default().is_empty()
            && server.token_env.as_deref().unwrap_or_default().is_empty()
        {
            bail!("server.token or server.tokenEnv is required");
        }
        Ok(server)
    }

    /// Whether `sender_id` on `instance` may drive an agent session.
    ///
    /// The comparison is exact; owner entries are not prefixes or patterns.
    pub fn is_owner(&self, instance: &str, sender_id: &str) -> bool {
        self.owners
            .iter()
            .any(|owner| owner == &format!("{instance}:{sender_id}"))
    }

    /// The stored state path with `~` expanded.
    pub fn state_path(&self) -> PathBuf {
        expand_home(&self.state)
    }

    /// How long downloaded attachments are kept, or `None` to keep them.
    pub fn spool_retention(&self) -> Option<std::time::Duration> {
        (self.spool_retention_days > 0).then(|| {
            std::time::Duration::from_secs(self.spool_retention_days.saturating_mul(24 * 60 * 60))
        })
    }

    /// The token used for the server connection.
    pub fn server_token(&self) -> Result<String> {
        let server = self.require_server()?;
        if let Some(token) = server.token.as_deref().filter(|token| !token.is_empty()) {
            return Ok(token.to_owned());
        }
        let name = server
            .token_env
            .as_deref()
            .context("server.tokenEnv is required when server.token is absent")?;
        let token = env::var(name).with_context(|| format!("read server token from {name}"))?;
        if token.is_empty() {
            bail!("server token environment variable {name} is empty");
        }
        Ok(token)
    }
}

impl ServerConfig {
    /// Check the server URL: http or https, and https unless it is loopback.
    pub fn validate_url(&self) -> Result<()> {
        let url =
            Url::parse(&self.url).with_context(|| format!("parse server URL {:?}", self.url))?;
        match url.scheme() {
            "http" | "https" => {}
            scheme => bail!("server URL must use http or https, not {scheme:?}"),
        }
        if url.scheme() == "http" && !url.host_str().is_some_and(is_loopback_host) {
            bail!("a non-loopback server requires https");
        }
        Ok(())
    }
}

impl ChannelConfig {
    fn validate(&self) -> Result<()> {
        for (field, service) in [
            ("presentationService", &self.presentation_service),
            ("behaviorService", &self.behavior_service),
        ] {
            if let Some(service) = service
                && !is_valid_service_name(service)
            {
                bail!("channel {:?} has an invalid {field} name", self.name);
            }
        }
        match (&self.adapter, self.command.first()) {
            (Some(_), Some(_)) => {
                bail!(
                    "channel {:?} sets both `adapter` and `command`; use one",
                    self.name
                )
            }
            (Some(adapter), None) => match adapter.strip_prefix(PLUGIN_ADAPTER_PREFIX) {
                Some(id) => {
                    crate::runtime::plugins::validate_package_id(id).with_context(|| {
                        format!(
                            "channel {:?} has an invalid plugin package ID {id:?}",
                            self.name
                        )
                    })?
                }
                None => validate_adapter_id(adapter).with_context(|| {
                    format!(
                        "channel {:?} has an invalid adapter ID {adapter:?}",
                        self.name
                    )
                })?,
            },
            (None, Some(program)) if !program.trim().is_empty() => {}
            (None, _) => bail!("channel {:?} needs an `adapter` or a `command`", self.name),
        }
        Ok(())
    }

    /// The installed plugin package ID named by `plugin:<id>`, if any.
    ///
    /// Native adapter IDs return `None` and keep resolving through
    /// [`adapter_program`]. A packaged adapter has no native-binary fallback:
    /// when its package is missing or disabled, the channel must not start.
    pub(crate) fn packaged_adapter(&self) -> Option<&str> {
        self.adapter
            .as_deref()
            .and_then(|adapter| adapter.strip_prefix(PLUGIN_ADAPTER_PREFIX))
    }

    /// Resolve a legacy adapter's program and arguments. Packaged adapters
    /// need the supervisor to hold their verified package snapshot alive.
    pub fn program(&self) -> Result<(OsString, Vec<OsString>)> {
        if let Some(id) = self.packaged_adapter() {
            bail!(
                "channel {:?} uses packaged adapter {id:?}; the bridge must verify its package",
                self.name
            );
        }
        if let Some(adapter) = &self.adapter {
            return Ok((adapter_program(adapter)?.into_os_string(), Vec::new()));
        }
        let (program, arguments) = self
            .command
            .split_first()
            .with_context(|| format!("channel {:?} has no command", self.name))?;
        Ok((
            program.into(),
            arguments.iter().map(OsString::from).collect(),
        ))
    }
}

impl GroupConfig {
    fn validate(&self) -> Result<()> {
        if self.channel.trim().is_empty() {
            bail!("group channel must not be empty");
        }
        if self.chat_id.trim().is_empty() {
            bail!("group chatId must not be empty");
        }
        if let Some(thread_id) = &self.thread_id
            && thread_id.trim().is_empty()
        {
            bail!(
                "group {:?}:{} has a blank threadId",
                self.channel,
                self.chat_id
            );
        }
        if let Some(owner_dm) = &self.owner_dm_chat_id
            && owner_dm.trim().is_empty()
        {
            bail!(
                "group {:?}:{} has a blank ownerDmChatId",
                self.channel,
                self.chat_id
            );
        }
        let mut seen_senders = std::collections::HashSet::new();
        for member in &self.members {
            if member.sender_id.trim().is_empty() {
                bail!(
                    "group {:?}:{} member senderId must not be empty",
                    self.channel,
                    self.chat_id
                );
            }
            if !seen_senders.insert(member.sender_id.as_str()) {
                bail!(
                    "group {:?}:{} lists duplicate member senderId {:?}",
                    self.channel,
                    self.chat_id,
                    member.sender_id
                );
            }
            crate::protocol::validate_participant_name(&member.name).map_err(|error| {
                anyhow::anyhow!(
                    "group {:?}:{} member {:?} has invalid participant name: {error}",
                    self.channel,
                    self.chat_id,
                    member.sender_id
                )
            })?;
        }
        Ok(())
    }

    /// Resolve a non-bot platform sender against this group's member policy.
    pub fn resolve_member(
        &self,
        sender: &crate::im::channel::Sender,
    ) -> Option<ResolvedGroupMember> {
        if sender.is_bot {
            return None;
        }
        if let Some(member) = self
            .members
            .iter()
            .find(|member| member.sender_id == sender.id)
        {
            let name = crate::protocol::validate_participant_name(&member.name)
                .unwrap_or_else(|_| member.name.trim().to_owned());
            return Some(ResolvedGroupMember {
                sender_id: member.sender_id.clone(),
                name,
                role: member.role.unwrap_or(self.default_member_role),
            });
        }
        if !self.allow_any_member {
            return None;
        }
        let name = sender
            .name
            .as_deref()
            .and_then(sanitize_member_name)
            .unwrap_or_else(|| fallback_member_name(&sender.id));
        Some(ResolvedGroupMember {
            sender_id: sender.id.clone(),
            name,
            role: self.default_member_role,
        })
    }
}

/// Find the multi-user group policy matching `(instance, chat_id, thread_id)`.
pub(crate) fn group_for<'a>(
    groups: &'a [GroupConfig],
    instance: &str,
    chat_id: &str,
    thread_id: &str,
) -> Option<&'a GroupConfig> {
    if !thread_id.is_empty()
        && let Some(exact) = groups.iter().find(|group| {
            group.channel == instance
                && group.chat_id == chat_id
                && group.thread_id.as_deref() == Some(thread_id)
        })
    {
        return Some(exact);
    }
    groups.iter().find(|group| {
        group.channel == instance && group.chat_id == chat_id && group.thread_id.is_none()
    })
}

fn sanitize_member_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let truncated: String = cleaned
        .chars()
        .take(crate::protocol::MAX_PARTICIPANT_NAME_CHARS)
        .collect();
    crate::protocol::validate_participant_name(&truncated).ok()
}

fn fallback_member_name(sender_id: &str) -> String {
    let suffix: String = sender_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let suffix = if suffix.is_empty() {
        "user".to_owned()
    } else {
        suffix
    };
    format!("Member-{suffix}")
}

/// Plugin service names are dotted identifiers with optional `:` namespacing;
/// both `presentationService` and `behaviorService` use this grammar.
fn is_valid_service_name(service: &str) -> bool {
    !service.is_empty()
        && service.len() <= 128
        && service
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'-' | b'_'))
}

fn validate_adapter_id(adapter: &str) -> Result<()> {
    if !adapter.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    }) {
        bail!("use lowercase ASCII letters or digits, with hyphens between parts");
    }
    Ok(())
}

/// Find a channel plugin in the user's IM plugin directory or alongside Vanora.
pub fn adapter_program(adapter: &str) -> Result<PathBuf> {
    let executable = env::current_exe().context("locate the Vanora executable")?;
    let install_dir = executable
        .parent()
        .context("locate the Vanora installation directory")?;
    let user_dir = expand_home(Path::new(USER_PLUGIN_DIR));
    find_adapter(
        adapter,
        user_dir
            .is_absolute()
            .then_some(user_dir.as_path())
            .into_iter()
            .chain(std::iter::once(install_dir)),
    )
}

fn find_adapter<'a>(
    adapter: &str,
    directories: impl IntoIterator<Item = &'a Path>,
) -> Result<PathBuf> {
    validate_adapter_id(adapter)?;
    // Resolve named plugins under known installation directories, independent
    // of the working directory and PATH.
    let basename = format!("vanora-channel-{adapter}{}", env::consts::EXE_SUFFIX);
    for directory in directories {
        let program = directory.join(&basename);
        match fs::metadata(&program) {
            Ok(metadata) if metadata.is_file() => return Ok(program),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error)
                    .with_context(|| format!("inspect channel plugin {}", program.display()));
            }
            _ => {}
        }
    }
    bail!(
        "channel plugin {adapter:?} is missing; install {basename} in {USER_PLUGIN_DIR} or alongside Vanora"
    )
}

/// Expand a leading `~/` using the current process home directory.
pub fn expand_home(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = text.strip_prefix("~/") else {
        return path.to_path_buf();
    };
    match env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        Some(home) => PathBuf::from(home).join(rest),
        None => path.to_path_buf(),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn default_state_path() -> PathBuf {
    PathBuf::from(DEFAULT_STATE_PATH)
}

fn default_locale() -> String {
    "en".into()
}

fn default_spool_retention_days() -> u64 {
    7
}

fn enabled_by_default() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: serde_json::Value) -> Result<ImConfig> {
        let config: ImConfig = serde_json::from_value(value)?;
        config.validate()?;
        Ok(config)
    }

    fn minimal() -> serde_json::Value {
        serde_json::json!({
            "server": { "url": "http://127.0.0.1:7717", "tokenEnv": "VANORA_SERVER_TOKEN" },
            "owners": ["echo:owner"],
            "channels": [{ "name": "echo", "command": ["vanora-channel-echo"] }]
        })
    }

    #[test]
    fn spool_retention_defaults_to_a_week_and_zero_disables_it() {
        let config = config(minimal()).expect("valid");
        assert_eq!(
            config.spool_retention(),
            Some(std::time::Duration::from_secs(7 * 24 * 60 * 60))
        );
        let mut value = minimal();
        value["spoolRetentionDays"] = serde_json::json!(0);
        assert_eq!(config_value_retention(value), None);
    }

    fn config_value_retention(value: serde_json::Value) -> Option<std::time::Duration> {
        config(value).expect("valid").spool_retention()
    }

    fn valid_config(value: &serde_json::Value) -> ImConfig {
        config(value.clone()).expect("valid")
    }

    #[test]
    fn minimal_configuration_is_accepted() {
        let config = config(minimal()).expect("valid");
        assert_eq!(config.locale, "en");
        assert!(config.channels[0].presentation_service.is_none());
        assert!(
            config
                .state
                .to_string_lossy()
                .contains(".vanora/im/state.sqlite")
        );
    }

    #[test]
    fn presentation_service_is_optional_and_must_name_a_service() {
        let mut value = minimal();
        value["channels"][0]["presentationService"] = "im.example.reply-heading".into();
        assert_eq!(
            config(value.clone()).unwrap().channels[0]
                .presentation_service
                .as_deref(),
            Some("im.example.reply-heading")
        );
        value["channels"][0]["presentationService"] = " wrong ".into();
        assert!(
            config(value)
                .unwrap_err()
                .to_string()
                .contains("presentationService")
        );
    }

    #[test]
    fn behavior_service_is_optional_and_shares_the_service_name_grammar() {
        assert!(
            valid_config(&minimal()).channels[0]
                .behavior_service
                .is_none()
        );

        let mut value = minimal();
        value["channels"][0]["behaviorService"] = "im.example.behavior".into();
        assert_eq!(
            valid_config(&value).channels[0].behavior_service.as_deref(),
            Some("im.example.behavior")
        );
        for invalid in ["", " wrong ", "im/example"] {
            let mut value = minimal();
            value["channels"][0]["behaviorService"] = invalid.into();
            let error = config(value).expect_err("invalid behaviorService");
            assert!(error.to_string().contains("behaviorService"), "{error:#}");
        }
        let mut value = minimal();
        value["channels"][0]["behaviorService"] = "s".repeat(129).into();
        let error = config(value).expect_err("oversized behaviorService");
        assert!(error.to_string().contains("behaviorService"), "{error:#}");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let mut value = minimal();
        value["future"] = serde_json::json!(true);
        let error = config(value).expect_err("unknown field");
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn owners_must_not_be_empty() {
        let mut value = minimal();
        value["owners"] = serde_json::json!([]);
        let error = config(value).expect_err("empty owners");
        assert!(error.to_string().contains("owners"));
    }

    #[test]
    fn plain_http_is_loopback_only() {
        let mut value = minimal();
        value["server"]["url"] = serde_json::json!("http://agent.example.com:7717");
        let error = config(value).expect_err("non-loopback http");
        assert!(error.to_string().contains("https"));
    }

    #[test]
    fn https_is_accepted_for_remote_servers() {
        let mut value = minimal();
        value["server"]["url"] = serde_json::json!("https://agent.example.com:7717");
        config(value).expect("https");
    }

    #[test]
    fn a_channel_can_name_an_independently_installed_adapter() {
        let mut value = minimal();
        value["channels"] = serde_json::json!([{ "name": "chat", "adapter": "custom-chat" }]);
        config(value).expect("valid plugin ID");
    }

    #[test]
    fn a_channel_can_name_an_installed_plugin_package() {
        let mut value = minimal();
        value["channels"] =
            serde_json::json!([{ "name": "chat", "adapter": "plugin:vanora-telegram-adapter" }]);
        let parsed = config(value).expect("valid plugin package ID");
        let channel = &parsed.channels[0];
        assert_eq!(channel.packaged_adapter(), Some("vanora-telegram-adapter"));
        let mut mixed = minimal();
        mixed["channels"] = serde_json::json!([{ "name": "chat", "adapter": "plugin:My_Adapter" }]);
        assert!(
            config(mixed).expect("installer grammar").channels[0]
                .packaged_adapter()
                .is_some()
        );
        let mut legacy = minimal();
        legacy["channels"] = serde_json::json!([{ "name": "chat", "adapter": "telegram" }]);
        let legacy = config(legacy).expect("legacy native ID still valid");
        assert!(legacy.channels[0].packaged_adapter().is_none());
    }

    #[test]
    fn plugin_package_ids_keep_the_adapter_grammar_and_exclusivity() {
        for (channel, message) in [
            (
                serde_json::json!({ "name": "x", "adapter": "plugin:" }),
                "invalid plugin package ID",
            ),
            (
                serde_json::json!({ "name": "x", "adapter": "plugin:telegram:bot" }),
                "invalid plugin package ID",
            ),
            (
                serde_json::json!({ "name": "x", "adapter": "plugin:../telegram" }),
                "invalid plugin package ID",
            ),
            (
                serde_json::json!({ "name": "x", "adapter": "plugin:telegram", "command": ["a"] }),
                "both",
            ),
        ] {
            let mut value = minimal();
            value["channels"] = serde_json::json!([channel]);
            let error = config(value).expect_err("invalid channel");
            assert!(error.to_string().contains(message), "{error:#}");
        }
    }

    #[test]
    fn adapter_resolution_prefers_the_user_installation() {
        let user = tempfile::tempdir().expect("user plugin installation");
        let install = tempfile::tempdir().expect("shared plugin installation");
        let directories = [user.path(), install.path()];
        let basename = format!("vanora-channel-custom-chat{}", env::consts::EXE_SUFFIX);
        let error = find_adapter("custom-chat", directories).expect_err("missing plugin");
        assert!(
            error
                .to_string()
                .contains("install vanora-channel-custom-chat")
        );
        let shared_program = install.path().join(&basename);
        fs::write(&shared_program, []).expect("install shared plugin");
        assert_eq!(
            find_adapter("custom-chat", directories).expect("resolve shared plugin"),
            shared_program
        );
        let user_program = user.path().join(&basename);
        fs::write(&user_program, []).expect("install user plugin");
        assert_eq!(
            find_adapter("custom-chat", directories).expect("resolve user plugin"),
            user_program
        );
    }

    #[test]
    fn a_channel_needs_exactly_one_adapter_or_command() {
        for (channel, message) in [
            (
                serde_json::json!({ "name": "x", "adapter": "../telegram" }),
                "invalid adapter ID",
            ),
            (
                serde_json::json!({ "name": "x", "adapter": "telegram", "command": ["a"] }),
                "both",
            ),
            (serde_json::json!({ "name": "x" }), "needs an `adapter`"),
            (
                serde_json::json!({ "name": "x", "command": [" "] }),
                "needs an `adapter`",
            ),
        ] {
            let mut value = minimal();
            value["channels"] = serde_json::json!([channel]);
            let error = config(value).expect_err("invalid channel");
            assert!(error.to_string().contains(message), "{error:#}");
        }
    }

    #[test]
    fn the_server_is_optional_until_the_bridge_needs_it() {
        let mut value = minimal();
        value.as_object_mut().expect("object").remove("server");
        let config = config(value).expect("valid without a server");
        let error = config
            .require_server()
            .expect_err("vanora im needs a server");
        assert!(error.to_string().contains("vanora serve --im"), "{error:#}");
    }

    #[test]
    fn a_configured_server_needs_a_token() {
        let mut value = minimal();
        value["server"] = serde_json::json!({ "url": "http://127.0.0.1:7717" });
        let config = config(value).expect("the URL is valid");
        let error = config.require_server().expect_err("missing token");
        assert!(error.to_string().contains("tokenEnv"), "{error:#}");
    }

    #[test]
    fn duplicate_channel_names_are_rejected() {
        let mut value = minimal();
        value["channels"] = serde_json::json!([
            { "name": "echo", "command": ["a"] },
            { "name": "echo", "command": ["b"] }
        ]);
        let error = config(value).expect_err("duplicate");
        assert!(error.to_string().contains("duplicate channel"));
    }

    #[test]
    fn owner_matching_is_exact() {
        let config = config(minimal()).expect("valid");
        assert!(config.is_owner("echo", "owner"));
        assert!(!config.is_owner("echo", "owner2"));
        assert!(!config.is_owner("echo2", "owner"));
    }

    #[test]
    fn owners_require_an_instance_prefix() {
        let mut value = minimal();
        value["owners"] = serde_json::json!(["owner"]);
        let error = config(value).expect_err("missing instance");
        assert!(error.to_string().contains("instance:sender_id"));
    }

    #[test]
    fn adapters_inherit_the_environment_by_default() {
        let config = config(minimal()).expect("valid");
        assert!(config.channels[0].inherit_env);
    }

    #[test]
    fn home_paths_expand() {
        let home = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .expect("HOME or USERPROFILE");
        assert_eq!(expand_home(Path::new("~/x")), PathBuf::from(home).join("x"));
        assert_eq!(
            expand_home(Path::new("/absolute")),
            PathBuf::from("/absolute")
        );
    }

    #[test]
    fn group_configuration_validates_members_and_forbids_privileged_roles() {
        let mut value = minimal();
        value["groups"] = serde_json::json!([{
            "channel": "echo",
            "chatId": "team-room",
            "members": [
                { "senderId": "u1", "name": "Alice" },
                { "senderId": "u2", "name": "Bob", "role": "view" }
            ],
            "allowAnyMember": false,
            "defaultMemberRole": "message",
            "ownerDmChatId": "owner-dm"
        }]);
        let parsed = config(value).expect("valid group config");
        let group = parsed
            .group_for("echo", "team-room", "")
            .expect("matching group");
        let alice = group
            .resolve_member(&crate::im::channel::Sender {
                id: "u1".into(),
                name: Some("Spoofed".into()),
                is_bot: false,
                dm_chat: None,
            })
            .expect("alice resolved");
        assert_eq!(alice.name, "Alice");
        assert_eq!(alice.role, GroupMemberRole::Message);
        let bob = group
            .resolve_member(&crate::im::channel::Sender {
                id: "u2".into(),
                name: None,
                is_bot: false,
                dm_chat: None,
            })
            .expect("bob resolved");
        assert_eq!(bob.role, GroupMemberRole::View);
        assert!(
            group
                .resolve_member(&crate::im::channel::Sender {
                    id: "stranger".into(),
                    name: Some("Stranger".into()),
                    is_bot: false,
                    dm_chat: None,
                })
                .is_none()
        );

        // `full` and `owner` must never be accepted in `defaultMemberRole`.
        for forbidden in ["full", "owner"] {
            let mut bad = minimal();
            bad["groups"] = serde_json::json!([{
                "channel": "echo",
                "chatId": "team-room",
                "defaultMemberRole": forbidden
            }]);
            assert!(
                config(bad).is_err(),
                "role {forbidden} must be rejected in group config"
            );
        }

        // Duplicate groups, duplicate members, and invalid participant names are rejected.
        let mut dup_group = minimal();
        dup_group["groups"] = serde_json::json!([
            { "channel": "echo", "chatId": "team-room" },
            { "channel": "echo", "chatId": "team-room" }
        ]);
        assert!(config(dup_group).is_err());

        let mut dup_member = minimal();
        dup_member["groups"] = serde_json::json!([{
            "channel": "echo",
            "chatId": "team-room",
            "members": [
                { "senderId": "u1", "name": "Alice" },
                { "senderId": "u1", "name": "Alice2" }
            ]
        }]);
        assert!(config(dup_member).is_err());

        let mut bad_name = minimal();
        bad_name["groups"] = serde_json::json!([{
            "channel": "echo",
            "chatId": "team-room",
            "members": [{ "senderId": "u1", "name": "Bad\nName" }]
        }]);
        assert!(config(bad_name).is_err());
    }
}
