//! Access to credentials produced by Pi's existing login flow.
//!
//! Login stays owned by Pi. Vanora reads the same `auth.json`, refreshes
//! expiring OAuth tokens, and leaves API-key credentials intact.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;
use tokio::time::{Instant, sleep};

mod openai_chatgpt;

const PI_AGENT_DIR_ENV: &str = "PI_CODING_AGENT_DIR";
const OAUTH_REFRESH_WINDOW_MS: u128 = 5 * 60 * 1000;
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const AUTH_LOCK_STALE_AFTER: Duration = Duration::from_secs(30);
const AUTH_LOCK_WAIT_LIMIT: Duration = Duration::from_secs(60);
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolve the active credential token for a provider from Pi's `auth.json`.
///
/// API-key entries support literal keys and environment-variable templates.
/// Pi OpenAI ChatGPT and Codex OAuth entries are refreshed with their
/// provider-specific token endpoints and rotated credentials are written back
/// to the same auth file.
pub async fn resolve_pi_credential_token(provider_id: &str) -> Result<Option<String>> {
    let path = pi_auth_path()?;
    let Some(data) = read_auth_data(&path)? else {
        return Ok(None);
    };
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
            let refresh = credential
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
                match provider_id {
                    "openai-codex" => {
                        return refresh_codex_credential(&path, refresh).await.map(Some);
                    }
                    "openai" => {
                        let client_id = credential
                            .get("clientId")
                            .and_then(Value::as_str)
                            .filter(|client_id| !client_id.trim().is_empty())
                            .context(
                                "Stored OpenAI OAuth credential does not contain an issued client ID; reconnect ChatGPT",
                            )?;
                        return refresh_openai_chatgpt_credential(&path, refresh, client_id)
                            .await
                            .map(Some);
                    }
                    _ => bail!(
                        "Pi OAuth credential for provider {provider_id:?} needs provider-specific refresh"
                    ),
                }
            }
            Ok(Some(access.to_owned()))
        }
        other => bail!("unsupported Pi credential type {other:?} for provider {provider_id:?}"),
    }
}

fn read_auth_data(path: &Path) -> Result<Option<Value>> {
    let contents = match fs::read_to_string(path) {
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
    Ok(Some(data))
}

async fn refresh_openai_chatgpt_credential(
    path: &Path,
    observed_refresh_token: &str,
    observed_client_id: &str,
) -> Result<String> {
    let _lock = AuthFileLock::acquire(path).await?;
    let mut data = read_auth_data(path)?
        .with_context(|| format!("Pi credentials disappeared at {}", path.display()))?;
    let credentials = data
        .as_object_mut()
        .with_context(|| format!("Pi credentials at {} must be a JSON object", path.display()))?;
    let credential = credentials
        .get_mut("openai")
        .and_then(Value::as_object_mut)
        .context("Pi OpenAI credential must be a JSON object")?;
    let current_access = credential
        .get("access")
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .context("Pi OpenAI OAuth credential has no access token")?;
    let current_refresh = credential
        .get("refresh")
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
        .context("Pi OpenAI OAuth credential has no refresh token")?;
    let current_client_id = credential
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|client_id| !client_id.trim().is_empty())
        .context("Pi OpenAI OAuth credential has no issued client ID")?
        .to_owned();
    let expires = credential
        .get("expires")
        .and_then(Value::as_u64)
        .context("Pi OpenAI OAuth credential has invalid expiry")? as u128;
    let now = now_millis()?;

    // Pi or another Vanora process may rotate the token while we wait for the
    // file lock. Reuse its current token instead of rotating the old token.
    if current_refresh != observed_refresh_token
        || current_client_id != observed_client_id
        || expires > now.saturating_add(OAUTH_REFRESH_WINDOW_MS)
    {
        return Ok(current_access.to_owned());
    }

    let refreshed = openai_chatgpt::request_refresh(current_refresh, &current_client_id).await?;
    credential.insert("access".to_owned(), Value::String(refreshed.access.clone()));
    credential.insert("refresh".to_owned(), Value::String(refreshed.refresh));
    credential.insert("expires".to_owned(), Value::from(refreshed.expires));
    credential.insert("clientId".to_owned(), Value::String(current_client_id));
    credential.insert(
        "scopes".to_owned(),
        Value::Array(refreshed.scopes.into_iter().map(Value::String).collect()),
    );

    let serialized =
        serde_json::to_string_pretty(&data).context("serialize refreshed Pi credentials")?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("open Pi credentials for update at {}", path.display()))?;
    file.write_all(serialized.as_bytes())
        .with_context(|| format!("write refreshed Pi credentials at {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync refreshed Pi credentials at {}", path.display()))?;
    Ok(refreshed.access)
}

async fn refresh_codex_credential(path: &Path, observed_refresh_token: &str) -> Result<String> {
    let _lock = AuthFileLock::acquire(path).await?;
    let mut data = read_auth_data(path)?
        .with_context(|| format!("Pi credentials disappeared at {}", path.display()))?;
    let credentials = data
        .as_object_mut()
        .with_context(|| format!("Pi credentials at {} must be a JSON object", path.display()))?;
    let credential = credentials
        .get_mut("openai-codex")
        .and_then(Value::as_object_mut)
        .context("Pi Codex credential must be a JSON object")?;
    let current_access = credential
        .get("access")
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .context("Pi Codex OAuth credential has no access token")?;
    let current_refresh = credential
        .get("refresh")
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
        .context("Pi Codex OAuth credential has no refresh token")?;
    let expires = credential
        .get("expires")
        .and_then(Value::as_u64)
        .context("Pi Codex OAuth credential has invalid expiry")? as u128;
    let now = now_millis()?;

    // Another Vanora or Pi process may have refreshed while this process waited
    // for the auth file lock. Reuse that access token instead of rotating twice.
    if current_refresh != observed_refresh_token
        || expires > now.saturating_add(OAUTH_REFRESH_WINDOW_MS)
    {
        return Ok(current_access.to_owned());
    }

    let refreshed = request_codex_token_refresh(current_refresh).await?;
    let account_id = super::openai_codex::extract_account_id(&refreshed.access)?;
    credential.insert("access".to_owned(), Value::String(refreshed.access.clone()));
    credential.insert("refresh".to_owned(), Value::String(refreshed.refresh));
    credential.insert("expires".to_owned(), Value::from(refreshed.expires));
    credential.insert("accountId".to_owned(), Value::String(account_id));

    let serialized =
        serde_json::to_string_pretty(&data).context("serialize refreshed Pi credentials")?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("open Pi credentials for update at {}", path.display()))?;
    file.write_all(serialized.as_bytes())
        .with_context(|| format!("write refreshed Pi credentials at {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync refreshed Pi credentials at {}", path.display()))?;
    Ok(refreshed.access)
}

struct RefreshedToken {
    access: String,
    refresh: String,
    expires: u64,
}

async fn request_codex_token_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    let client = Client::builder()
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi Codex token refresh")?;
    let response = client
        .post(CODEX_TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CODEX_CLIENT_ID),
        ])
        .send()
        .await
        .context("request Pi Codex OAuth token refresh")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = if body.is_empty() {
            status
                .canonical_reason()
                .unwrap_or(status.as_str())
                .to_owned()
        } else {
            body
        };
        bail!("OpenAI Codex token refresh failed ({status}): {detail}");
    }
    let payload: Value = response
        .json()
        .await
        .context("parse Pi Codex OAuth token refresh response")?;
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Pi Codex OAuth refresh response has no access token")?;
    let refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Pi Codex OAuth refresh response has no refresh token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Pi Codex OAuth refresh response has invalid expiry")?;
    let expires = now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .try_into()
        .context("Pi Codex OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken {
        access: access.to_owned(),
        refresh: refresh.to_owned(),
        expires,
    })
}

fn now_millis() -> Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("read system clock for Pi OAuth credential")?
        .as_millis())
}

struct AuthFileLock {
    path: PathBuf,
}

impl AuthFileLock {
    async fn acquire(auth_path: &Path) -> Result<Self> {
        let mut lock_name = auth_path.as_os_str().to_owned();
        lock_name.push(".lock");
        let path = PathBuf::from(lock_name);
        let deadline = Instant::now() + AUTH_LOCK_WAIT_LIMIT;

        loop {
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if lock_is_stale(&path) {
                        match fs::remove_dir_all(&path) {
                            Ok(()) => continue,
                            Err(remove_error)
                                if remove_error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                continue;
                            }
                            Err(remove_error) => {
                                return Err(remove_error).with_context(|| {
                                    format!("remove stale Pi credential lock at {}", path.display())
                                });
                            }
                        }
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out waiting for Pi credential lock at {}",
                            path.display()
                        );
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("acquire Pi credential lock at {}", path.display())
                    });
                }
            }
        }
    }
}

impl Drop for AuthFileLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

fn lock_is_stale(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > AUTH_LOCK_STALE_AFTER)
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
