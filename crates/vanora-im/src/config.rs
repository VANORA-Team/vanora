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

/// One adapter process.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChannelConfig {
    pub name: String,
    /// ID of an installed channel plugin. Set this or `command`.
    #[serde(default)]
    pub adapter: Option<String>,
    /// Program and arguments of an external adapter. The adapter speaks the
    /// channel protocol on standard input and output.
    #[serde(default)]
    pub command: Vec<String>,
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
        Ok(())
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
        match (&self.adapter, self.command.first()) {
            (Some(_), Some(_)) => {
                bail!(
                    "channel {:?} sets both `adapter` and `command`; use one",
                    self.name
                )
            }
            (Some(adapter), None) => validate_adapter_id(adapter).with_context(|| {
                format!(
                    "channel {:?} has an invalid adapter ID {adapter:?}",
                    self.name
                )
            })?,
            (None, Some(program)) if !program.trim().is_empty() => {}
            (None, _) => bail!("channel {:?} needs an `adapter` or a `command`", self.name),
        }
        Ok(())
    }

    /// The program and arguments that start this channel's adapter.
    ///
    pub fn program(&self) -> Result<(OsString, Vec<OsString>)> {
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

    #[test]
    fn minimal_configuration_is_accepted() {
        let config = config(minimal()).expect("valid");
        assert_eq!(config.locale, "en");
        assert!(
            config
                .state
                .to_string_lossy()
                .contains(".vanora/im/state.sqlite")
        );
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
}
