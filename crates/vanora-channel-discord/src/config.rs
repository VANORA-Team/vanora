//! Adapter configuration read from the environment.

use anyhow::{Context, Result, bail};
use reqwest::Url;

/// The Discord REST base used when `DISCORD_API_BASE` is absent.
pub const DEFAULT_API_BASE: &str = "https://discord.com/api/v10";
/// The adapter instance name used when `DISCORD_INSTANCE` is absent.
pub const DEFAULT_INSTANCE: &str = "discord";

/// Everything the adapter needs before it can talk to Discord.
#[derive(Clone, Debug, PartialEq)]
pub struct DiscordConfig {
    pub token: String,
    pub api_base: String,
    /// Websocket gateway override; when absent the adapter asks `/gateway/bot`.
    pub gateway_url: Option<String>,
    pub instance: String,
}

impl DiscordConfig {
    /// Read the configuration from the process environment.
    pub fn from_env() -> Result<Self> {
        Self::resolve(|key| std::env::var(key).ok())
    }

    /// Resolve the configuration from any environment-like lookup.
    pub fn resolve(read: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let token = value(&read, "DISCORD_BOT_TOKEN")
            .context("DISCORD_BOT_TOKEN is required to run the discord adapter")?;
        let api_base =
            value(&read, "DISCORD_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
        validate_url("DISCORD_API_BASE", &api_base, &["http", "https"])?;
        let gateway_url = value(&read, "DISCORD_GATEWAY_URL");
        if let Some(url) = &gateway_url {
            validate_url("DISCORD_GATEWAY_URL", url, &["ws", "wss"])?;
        }
        let instance =
            value(&read, "DISCORD_INSTANCE").unwrap_or_else(|| DEFAULT_INSTANCE.to_owned());
        Ok(Self {
            token,
            api_base: api_base.trim_end_matches('/').to_owned(),
            gateway_url,
            instance,
        })
    }
}

fn value(read: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    read(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn validate_url(key: &str, value: &str, schemes: &[&str]) -> Result<()> {
    let url = Url::parse(value).with_context(|| format!("parse {key}"))?;
    if !schemes.contains(&url.scheme()) {
        bail!("{key} must use one of {schemes:?}, not {:?}", url.scheme());
    }
    if matches!(url.scheme(), "http" | "ws") && !url.host_str().is_some_and(is_loopback_host) {
        bail!("{key} must use https/wss for a non-loopback host");
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn resolve(entries: &[(&str, &str)]) -> Result<DiscordConfig> {
        let entries: BTreeMap<String, String> = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        DiscordConfig::resolve(|key| entries.get(key).cloned())
    }

    #[test]
    fn bot_token_is_required() {
        let error = resolve(&[]).expect_err("token must be required");
        assert!(error.to_string().contains("DISCORD_BOT_TOKEN"));
    }

    #[test]
    fn defaults_are_used_for_optional_settings() {
        let config = resolve(&[("DISCORD_BOT_TOKEN", "secret")]).expect("config");
        assert_eq!(config.token, "secret");
        assert_eq!(config.api_base, DEFAULT_API_BASE);
        assert_eq!(config.gateway_url, None);
        assert_eq!(config.instance, DEFAULT_INSTANCE);
    }

    #[test]
    fn overrides_are_taken_from_the_environment() {
        let config = resolve(&[
            ("DISCORD_BOT_TOKEN", "  secret  "),
            ("DISCORD_API_BASE", "http://127.0.0.1:8080/api/v10/"),
            ("DISCORD_GATEWAY_URL", "ws://127.0.0.1:8081"),
            ("DISCORD_INSTANCE", "discord-home"),
        ])
        .expect("config");
        assert_eq!(config.token, "secret");
        assert_eq!(config.api_base, "http://127.0.0.1:8080/api/v10");
        assert_eq!(config.gateway_url.as_deref(), Some("ws://127.0.0.1:8081"));
        assert_eq!(config.instance, "discord-home");
    }

    #[test]
    fn a_gateway_override_must_be_a_websocket_url() {
        let error = resolve(&[
            ("DISCORD_BOT_TOKEN", "secret"),
            ("DISCORD_GATEWAY_URL", "https://discord.com"),
        ])
        .expect_err("scheme must be rejected");
        assert!(error.to_string().contains("DISCORD_GATEWAY_URL"));
    }

    #[test]
    fn plaintext_remote_endpoints_are_rejected() {
        let error = resolve(&[
            ("DISCORD_BOT_TOKEN", "token"),
            ("DISCORD_API_BASE", "http://discord.com/api/v10"),
        ])
        .expect_err("plaintext remote API");
        assert!(error.to_string().contains("https"));

        let plaintext_gateway = format!("{}://gateway.discord.gg", "ws");
        let error = resolve(&[
            ("DISCORD_BOT_TOKEN", "token"),
            ("DISCORD_GATEWAY_URL", plaintext_gateway.as_str()),
        ])
        .expect_err("plaintext remote gateway");
        assert!(error.to_string().contains("https"));
    }
}
