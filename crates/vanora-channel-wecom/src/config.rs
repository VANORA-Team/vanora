//! Environment configuration for the WeCom adapter.

use std::env;

use anyhow::{Context, Result, bail};
use reqwest::Url;

/// Default callback listener address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8091";
/// Default WeCom REST API origin.
pub const DEFAULT_API_BASE: &str = "https://qyapi.weixin.qq.com";
/// The adapter instance name used when `WECOM_INSTANCE` is absent.
pub const DEFAULT_INSTANCE: &str = "wecom";

/// The credentials and endpoints the adapter needs.
#[derive(Clone, Debug)]
pub struct Config {
    /// Adapter instance name, unique within one bridge.
    pub instance: String,
    pub corp_id: String,
    pub corp_secret: String,
    pub agent_id: i64,
    pub token: String,
    pub encoding_aes_key: String,
    pub listen: String,
    pub api_base: String,
}

impl Config {
    /// Read the adapter configuration from the process environment.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Result<Self> {
        let corp_id = required(&mut lookup, "WECOM_CORP_ID")?;
        let corp_secret = required(&mut lookup, "WECOM_CORP_SECRET")?;
        let agent_id = required(&mut lookup, "WECOM_AGENT_ID")?
            .parse::<i64>()
            .context("WECOM_AGENT_ID must be an integer")?;
        let token = required(&mut lookup, "WECOM_TOKEN")?;
        let encoding_aes_key = required(&mut lookup, "WECOM_ENCODING_AES_KEY")?;
        let listen = optional(&mut lookup, "WECOM_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
        let api_base =
            optional(&mut lookup, "WECOM_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.into());
        validate_api_base(&api_base)?;
        let instance =
            optional(&mut lookup, "WECOM_INSTANCE").unwrap_or_else(|| DEFAULT_INSTANCE.into());
        Ok(Self {
            instance,
            corp_id,
            corp_secret,
            agent_id,
            token,
            encoding_aes_key,
            listen,
            api_base: api_base.trim_end_matches('/').to_owned(),
        })
    }
}

fn validate_api_base(api_base: &str) -> Result<()> {
    let url = Url::parse(api_base).context("parse WECOM_API_BASE")?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if url.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!("WECOM_API_BASE must use https for a non-loopback host"),
        scheme => bail!("WECOM_API_BASE must use http or https, not {scheme:?}"),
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

fn required(lookup: &mut impl FnMut(&str) -> Option<String>, name: &str) -> Result<String> {
    optional(lookup, name).with_context(|| format!("{name} is required"))
}

fn optional(lookup: &mut impl FnMut(&str) -> Option<String>, name: &str) -> Option<String> {
    lookup(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Result<Config> {
        let values: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        Config::from_lookup(|name| values.get(name).cloned())
    }

    fn required_pairs() -> Vec<(&'static str, &'static str)> {
        vec![
            ("WECOM_CORP_ID", "ww-corp"),
            ("WECOM_CORP_SECRET", "secret"),
            ("WECOM_AGENT_ID", "1000002"),
            ("WECOM_TOKEN", "callback-token"),
            ("WECOM_ENCODING_AES_KEY", "encoding-key"),
        ]
    }

    #[test]
    fn optional_endpoints_use_their_defaults() {
        let config = config(&required_pairs()).expect("valid config");
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.api_base, DEFAULT_API_BASE);
        assert_eq!(config.instance, DEFAULT_INSTANCE);
        assert_eq!(config.agent_id, 1000002);
    }

    #[test]
    fn explicit_endpoints_override_the_defaults() {
        let mut pairs = required_pairs();
        pairs.push(("WECOM_LISTEN", "0.0.0.0:9000"));
        pairs.push(("WECOM_API_BASE", "http://127.0.0.1:8080/"));
        pairs.push(("WECOM_INSTANCE", "wecom-sales"));
        let config = config(&pairs).expect("valid config");
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.api_base, "http://127.0.0.1:8080");
        assert_eq!(config.instance, "wecom-sales");
    }

    #[test]
    fn a_missing_credential_names_the_variable() {
        let pairs: Vec<_> = required_pairs()
            .into_iter()
            .filter(|(name, _)| *name != "WECOM_TOKEN")
            .collect();
        let error = config(&pairs).expect_err("missing token");
        assert!(error.to_string().contains("WECOM_TOKEN"));
    }

    #[test]
    fn the_agent_id_must_be_numeric() {
        let mut pairs = required_pairs();
        pairs.retain(|(name, _)| *name != "WECOM_AGENT_ID");
        pairs.push(("WECOM_AGENT_ID", "agent"));
        let error = config(&pairs).expect_err("non-numeric agent id");
        assert!(error.to_string().contains("integer"));
    }
}
