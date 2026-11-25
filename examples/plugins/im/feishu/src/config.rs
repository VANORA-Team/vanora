//! Environment configuration for the Feishu adapter.

use std::{env, net::SocketAddr};

use anyhow::{Context, Result, bail};
use reqwest::Url;

/// Environment variable names the adapter reads.
pub mod variable {
    pub const APP_ID: &str = "FEISHU_APP_ID";
    pub const APP_SECRET: &str = "FEISHU_APP_SECRET";
    pub const VERIFICATION_TOKEN: &str = "FEISHU_VERIFICATION_TOKEN";
    pub const ENCRYPT_KEY: &str = "FEISHU_ENCRYPT_KEY";
    pub const LISTEN: &str = "FEISHU_LISTEN";
    pub const API_BASE: &str = "FEISHU_API_BASE";
    pub const INSTANCE: &str = "FEISHU_INSTANCE";
    pub const BOT_OPEN_ID: &str = "FEISHU_BOT_OPEN_ID";
}

/// Address the webhook server binds when `FEISHU_LISTEN` is unset.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8090";
/// Feishu API origin used when `FEISHU_API_BASE` is unset.
pub const DEFAULT_API_BASE: &str = "https://open.feishu.cn";
/// Adapter instance name used when `FEISHU_INSTANCE` is unset.
pub const DEFAULT_INSTANCE: &str = "feishu";

/// Everything the adapter needs to receive callbacks and call the Feishu API.
#[derive(Clone, Debug, PartialEq)]
pub struct FeishuConfig {
    pub app_id: String,
    pub app_secret: String,
    /// Checked against `header.token` when set.
    pub verification_token: Option<String>,
    /// Also the signing secret of an encrypted callback.
    pub encrypt_key: Option<String>,
    pub listen: SocketAddr,
    pub api_base: String,
    /// Instance name reported to the bridge; unique within one bridge.
    pub instance: String,
    /// The bot's own open_id. Looked up through the bot info API when unset.
    pub bot_open_id: Option<String>,
}

impl FeishuConfig {
    /// Read the configuration from the process environment.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Read the configuration from `lookup`, which keeps tests environment
    /// independent.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let app_id = required(&lookup, variable::APP_ID)?;
        let app_secret = required(&lookup, variable::APP_SECRET)?;
        let listen = optional(&lookup, variable::LISTEN)
            .unwrap_or_else(|| DEFAULT_LISTEN.to_owned())
            .parse::<SocketAddr>()
            .with_context(|| format!("parse {} as an address", variable::LISTEN))?;
        let api_base = optional(&lookup, variable::API_BASE)
            .unwrap_or_else(|| DEFAULT_API_BASE.to_owned())
            .trim_end_matches('/')
            .to_owned();
        if api_base.is_empty() {
            bail!("{} must not be empty", variable::API_BASE);
        }
        validate_api_base(&api_base)?;
        let verification_token = optional(&lookup, variable::VERIFICATION_TOKEN);
        let encrypt_key = optional(&lookup, variable::ENCRYPT_KEY);
        if verification_token.is_none() && encrypt_key.is_none() {
            bail!(
                "{} or {} is required to authenticate Feishu callbacks",
                variable::VERIFICATION_TOKEN,
                variable::ENCRYPT_KEY
            );
        }
        let instance =
            optional(&lookup, variable::INSTANCE).unwrap_or_else(|| DEFAULT_INSTANCE.to_owned());
        let bot_open_id = optional(&lookup, variable::BOT_OPEN_ID);
        Ok(Self {
            app_id,
            app_secret,
            verification_token,
            encrypt_key,
            listen,
            api_base,
            instance,
            bot_open_id,
        })
    }
}

fn validate_api_base(api_base: &str) -> Result<()> {
    let url = Url::parse(api_base).with_context(|| format!("parse {}", variable::API_BASE))?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if url.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!(
            "{} must use https for a non-loopback host",
            variable::API_BASE
        ),
        scheme => bail!(
            "{} must use http or https, not {scheme:?}",
            variable::API_BASE
        ),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn optional(lookup: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    lookup(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn required(lookup: &impl Fn(&str) -> Option<String>, name: &str) -> Result<String> {
    optional(lookup, name).with_context(|| format!("{name} must be set for the Feishu adapter"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup(entries: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let entries = entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>();
        move |name: &str| entries.get(name).cloned()
    }

    #[test]
    fn defaults_apply_to_the_optional_settings() {
        let config = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
            ("FEISHU_VERIFICATION_TOKEN", "verify"),
        ]))
        .expect("config");
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(config.api_base, DEFAULT_API_BASE);
        assert_eq!(config.verification_token.as_deref(), Some("verify"));
        assert_eq!(config.encrypt_key, None);
        assert_eq!(config.instance, DEFAULT_INSTANCE);
        assert_eq!(config.bot_open_id, None);
    }

    #[test]
    fn required_credentials_must_be_set() {
        let error =
            FeishuConfig::from_lookup(lookup(&[("FEISHU_APP_SECRET", "secret")])).expect_err("id");
        assert!(error.to_string().contains("FEISHU_APP_ID"));

        let error = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "  "),
        ]))
        .expect_err("secret");
        assert!(error.to_string().contains("FEISHU_APP_SECRET"));
    }

    #[test]
    fn optional_settings_are_read_and_trimmed() {
        let config = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
            ("FEISHU_VERIFICATION_TOKEN", " token "),
            ("FEISHU_ENCRYPT_KEY", "key"),
            ("FEISHU_LISTEN", "0.0.0.0:9000"),
            ("FEISHU_API_BASE", "https://open.larksuite.com/"),
            ("FEISHU_INSTANCE", " lark-eu "),
            ("FEISHU_BOT_OPEN_ID", "ou_bot"),
        ]))
        .expect("config");
        assert_eq!(config.verification_token.as_deref(), Some("token"));
        assert_eq!(config.encrypt_key.as_deref(), Some("key"));
        assert_eq!(config.listen.to_string(), "0.0.0.0:9000");
        assert_eq!(config.api_base, "https://open.larksuite.com");
        assert_eq!(config.instance, "lark-eu");
        assert_eq!(config.bot_open_id.as_deref(), Some("ou_bot"));
    }

    #[test]
    fn blank_optional_settings_are_absent() {
        let config = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
            ("FEISHU_VERIFICATION_TOKEN", " "),
            ("FEISHU_ENCRYPT_KEY", "key"),
        ]))
        .expect("config");
        assert_eq!(config.verification_token, None);
        assert_eq!(config.encrypt_key.as_deref(), Some("key"));
    }

    #[test]
    fn callbacks_require_authentication() {
        let error = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
        ]))
        .expect_err("unauthenticated callbacks");
        assert!(error.to_string().contains("FEISHU_VERIFICATION_TOKEN"));
    }

    #[test]
    fn plaintext_remote_api_bases_are_rejected() {
        let error = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
            ("FEISHU_VERIFICATION_TOKEN", "verify"),
            ("FEISHU_API_BASE", "http://open.feishu.cn"),
        ]))
        .expect_err("plaintext remote API");
        assert!(error.to_string().contains("https"));
    }

    #[test]
    fn an_unparseable_listen_address_is_rejected() {
        let error = FeishuConfig::from_lookup(lookup(&[
            ("FEISHU_APP_ID", "cli_1"),
            ("FEISHU_APP_SECRET", "secret"),
            ("FEISHU_VERIFICATION_TOKEN", "verify"),
            ("FEISHU_LISTEN", "localhost:8090"),
        ]))
        .expect_err("listen");
        assert!(error.to_string().contains("FEISHU_LISTEN"));
    }
}
