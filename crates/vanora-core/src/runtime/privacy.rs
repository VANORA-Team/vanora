//! Multi-user privacy guardrails: hard-denied secret paths, shell environment
//! sanitization, and defense-in-depth secret redaction.

use std::{
    borrow::Cow,
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, RwLock},
};

use regex::Regex;
use serde_json::Value;

/// Placeholder replacing detected credentials in redacted outputs.
pub const REDACTED_PLACEHOLDER: &str = "[redacted]";

/// Minimum length for a literal secret registered in [`SecretRedactor`] so
/// short tokens or test values cannot corrupt ordinary prose.
const MIN_LITERAL_SECRET_LEN: usize = 8;

/// Defense-in-depth redactor for credentials, private keys, and host secrets.
#[derive(Default)]
pub struct SecretRedactor {
    literals: RwLock<Vec<String>>,
}

impl std::fmt::Debug for SecretRedactor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SecretRedactor")
            .finish_non_exhaustive()
    }
}

impl SecretRedactor {
    /// Create a redactor with built-in credential patterns and no literal keys.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a redactor seeded with known host environment secrets (such as
    /// `VANORA_SERVER_TOKEN` and provider API keys).
    pub fn with_host_env_secrets() -> Self {
        let redactor = Self::new();
        for (key, value) in std::env::vars() {
            if is_sensitive_env_key(&key) {
                redactor.register_secret(&value);
            }
        }
        redactor
    }

    /// Register a literal secret value to scrub whenever it appears verbatim.
    pub fn register_secret(&self, secret: &str) {
        let trimmed = secret.trim();
        if trimmed.len() < MIN_LITERAL_SECRET_LEN {
            return;
        }
        let mut literals = self
            .literals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !literals.iter().any(|existing| existing == trimmed) {
            literals.push(trimmed.to_owned());
            // Scrub longer secrets first so prefixes do not leave fragments behind.
            literals.sort_by_key(|item| std::cmp::Reverse(item.len()));
        }
    }

    /// Scrub recognized secret patterns and registered literals from `text`.
    pub fn redact_text(&self, text: &str) -> String {
        let literals = self
            .literals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        redact_with_literals(text, &literals)
    }

    /// Recursively scrub strings inside a JSON value (for example tool input
    /// previews or structured details broadcast to a shared session).
    pub fn redact_json_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                let scrubbed = self.redact_text(text);
                if scrubbed != *text {
                    *text = scrubbed;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            Value::Object(map) => {
                for (key, entry) in map.iter_mut() {
                    if is_sensitive_env_key(key) && entry.is_string() {
                        *entry = Value::String(REDACTED_PLACEHOLDER.to_owned());
                    } else {
                        self.redact_json_value(entry);
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
}

/// Scrub recognizable credentials from `text`, plus an optional literal `key`.
///
/// Shared by multi-user output redaction and public session sharing.
pub(crate) fn redact_text_with_key(text: &str, key: &str) -> String {
    if key.is_empty() {
        redact_with_literals(text, &[])
    } else {
        let literals = [key.to_owned()];
        redact_with_literals(text, &literals)
    }
}

fn redact_with_literals(text: &str, literals: &[String]) -> String {
    static SECRETS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)(https?://)[^\s/@]+:[^\s/@]+@|"#,
            r#"((?:bearer\s+|[\w.-]*(?:api[_-]?key|token|secret|password|credential)[\w.-]*["']?\s*[:=]\s*))(?:\"[^"\r\n]+\"|'[^'\r\n]+'|[^\s,}\]&#]+)|"#,
            r#"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----|"#,
            r#"\b(?:sk-[\w-]{8,}|gh[pousr]_\w{12,}|github_pat_\w{12,}|AIza[0-9A-Za-z_-]{30,}|AKIA[0-9A-Z]{16}|xox[baprs]-[0-9A-Za-z-]{10,}|vgr_[0-9a-fA-F]{32,}|vlan_[0-9a-fA-F]{32,}|eyJ[\w-]+\.[\w-]+\.[\w-]+)\b"#
        ))
        .expect("valid secret redaction pattern")
    });

    let mut current = Cow::Borrowed(text);
    for secret in literals {
        if !secret.is_empty() && current.contains(secret.as_str()) {
            current = Cow::Owned(current.replace(secret.as_str(), REDACTED_PLACEHOLDER));
        }
    }

    SECRETS
        .replace_all(&current, |parts: &regex::Captures<'_>| {
            if let Some(scheme) = parts.get(1) {
                format!("{}{REDACTED_PLACEHOLDER}@", scheme.as_str())
            } else {
                format!(
                    "{}{REDACTED_PLACEHOLDER}",
                    parts.get(2).map_or("", |part| part.as_str())
                )
            }
        })
        .into_owned()
}

/// Whether an environment variable name is likely to carry host credentials,
/// provider API keys, or Vanora server tokens.
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "VANORA_SERVER_TOKEN"
            | "VANORA_API_KEY"
            | "VANORA_RELAY_SELF_TOKEN"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "GOOGLE_API_KEY"
            | "GOOGLE_CLOUD_API_KEY"
            | "GEMINI_API_KEY"
            | "GH_TOKEN"
            | "GITHUB_TOKEN"
            | "NPM_TOKEN"
            | "CARGO_REGISTRY_TOKEN"
            | "DOCKER_PASSWORD"
            | "KUBECONFIG"
            | "SSH_AUTH_SOCK"
    ) {
        return true;
    }
    if upper.starts_with("AWS_")
        || upper.starts_with("ANTHROPIC_")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("AZURE_OPENAI_")
        || upper.starts_with("CLOUDFLARE_")
        || upper.starts_with("MISTRAL_")
        || upper.starts_with("XAI_")
        || upper.starts_with("OPENROUTER_")
        || (upper.starts_with("VANORA_") && upper.ends_with("_TOKEN"))
    {
        return true;
    }
    upper.contains("API_KEY")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("ACCESS_KEY")
        || upper.contains("CREDENTIAL")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_AUTH")
}

/// Names of currently set environment variables that must be stripped before
/// running shell commands in a multi-user session.
pub(crate) fn sensitive_host_env_keys() -> Vec<OsString> {
    std::env::vars_os()
        .filter_map(|(key, _)| {
            let name = key.to_string_lossy();
            is_sensitive_env_key(&name).then_some(key)
        })
        .collect()
}

/// Strip sensitive host credentials from a Tokio child command.
pub(crate) fn strip_sensitive_env(command: &mut tokio::process::Command) {
    for key in sensitive_host_env_keys() {
        command.env_remove(key);
    }
}

/// Strip sensitive host credentials from a PTY command builder.
pub(crate) fn strip_sensitive_pty_env(command: &mut portable_pty::CommandBuilder) {
    for key in sensitive_host_env_keys() {
        command.env_remove(key);
    }
}

/// Whether `path` targets a host privacy or credential location that must be
/// hard-denied in multi-user sessions without offering an approval bypass.
pub fn is_privacy_protected_path(path: &Path) -> bool {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let vanora_dir =
        crate::runtime::explicit_agent_dir().or_else(|| home.as_ref().map(|h| h.join(".vanora")));
    is_privacy_protected_path_with_roots(path, home.as_deref(), vanora_dir.as_deref())
}

/// Testable core of [`is_privacy_protected_path`] with explicit home and
/// Vanora config roots.
pub(crate) fn is_privacy_protected_path_with_roots(
    path: &Path,
    home: Option<&Path>,
    vanora_dir: Option<&Path>,
) -> bool {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix('@').unwrap_or(&raw);
    let expanded = expand_tilde(stripped, home);

    if matches_privacy_rules(&expanded, home, vanora_dir) {
        return true;
    }

    // Check canonicalized targets (and canonicalized ancestors for non-existent
    // files) so symlinks inside the workspace cannot escape into secret files.
    if let Some(resolved) = canonicalize_best_effort(&expanded) {
        let canonical_home = home.and_then(canonicalize_best_effort);
        let canonical_vanora = vanora_dir.and_then(canonicalize_best_effort);
        if matches_privacy_rules(
            &resolved,
            canonical_home.as_deref().or(home),
            canonical_vanora.as_deref().or(vanora_dir),
        ) {
            return true;
        }
    }
    false
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if raw == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub(crate) fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = dunce::canonicalize(path) {
        return Some(canonical);
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if !parent.as_os_str().is_empty()
            && let Ok(mut canonical) = dunce::canonicalize(parent)
        {
            for part in suffix.into_iter().rev() {
                canonical.push(part);
            }
            return Some(canonical);
        }
        cursor = parent;
    }
    None
}

fn matches_privacy_rules(path: &Path, home: Option<&Path>, vanora_dir: Option<&Path>) -> bool {
    if crate::runtime::permissions::is_protected_path(path) {
        return true;
    }

    if let Some(vanora_dir) = vanora_dir
        && path_starts_with(path, vanora_dir)
    {
        return true;
    }

    if let Some(home) = home {
        const HOME_SECRET_PATHS: &[&str] = &[
            ".vanora",
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".azure",
            ".config/gh",
            ".config/gcloud",
            ".docker/config.json",
            ".npmrc",
            ".pypirc",
            ".netrc",
            ".git-credentials",
            ".cargo/credentials",
            ".cargo/credentials.toml",
        ];
        for relative in HOME_SECRET_PATHS {
            if path_starts_with(path, &home.join(relative)) {
                return true;
            }
        }
    }

    let components: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();

    if components
        .iter()
        .any(|part| matches!(part.as_str(), ".ssh" | ".aws" | ".gnupg" | ".kube"))
    {
        return true;
    }

    let Some(file_name) = components.last().map(String::as_str) else {
        return false;
    };

    if is_secret_env_file(file_name) {
        return true;
    }

    matches!(
        file_name,
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".git-credentials"
    ) || file_name.ends_with(".pem")
        || file_name.ends_with(".key")
        || file_name.ends_with(".p12")
        || file_name.ends_with(".pfx")
}

fn is_secret_env_file(lower_name: &str) -> bool {
    if lower_name == ".env" {
        return true;
    }
    if let Some(suffix) = lower_name.strip_prefix(".env.") {
        return !matches!(suffix, "example" | "sample" | "template" | "dist");
    }
    false
}

fn path_starts_with(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let left = path.to_string_lossy().to_ascii_lowercase();
        let right = root.to_string_lossy().to_ascii_lowercase();
        left == right
            || left
                .strip_prefix(&right)
                .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_paths_hard_deny_secrets_and_allow_env_examples() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let vanora = home.join(".vanora");
        let workspace = temp.path().join("repo");
        std::fs::create_dir_all(&vanora).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(vanora.join("auth.json"), "{}").unwrap();

        for blocked in [
            vanora.join("auth.json"),
            vanora.join("grants.sqlite"),
            home.join(".ssh/id_rsa"),
            home.join(".aws/credentials"),
            home.join(".config/gh/hosts.yml"),
            home.join(".cargo/credentials.toml"),
            workspace.join(".env"),
            workspace.join(".env.local"),
            workspace.join(".env.production"),
            workspace.join("tls/server.key"),
            workspace.join("certs/private.pem"),
            PathBuf::from("~/.vanora/auth.json"),
            PathBuf::from("@.env.local"),
        ] {
            assert!(
                is_privacy_protected_path_with_roots(&blocked, Some(&home), Some(&vanora)),
                "expected {} to be privacy-protected",
                blocked.display()
            );
        }

        for allowed in [
            workspace.join("src/lib.rs"),
            workspace.join(".env.example"),
            workspace.join(".env.sample"),
            workspace.join(".env.template"),
            workspace.join("README.md"),
        ] {
            assert!(
                !is_privacy_protected_path_with_roots(&allowed, Some(&home), Some(&vanora)),
                "expected {} to be allowed",
                allowed.display()
            );
        }

        #[cfg(unix)]
        {
            let link = workspace.join("innocent.txt");
            std::os::unix::fs::symlink(vanora.join("auth.json"), &link).unwrap();
            assert!(
                is_privacy_protected_path_with_roots(&link, Some(&home), Some(&vanora)),
                "symlink into ~/.vanora/auth.json must be rejected"
            );
        }
    }

    #[test]
    fn sensitive_env_keys_are_identified_precisely() {
        for key in [
            "VANORA_SERVER_TOKEN",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GH_TOKEN",
            "CUSTOM_SERVICE_SECRET",
            "DB_PASSWORD",
        ] {
            assert!(is_sensitive_env_key(key), "expected {key} to be sensitive");
        }
        for key in ["PATH", "HOME", "LANG", "TERM", "RUST_LOG", "EDITOR"] {
            assert!(!is_sensitive_env_key(key), "expected {key} to be safe");
        }
    }

    #[test]
    fn secret_redactor_scrubs_patterns_and_registered_literals() {
        let redactor = SecretRedactor::new();
        redactor.register_secret("my-custom-host-secret-987654");

        let text = "key=sk-ant-api03-abcdef1234567890 grant=vgr_0123456789abcdef0123456789abcdef raw=my-custom-host-secret-987654";
        let scrubbed = redactor.redact_text(text);
        assert!(!scrubbed.contains("sk-ant-api03"));
        assert!(!scrubbed.contains("vgr_0123456789"));
        assert!(!scrubbed.contains("my-custom-host-secret-987654"));
        assert!(scrubbed.contains(REDACTED_PLACEHOLDER));

        let mut payload = serde_json::json!({
            "command": "echo sk-proj-1234567890abcdef",
            "api_key": "plain-secret-value",
            "safe": "hello world"
        });
        redactor.redact_json_value(&mut payload);
        assert_eq!(payload["api_key"], REDACTED_PLACEHOLDER);
        assert_eq!(payload["safe"], "hello world");
        assert!(!payload["command"].as_str().unwrap().contains("sk-proj-"));
    }
}
