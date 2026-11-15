//! Read-only access to credentials produced by Pi's existing login flow.
//!
//! Login stays owned by Pi. Vanora reads the same `auth.json` so a user does
//! not need to enter the provider key a second time.

use std::{
    env, fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const PI_AGENT_DIR_ENV: &str = "PI_CODING_AGENT_DIR";
const OAUTH_REFRESH_WINDOW_MS: u128 = 5 * 60 * 1000;

/// Read the active credential token for a provider from Pi's `auth.json`.
///
/// API-key entries support literal keys and environment-variable templates.
/// OAuth entries yield their access token while it remains outside Pi's
/// five-minute refresh window. Refresh itself is provider-specific and is
/// handled separately from reading the credential file.
pub fn read_pi_credential_token(provider_id: &str) -> Result<Option<String>> {
    let path = pi_auth_path()?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Pi credentials at {}", path.display()));
        }
    };
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    let data: Value = serde_json::from_str(contents)
        .with_context(|| format!("parse Pi credentials at {}", path.display()))?;
    let credentials = data
        .as_object()
        .with_context(|| format!("Pi credentials at {} must be a JSON object", path.display()))?;
    let Some(credential) = credentials.get(provider_id) else {
        return Ok(None);
    };
    let credential = credential.as_object().with_context(|| {
        format!("Pi credential for provider {provider_id:?} must be a JSON object")
    })?;
    let credential_type = credential
        .get("type")
        .and_then(Value::as_str)
        .with_context(|| format!("Pi credential for provider {provider_id:?} has no type"))?;

    match credential_type {
        "api_key" => {
            let Some(key) = credential.get("key") else {
                return Ok(None);
            };
            let key = key.as_str().with_context(|| {
                format!("Pi API-key credential for provider {provider_id:?} has a non-string key")
            })?;
            resolve_config_value(key, credential.get("env"))
                .with_context(|| format!("resolve Pi API key for provider {provider_id:?}"))
        }
        "oauth" => {
            credential
                .get("refresh")
                .and_then(Value::as_str)
                .filter(|refresh| !refresh.is_empty())
                .with_context(|| {
                    format!("Pi OAuth credential for provider {provider_id:?} has no refresh token")
                })?;
            let access = credential
                .get("access")
                .and_then(Value::as_str)
                .filter(|access| !access.is_empty())
                .with_context(|| {
                    format!("Pi OAuth credential for provider {provider_id:?} has no access token")
                })?;
            let expires = credential
                .get("expires")
                .and_then(Value::as_u64)
                .with_context(|| {
                    format!("Pi OAuth credential for provider {provider_id:?} has invalid expiry")
                })? as u128;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("read system clock for Pi OAuth credential")?
                .as_millis();
            if expires <= now.saturating_add(OAUTH_REFRESH_WINDOW_MS) {
                bail!(
                    "Pi OAuth credential for provider {provider_id:?} needs refresh; provider refresh is not wired yet"
                );
            }
            Ok(Some(access.to_owned()))
        }
        other => bail!("unsupported Pi credential type {other:?} for provider {provider_id:?}"),
    }
}

fn pi_auth_path() -> Result<PathBuf> {
    if let Some(directory) = env::var_os(PI_AGENT_DIR_ENV).filter(|value| !value.is_empty()) {
        return Ok(expand_home(PathBuf::from(directory)).join("auth.json"));
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .context("cannot locate Pi credentials: HOME and USERPROFILE are unset")?;
    Ok(PathBuf::from(home)
        .join(".pi")
        .join("agent")
        .join("auth.json"))
}

fn expand_home(path: PathBuf) -> PathBuf {
    let Some(path_text) = path.to_str() else {
        return path;
    };
    if path_text == "~" {
        return home_directory().map_or(path.clone(), PathBuf::from);
    }
    if let Some(suffix) = path_text.strip_prefix("~/") {
        return home_directory().map_or(path.clone(), |home| PathBuf::from(home).join(suffix));
    }
    path
}

fn home_directory() -> Option<String> {
    env::var("HOME")
        .ok()
        .or_else(|| env::var("USERPROFILE").ok())
}

fn resolve_config_value(key: &str, scoped_env: Option<&Value>) -> Result<Option<String>> {
    if key.starts_with('!') {
        bail!("command-backed Pi API keys are not evaluated by Vanora")
    }
    let scoped_env = scoped_env.and_then(Value::as_object);
    let mut result = String::with_capacity(key.len());
    let bytes = key.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            let next = key[index..]
                .chars()
                .next()
                .expect("index is on a UTF-8 boundary");
            result.push(next);
            index += next.len_utf8();
            continue;
        }

        let Some(next) = bytes.get(index + 1).copied() else {
            result.push('$');
            break;
        };
        if matches!(next, b'$' | b'!') {
            result.push(next as char);
            index += 2;
            continue;
        }

        let (name_start, name_end, end_index) = if next == b'{' {
            let relative_end = key[index + 2..].find('}');
            let Some(relative_end) = relative_end else {
                result.push('$');
                index += 1;
                continue;
            };
            let name_start = index + 2;
            let name_end = name_start + relative_end;
            (name_start, name_end, name_end + 1)
        } else if is_env_name_start(next) {
            let mut end = index + 1;
            while bytes.get(end).copied().is_some_and(is_env_name_continue) {
                end += 1;
            }
            (index + 1, end, end)
        } else {
            result.push('$');
            index += 1;
            continue;
        };

        let name = &key[name_start..name_end];
        if !valid_env_name(name) {
            result.push_str(&key[index..end_index]);
            index = end_index;
            continue;
        }
        let value = scoped_env
            .and_then(|values| values.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| env::var(name).ok());
        let Some(value) = value else {
            return Ok(None);
        };
        result.push_str(&value);
        index = end_index;
    }
    Ok((!result.is_empty()).then_some(result))
}

fn is_env_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_env_name_continue(byte: u8) -> bool {
    is_env_name_start(byte) || byte.is_ascii_digit()
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().copied().is_some_and(is_env_name_start)
        && bytes.iter().copied().all(is_env_name_continue)
}
