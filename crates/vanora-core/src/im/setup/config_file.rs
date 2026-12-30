//! Read the bridge configuration for the wizard and merge its result into it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};

use super::catalog::Platform;
use crate::im::config::ImConfig;

/// A summary of the configuration file as it is now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Existing {
    pub path: PathBuf,
    pub exists: bool,
    pub channels: Vec<ExistingChannel>,
    pub owners: Vec<String>,
    /// Why the file could not be read, when it exists but is not usable.
    pub problem: Option<String>,
}

/// One configured channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingChannel {
    pub name: String,
    pub adapter: Option<String>,
    pub enabled: bool,
    pub managed: bool,
    /// The plugin service currently assigned to this channel, if any.
    pub agent_service: Option<String>,
    /// The channel's `env`, which pre-fills the wizard when it updates the
    /// channel.
    pub env: BTreeMap<String, String>,
}

impl Existing {
    /// The channel the wizard would update for `platform`: the one with the
    /// adapter's name.
    pub fn channel_for(&self, platform: &Platform) -> Option<&ExistingChannel> {
        self.channels
            .iter()
            .find(|channel| channel.name == platform.adapter)
    }
}

/// Summarize the configuration at `path`, with `~/` expanded. Never fails: a
/// missing file is reported as absent and an unreadable one as `problem`.
pub fn inspect(path: &Path) -> Existing {
    let path = crate::im::config::expand_home(path);
    let mut existing = Existing {
        path: path.clone(),
        ..Existing::default()
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return existing,
        Err(error) => {
            existing.exists = true;
            existing.problem = Some(format!("cannot read it: {error}"));
            return existing;
        }
    };
    existing.exists = true;
    let mut value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => value,
        Err(error) => {
            existing.problem = Some(format!("it is not valid JSON: {error}"));
            return existing;
        }
    };
    if let Err(error) = crate::im::config::decrypt_im_value_from_disk(&path, &mut value) {
        existing.problem = Some(format!("cannot unlock credentials: {error:#}"));
        return existing;
    }
    existing.owners = value["owners"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    existing.channels = value["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|channel| {
            Some(ExistingChannel {
                name: channel["name"].as_str()?.to_owned(),
                adapter: channel["adapter"].as_str().map(str::to_owned),
                enabled: channel["enabled"].as_bool().unwrap_or(true),
                managed: channel["managed"].as_bool().unwrap_or(false),
                agent_service: channel["agentService"].as_str().map(str::to_owned),
                env: channel["env"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                    .collect(),
            })
        })
        .collect();
    existing
}

/// Where platform credentials are kept.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecretStorage {
    /// In the channel's `env`, in a file only the user can read.
    ConfigFile,
    /// In environment variables the user sets before starting the bridge.
    Environment,
}

/// What the wizard decided.
#[derive(Clone, Debug)]
pub struct SetupPlan {
    pub platform: &'static Platform,
    /// Field values by variable name; blank values are left out.
    pub values: BTreeMap<String, String>,
    /// Settings verification learned, such as `FEISHU_BOT_OPEN_ID`.
    pub learned: BTreeMap<String, String>,
    /// `instance:sender_id` entries to add.
    pub owners: Vec<String>,
    pub storage: SecretStorage,
}

impl SetupPlan {
    /// The channel name the plan writes: the adapter's name.
    pub fn channel_name(&self) -> &'static str {
        self.platform.adapter
    }

    /// The credentials the user must set in the environment when they are not
    /// saved in the file.
    pub fn environment_secrets(&self) -> Vec<&'static str> {
        if self.storage == SecretStorage::ConfigFile {
            return Vec::new();
        }
        self.platform
            .fields
            .iter()
            .filter(|field| field.kind == super::FieldKind::Secret)
            .filter(|field| self.value(field.env).is_some())
            .map(|field| field.env)
            .collect()
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    /// The `env` entries the plan writes for its channel.
    fn channel_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        for field in self.platform.fields {
            let Some(value) = self.value(field.env) else {
                continue;
            };
            if field.default == Some(value) {
                continue;
            }
            if field.kind == super::FieldKind::Secret && self.storage == SecretStorage::Environment
            {
                continue;
            }
            env.insert(field.env.to_owned(), value.to_owned());
        }
        for (name, value) in self.platform.presets {
            env.insert((*name).to_owned(), (*value).to_owned());
        }
        for name in self.platform.learned {
            if let Some(value) = self.learned.get(*name).filter(|value| !value.is_empty()) {
                env.insert((*name).to_owned(), value.clone());
            }
        }
        env
    }
}

/// What [`save`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub path: PathBuf,
    /// Whether the file was created rather than updated.
    pub created: bool,
    /// The copy of the previous file, when there was one.
    pub backup: Option<PathBuf>,
    /// Whether a channel with the same name was replaced.
    pub replaced_channel: bool,
    /// Owners that were not in the file before.
    pub added_owners: Vec<String>,
}

/// Merge `plan` into `existing`, the parsed configuration or `None` for a new
/// file, and check that the result is a valid bridge configuration.
///
/// Fields the wizard does not manage are kept: other channels, `server`,
/// `state`, and a replaced channel's own settings such as `inheritEnv`.
pub fn merge(existing: Option<Value>, plan: &SetupPlan) -> Result<(Value, bool, Vec<String>)> {
    let mut root = match existing {
        Some(Value::Object(root)) => root,
        Some(_) => bail!("the configuration must be a JSON object"),
        None => Map::new(),
    };

    let owners = root
        .entry("owners")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(owners) = owners else {
        bail!("`owners` must be an array");
    };
    let mut added_owners = Vec::new();
    for owner in &plan.owners {
        if !owners
            .iter()
            .any(|existing| existing.as_str() == Some(owner))
        {
            owners.push(Value::String(owner.clone()));
            added_owners.push(owner.clone());
        }
    }

    let channels = root
        .entry("channels")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(channels) = channels else {
        bail!("`channels` must be an array");
    };
    let name = plan.channel_name();
    let env = plan.channel_env();
    let replaced = match channels
        .iter_mut()
        .find(|channel| channel["name"].as_str() == Some(name))
    {
        Some(Value::Object(channel)) => {
            channel.remove("command");
            channel.insert(
                "adapter".into(),
                Value::String(plan.platform.adapter.into()),
            );
            channel.insert("enabled".into(), Value::Bool(true));
            let mut merged = channel
                .get("env")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for managed in plan.platform.managed_env() {
                merged.remove(managed);
            }
            for (key, value) in env {
                merged.insert(key, Value::String(value));
            }
            if merged.is_empty() {
                channel.remove("env");
            } else {
                channel.insert("env".into(), Value::Object(merged));
            }
            true
        }
        Some(_) => bail!("channel {name:?} must be a JSON object"),
        None => {
            let mut channel = Map::new();
            channel.insert("name".into(), Value::String(name.into()));
            channel.insert(
                "adapter".into(),
                Value::String(plan.platform.adapter.into()),
            );
            if !env.is_empty() {
                channel.insert(
                    "env".into(),
                    Value::Object(
                        env.into_iter()
                            .map(|(key, value)| (key, Value::String(value)))
                            .collect(),
                    ),
                );
            }
            channels.push(Value::Object(channel));
            false
        }
    };

    let value = Value::Object(root);
    let config: ImConfig = serde_json::from_value(value.clone())
        .context("the updated configuration does not match the bridge's format")?;
    config
        .validate()
        .context("the updated configuration is not valid")?;
    Ok((value, replaced, added_owners))
}

/// Merge `plan` into the configuration at `path` and write it. The previous
/// file, if any, is kept next to it as `<name>.bak`. Both files are readable
/// only by the user on Unix, because they may hold credentials.
pub fn save(path: &Path, plan: &SetupPlan) -> Result<Saved> {
    save_plan(path, plan, false)
}

/// Opt this account into the daemon only after pairing has succeeded.
pub fn save_managed(path: &Path, plan: &SetupPlan) -> Result<Saved> {
    save_plan(path, plan, true)
}

fn save_plan(path: &Path, plan: &SetupPlan, managed: bool) -> Result<Saved> {
    let path = crate::im::config::expand_home(path);
    let existing = match fs::read(&path) {
        Ok(bytes) => {
            let mut value = serde_json::from_slice::<Value>(&bytes).with_context(|| {
                format!("{} is not valid JSON; fix or move it first", path.display())
            })?;
            crate::im::config::decrypt_im_value_from_disk(&path, &mut value)
                .with_context(|| format!("unlock {}", path.display()))?;
            Some(value)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let created = existing.is_none();
    let (mut value, replaced_channel, added_owners) = merge(existing, plan)?;
    if managed {
        account(&mut value, plan.channel_name())?["managed"] = Value::Bool(true);
    }
    let backup = write_config(&path, &value, created)?;
    Ok(Saved {
        path,
        created,
        backup,
        replaced_channel,
        added_owners,
    })
}

fn account<'a>(config: &'a mut Value, name: &str) -> Result<&'a mut Value> {
    let mut matching = config["channels"]
        .as_array_mut()
        .context("missing channels")?
        .iter_mut()
        .filter(|channel| channel["name"] == name);
    let entry = matching.next().context("IM account no longer exists")?;
    if matching.next().is_some()
        || !entry["adapter"]
            .as_str()
            .is_some_and(crate::im::native::supported)
    {
        bail!("expected one built-in account named {name:?}");
    }
    Ok(entry)
}

/// Disconnect without deleting credentials, owner bindings, or other accounts.
pub fn set_managed_enabled(path: &Path, name: &str, enabled: bool) -> Result<()> {
    let path = crate::im::config::expand_home(path);
    let mut value: Value = serde_json::from_slice(&fs::read(&path)?)?;
    crate::im::config::decrypt_im_value_from_disk(&path, &mut value)
        .with_context(|| format!("unlock {}", path.display()))?;
    let entry = account(&mut value, name)?;
    entry["managed"] = Value::Bool(true);
    entry["enabled"] = Value::Bool(enabled);
    if enabled {
        serde_json::from_value::<ImConfig>(value.clone())?.validate()?;
    }
    write_config(&path, &value, false)?;
    Ok(())
}

/// Keep the original document so an intervening wizard save cannot silently
/// replace credentials between plugin validation and the binding update.
pub(crate) struct AgentServiceEdit {
    path: PathBuf,
    original: Vec<u8>,
    updated: Value,
}

impl ImConfig {
    /// Validate the complete edit before writing either plugin or IM settings.
    pub(crate) fn prepare_agent_service(
        path: PathBuf,
        service: &str,
        channels: &[String],
    ) -> Result<Option<AgentServiceEdit>> {
        let original = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && channels.is_empty() => {
                return Ok(None);
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let mut updated: Value = serde_json::from_slice(&original)
            .with_context(|| format!("decode {}", path.display()))?;
        crate::im::config::decrypt_im_value_from_disk(&path, &mut updated)
            .with_context(|| format!("unlock {}", path.display()))?;
        let mut pending: BTreeSet<_> = channels.iter().map(String::as_str).collect();
        let mut changed = false;
        for channel in updated
            .get_mut("channels")
            .and_then(Value::as_array_mut)
            .context("missing IM channels")?
        {
            let name = channel["name"]
                .as_str()
                .context("missing IM channel name")?;
            if pending.contains(name) {
                ensure!(
                    channel["managed"] == true && channel["enabled"] != false,
                    "IM channel {name:?} must be managed and enabled"
                );
                pending.remove(name);
                if channel["agentService"].is_null() {
                    channel["agentService"] = Value::String(service.to_owned());
                    changed = true;
                } else {
                    ensure!(
                        channel["agentService"] == service,
                        "IM channel {name:?} already uses another agent service"
                    );
                }
            } else if channel["managed"] == true
                && channel["enabled"] != false
                && channel["agentService"] == service
            {
                channel
                    .as_object_mut()
                    .context("invalid IM channel")?
                    .remove("agentService");
                changed = true;
            }
        }
        if let Some(name) = pending.first() {
            bail!("no IM channel named {name:?}");
        }
        serde_json::from_value::<ImConfig>(updated.clone())?.validate()?;
        Ok(changed.then_some(AgentServiceEdit {
            path,
            original,
            updated,
        }))
    }
}

impl AgentServiceEdit {
    pub(crate) fn save(self) -> Result<()> {
        ensure!(
            fs::read(&self.path)? == self.original,
            "IM configuration changed during plugin setup. Try again."
        );
        write_config(&self.path, &self.updated, false)?;
        Ok(())
    }
}

fn write_config(path: &Path, value: &Value, created: bool) -> Result<Option<PathBuf>> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::im::supervisor::create_private_dir(parent)?;
    let backup = if created {
        None
    } else {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".bak");
        let backup = path.with_file_name(name);
        let previous = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        write_private(parent, &backup, &previous)?;
        Some(backup)
    };
    let disk_value = crate::im::config::encrypt_im_value_for_disk(path, value)
        .with_context(|| format!("encrypt credentials for {}", path.display()))?;
    let mut bytes =
        serde_json::to_vec_pretty(&disk_value).context("serialize the configuration")?;
    bytes.push(b'\n');
    write_private(parent, path, &bytes)?;
    Ok(backup)
}

fn write_private(parent: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    // Replace even the backup atomically. Opening an existing backup for writing
    // could follow a symlink and overwrite another file with IM credentials.
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage {}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .with_context(|| format!("write {}", path.display()))?;
    crate::file_replace::persist(file, path)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::im::setup::platform;

    fn telegram_plan(storage: SecretStorage) -> SetupPlan {
        SetupPlan {
            platform: platform("telegram").expect("telegram"),
            values: BTreeMap::from([("TELEGRAM_BOT_TOKEN".to_owned(), "123:token".to_owned())]),
            learned: BTreeMap::new(),
            owners: vec!["telegram:42".to_owned()],
            storage,
        }
    }

    #[test]
    fn a_new_file_gets_the_channel_and_the_owner() {
        let (value, replaced, added) =
            merge(None, &telegram_plan(SecretStorage::ConfigFile)).expect("merge");
        assert!(!replaced);
        assert_eq!(added, ["telegram:42"]);
        assert_eq!(
            value,
            json!({
                "owners": ["telegram:42"],
                "channels": [{
                    "name": "telegram",
                    "adapter": "telegram",
                    "env": { "TELEGRAM_BOT_TOKEN": "123:token" }
                }]
            })
        );
    }

    #[test]
    fn environment_storage_keeps_credentials_out_of_the_file() {
        let plan = telegram_plan(SecretStorage::Environment);
        let (value, _, _) = merge(None, &plan).expect("merge");
        assert!(value["channels"][0].get("env").is_none(), "{value}");
        assert_eq!(plan.environment_secrets(), ["TELEGRAM_BOT_TOKEN"]);
        assert!(
            telegram_plan(SecretStorage::ConfigFile)
                .environment_secrets()
                .is_empty()
        );
    }

    #[test]
    fn updating_a_channel_keeps_unmanaged_settings_and_other_channels() {
        let existing = json!({
            "server": { "url": "https://vanora.example:7717", "tokenEnv": "TOKEN" },
            "owners": ["telegram:42", "discord:7"],
            "channels": [
                {
                    "name": "telegram",
                    "command": ["old-adapter"],
                    "presentationService": "im.example.reply-heading",
                    "behaviorService": "im.example.chat-surface",
                    "inheritEnv": false,
                    "enabled": false,
                    "env": { "TELEGRAM_BOT_TOKEN": "old", "HTTPS_PROXY": "http://proxy:3128" }
                },
                { "name": "discord", "adapter": "discord" }
            ]
        });
        let (value, replaced, added) =
            merge(Some(existing), &telegram_plan(SecretStorage::Environment)).expect("merge");
        assert!(replaced);
        assert!(added.is_empty(), "the owner was already listed");
        let telegram = &value["channels"][0];
        assert_eq!(telegram["adapter"], "telegram");
        assert!(telegram.get("command").is_none());
        assert_eq!(telegram["enabled"], true);
        assert_eq!(telegram["inheritEnv"], false);
        assert_eq!(telegram["presentationService"], "im.example.reply-heading");
        assert_eq!(telegram["behaviorService"], "im.example.chat-surface");
        assert_eq!(
            telegram["env"],
            json!({ "HTTPS_PROXY": "http://proxy:3128" }),
            "the old token is removed so the environment's token is used"
        );
        assert_eq!(value["channels"][1]["name"], "discord");
        assert_eq!(value["server"]["tokenEnv"], "TOKEN");
    }

    #[test]
    fn defaults_are_not_written_but_presets_and_learned_settings_are() {
        let plan = SetupPlan {
            platform: platform("lark").expect("lark"),
            values: BTreeMap::from([
                ("FEISHU_APP_ID".to_owned(), "cli_x".to_owned()),
                ("FEISHU_APP_SECRET".to_owned(), "secret".to_owned()),
                ("FEISHU_VERIFICATION_TOKEN".to_owned(), "verify".to_owned()),
                ("FEISHU_LISTEN".to_owned(), "127.0.0.1:8090".to_owned()),
            ]),
            learned: BTreeMap::from([("FEISHU_BOT_OPEN_ID".to_owned(), "ou_bot".to_owned())]),
            owners: vec!["feishu:ou_me".to_owned()],
            storage: SecretStorage::Environment,
        };
        let (value, _, _) = merge(None, &plan).expect("merge");
        assert_eq!(
            value["channels"][0]["env"],
            json!({
                "FEISHU_APP_ID": "cli_x",
                "FEISHU_API_BASE": "https://open.larksuite.com",
                "FEISHU_BOT_OPEN_ID": "ou_bot"
            })
        );
        assert_eq!(
            plan.environment_secrets(),
            ["FEISHU_APP_SECRET", "FEISHU_VERIFICATION_TOKEN"]
        );
    }

    #[test]
    fn saving_writes_the_file_and_keeps_a_backup() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("nested").join("im.json");
        let first = save(&path, &telegram_plan(SecretStorage::ConfigFile)).expect("create");
        assert!(first.created);
        assert_eq!(first.backup, None);
        ImConfig::load(&path).expect("a loadable configuration");

        let mut plan = telegram_plan(SecretStorage::ConfigFile);
        plan.owners = vec!["telegram:43".to_owned()];
        let second = save(&path, &plan).expect("update");
        assert!(!second.created);
        assert!(second.replaced_channel);
        assert_eq!(second.added_owners, ["telegram:43"]);
        let backup = second.backup.expect("backup");
        let previous: Value =
            serde_json::from_slice(&fs::read(backup).expect("read backup")).expect("json");
        assert_eq!(previous["owners"], json!(["telegram:42"]));
        let current = ImConfig::load(&path).expect("load");
        assert_eq!(current.owners, ["telegram:42", "telegram:43"]);

        let summary = inspect(&path);
        assert!(summary.exists);
        assert_eq!(summary.problem, None);
        let channel = summary
            .channel_for(platform("telegram").expect("telegram"))
            .expect("channel");
        assert_eq!(channel.adapter.as_deref(), Some("telegram"));
        assert_eq!(
            channel.env.get("TELEGRAM_BOT_TOKEN").map(String::as_str),
            Some("123:token")
        );
    }

    #[test]
    fn a_broken_file_is_reported_and_never_overwritten() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("im.json");
        fs::write(&path, "{ not json").expect("write");
        let summary = inspect(&path);
        assert!(summary.exists);
        assert!(summary.problem.is_some(), "{summary:?}");
        save(&path, &telegram_plan(SecretStorage::ConfigFile)).expect_err("broken file");
        assert_eq!(fs::read_to_string(&path).expect("read"), "{ not json");
        assert!(!inspect(&directory.path().join("missing.json")).exists);
    }

    #[test]
    fn encrypted_im_secrets_keep_non_secret_fields_readable_and_report_locked_vault() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("im.json");
        let _vault = crate::secret_vault::set_test_vault_key(directory.path(), Some([0x7Cu8; 32]));

        let plan = SetupPlan {
            platform: platform("lark").expect("lark"),
            values: BTreeMap::from([
                ("FEISHU_APP_ID".to_owned(), "cli_public_id".to_owned()),
                (
                    "FEISHU_APP_SECRET".to_owned(),
                    "feishu-app-secret".to_owned(),
                ),
                (
                    "FEISHU_ENCRYPT_KEY".to_owned(),
                    "feishu-encrypt-secret".to_owned(),
                ),
            ]),
            learned: BTreeMap::from([("FEISHU_BOT_OPEN_ID".to_owned(), "ou_bot".to_owned())]),
            owners: vec!["feishu:ou_me".to_owned()],
            storage: SecretStorage::ConfigFile,
        };
        save(&path, &plan).expect("save encrypted im.json");

        let raw = fs::read_to_string(&path).expect("read raw");
        assert!(!raw.contains("feishu-app-secret"));
        assert!(!raw.contains("feishu-encrypt-secret"));
        let on_disk: Value = serde_json::from_str(&raw).expect("json");
        let env = &on_disk["channels"][0]["env"];
        assert_eq!(env["FEISHU_APP_ID"], json!("cli_public_id"));
        assert_eq!(env["FEISHU_API_BASE"], json!("https://open.larksuite.com"));
        assert_eq!(env["FEISHU_BOT_OPEN_ID"], json!("ou_bot"));
        assert!(crate::secret_vault::is_encrypted(
            env["FEISHU_APP_SECRET"].as_str().unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            env["FEISHU_ENCRYPT_KEY"].as_str().unwrap()
        ));

        let loaded = ImConfig::load(&path).expect("load decrypted config");
        assert_eq!(
            loaded.channels[0]
                .env
                .get("FEISHU_APP_SECRET")
                .map(String::as_str),
            Some("feishu-app-secret")
        );
        assert_eq!(
            loaded.channels[0]
                .env
                .get("FEISHU_ENCRYPT_KEY")
                .map(String::as_str),
            Some("feishu-encrypt-secret")
        );
        let inspected = inspect(&path);
        assert_eq!(inspected.problem, None);
        assert_eq!(
            inspected
                .channel_for(platform("lark").expect("lark"))
                .expect("channel")
                .env
                .get("FEISHU_APP_SECRET")
                .map(String::as_str),
            Some("feishu-app-secret")
        );

        let _locked = crate::secret_vault::set_test_vault_key(directory.path(), None);
        assert!(ImConfig::load(&path).is_err());
        let locked_summary = inspect(&path);
        assert!(locked_summary.exists);
        assert!(
            locked_summary
                .problem
                .as_deref()
                .is_some_and(|problem| problem.contains("cannot unlock credentials")),
            "{locked_summary:?}"
        );
    }
}
