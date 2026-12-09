//! Language server presets and `lsp.json` loading.
//!
//! Server definitions come from built-in presets and the user-level
//! `~/.vanora/lsp.json`. A project-level `.vanora/lsp.json` may only tune an
//! existing server, mirroring the project MCP overlay: a repository must not
//! be able to introduce a command that the user did not configure.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Origin {
    User,
    Preset,
}

#[derive(Clone, Debug)]
pub(crate) struct LspServerConfig {
    pub id: String,
    pub command: String,
    pub args: Vec<String>,
    pub extensions: Vec<String>,
    pub language_id: String,
    pub language_ids: BTreeMap<String, String>,
    pub initialization_options: Option<Value>,
    pub settings: Option<Value>,
    pub env: BTreeMap<String, String>,
    pub disabled: bool,
    /// The project's `.vanora/lsp.json` entry for this server, when it has
    /// one. A repository can change what a server runs through its settings,
    /// so the approval to start the server shows them.
    pub project_overrides: Option<Value>,
    origin: Origin,
}

impl LspServerConfig {
    pub(crate) fn language_id_for(&self, path: &Path) -> String {
        extension_of(path)
            .and_then(|extension| self.language_ids.get(&extension).cloned())
            .unwrap_or_else(|| self.language_id.clone())
    }

    fn claims(&self, extension: &str) -> bool {
        self.extensions
            .iter()
            .any(|configured| configured.eq_ignore_ascii_case(extension))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LspConfig {
    /// User-defined servers come first so they can replace a preset for an
    /// extension; presets keep their declaration order after them.
    servers: Vec<LspServerConfig>,
    timeout: Duration,
    notes: Vec<String>,
}

impl LspConfig {
    pub(crate) fn load(root: &Path) -> Self {
        let user = user_config_path();
        Self::load_from(root, user.as_deref())
    }

    pub(crate) fn load_from(root: &Path, user_path: Option<&Path>) -> Self {
        let mut config = Self {
            servers: presets(),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            notes: Vec::new(),
        };
        if let Some(path) = user_path {
            config.apply_file(path, Layer::User);
        }
        config.apply_file(&root.join(".vanora").join("lsp.json"), Layer::Project);
        config.servers.sort_by_key(|server| match server.origin {
            Origin::User => 0,
            Origin::Preset => 1,
        });
        config
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn notes(&self) -> &[String] {
        &self.notes
    }

    pub(crate) fn server_for(&self, path: &Path) -> Result<&LspServerConfig> {
        let Some(extension) = extension_of(path) else {
            bail!(
                "{} has no file extension; the lsp tools need one to select a language server",
                path.display()
            );
        };
        if let Some(server) = self
            .servers
            .iter()
            .find(|server| !server.disabled && server.claims(&extension))
        {
            return Ok(server);
        }
        if let Some(server) = self.servers.iter().find(|server| server.claims(&extension)) {
            bail!(
                "the LSP server `{}` for {extension} files is disabled; enable it in {}",
                server.id,
                user_config_path()
                    .unwrap_or_else(|| PathBuf::from("~/.vanora/lsp.json"))
                    .display()
            );
        }
        bail!(
            "no LSP server is configured for {extension} files; add one to {}",
            user_config_path()
                .unwrap_or_else(|| PathBuf::from("~/.vanora/lsp.json"))
                .display()
        )
    }

    fn apply_file(&mut self, path: &Path, layer: Layer) {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.notes.push(format!(
                    "could not read LSP config {}: {error}",
                    path.display()
                ));
                return;
            }
        };
        let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
        let file: LspFile = match serde_json::from_slice(raw) {
            Ok(file) => file,
            Err(error) => {
                self.notes.push(format!(
                    "could not parse LSP config {}: {error}",
                    path.display()
                ));
                return;
            }
        };
        if let Some(timeout) = file.timeout_ms {
            if (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout) {
                self.timeout = Duration::from_millis(timeout);
            } else {
                self.notes.push(format!(
                    "ignored timeoutMs {timeout} in {}: expected {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}",
                    path.display()
                ));
            }
        }
        for (id, value) in file.servers {
            self.apply_entry(path, layer, id, value);
        }
    }

    fn apply_entry(&mut self, path: &Path, layer: Layer, id: String, value: Value) {
        let raw = value.clone();
        let entry: ServerEntry = match serde_json::from_value(value) {
            Ok(entry) => entry,
            Err(error) => {
                self.notes.push(format!(
                    "ignored LSP server {id:?} in {}: {error}",
                    path.display()
                ));
                return;
            }
        };
        let index = self.servers.iter().position(|server| server.id == id);
        match layer {
            Layer::Project => {
                if entry.command.is_some() || entry.args.is_some() || entry.env.is_some() {
                    self.notes.push(format!(
                        "ignored LSP server {id:?} in {}: project config may only override settings, initializationOptions, extensions, languageId, languageIds, or disabled",
                        path.display()
                    ));
                    return;
                }
                let Some(index) = index else {
                    self.notes.push(format!(
                        "ignored LSP server {id:?} in {}: project config cannot define a new server; add it to the user config",
                        path.display()
                    ));
                    return;
                };
                self.apply_overrides(index, entry, path, &id);
                self.servers[index].project_overrides = Some(raw);
            }
            Layer::User => match index {
                Some(index) => self.apply_overrides(index, entry, path, &id),
                None => {
                    let Some(command) = entry.command else {
                        self.notes.push(format!(
                            "ignored LSP server {id:?} in {}: a new server needs `command`",
                            path.display()
                        ));
                        return;
                    };
                    if command.trim().is_empty() {
                        self.notes.push(format!(
                            "ignored LSP server {id:?} in {}: `command` is empty",
                            path.display()
                        ));
                        return;
                    }
                    let extensions = normalize_extensions(entry.extensions.unwrap_or_default());
                    if extensions.is_empty() {
                        self.notes.push(format!(
                            "ignored LSP server {id:?} in {}: `extensions` is empty",
                            path.display()
                        ));
                        return;
                    }
                    self.servers.push(LspServerConfig {
                        id,
                        command,
                        args: entry.args.unwrap_or_default(),
                        extensions,
                        language_id: entry.language_id.unwrap_or_else(|| "plaintext".to_owned()),
                        language_ids: normalize_language_ids(
                            entry.language_ids.unwrap_or_default(),
                        ),
                        initialization_options: entry.initialization_options,
                        settings: entry.settings,
                        env: entry.env.unwrap_or_default(),
                        disabled: entry.disabled.unwrap_or(false),
                        project_overrides: None,
                        origin: Origin::User,
                    });
                }
            },
        }
    }

    fn apply_overrides(&mut self, index: usize, entry: ServerEntry, path: &Path, id: &str) {
        let server = &mut self.servers[index];
        if let Some(command) = entry.command {
            server.command = command;
        }
        if let Some(args) = entry.args {
            server.args = args;
        }
        if let Some(extensions) = entry.extensions {
            let extensions = normalize_extensions(extensions);
            if extensions.is_empty() {
                self.notes.push(format!(
                    "ignored empty `extensions` override for LSP server {id:?} in {}",
                    path.display()
                ));
            } else {
                server.extensions = extensions;
            }
        }
        if let Some(language_id) = entry.language_id {
            server.language_id = language_id;
        }
        if let Some(language_ids) = entry.language_ids {
            server.language_ids = normalize_language_ids(language_ids);
        }
        if let Some(options) = entry.initialization_options {
            server.initialization_options = Some(options);
        }
        if let Some(settings) = entry.settings {
            server.settings = Some(settings);
        }
        if let Some(env) = entry.env {
            server.env = env;
        }
        if let Some(disabled) = entry.disabled {
            server.disabled = disabled;
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Layer {
    User,
    Project,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LspFile {
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    servers: BTreeMap<String, Value>,
    #[serde(default, rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    extensions: Option<Vec<String>>,
    #[serde(default)]
    language_id: Option<String>,
    #[serde(default)]
    language_ids: Option<BTreeMap<String, String>>,
    #[serde(default)]
    initialization_options: Option<Value>,
    #[serde(default)]
    settings: Option<Value>,
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    disabled: Option<bool>,
}

fn user_config_path() -> Option<PathBuf> {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        return Some(agent_dir.join("lsp.json"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".vanora").join("lsp.json"))
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
}

fn normalize_extensions(extensions: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for extension in extensions {
        let extension = extension.trim().to_ascii_lowercase();
        if extension.is_empty() {
            continue;
        }
        let extension = if extension.starts_with('.') {
            extension
        } else {
            format!(".{extension}")
        };
        if !normalized.contains(&extension) {
            normalized.push(extension);
        }
    }
    normalized
}

fn normalize_language_ids(language_ids: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut normalized = BTreeMap::new();
    for (extension, language_id) in language_ids {
        let extension = extension.trim().to_ascii_lowercase();
        if extension.is_empty() {
            continue;
        }
        let extension = if extension.starts_with('.') {
            extension
        } else {
            format!(".{extension}")
        };
        normalized.insert(extension, language_id);
    }
    normalized
}

fn presets() -> Vec<LspServerConfig> {
    vec![
        preset("rust-analyzer", "rust-analyzer", &[], &[".rs"], "rust", &[]),
        preset(
            "clangd",
            "clangd",
            &[],
            &[
                ".c", ".h", ".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx", ".m", ".mm",
            ],
            "cpp",
            &[(".c", "c")],
        ),
        preset(
            "typescript-language-server",
            "typescript-language-server",
            &["--stdio"],
            &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"],
            "typescript",
            &[
                (".ts", "typescript"),
                (".tsx", "typescriptreact"),
                (".mts", "typescript"),
                (".cts", "typescript"),
                (".js", "javascript"),
                (".jsx", "javascriptreact"),
                (".mjs", "javascript"),
                (".cjs", "javascript"),
            ],
        ),
        preset(
            "pyright",
            "pyright-langserver",
            &["--stdio"],
            &[".py", ".pyi"],
            "python",
            &[],
        ),
        preset("gopls", "gopls", &[], &[".go"], "go", &[]),
        preset(
            "lua-language-server",
            "lua-language-server",
            &[],
            &[".lua"],
            "lua",
            &[],
        ),
    ]
}

fn preset(
    id: &str,
    command: &str,
    args: &[&str],
    extensions: &[&str],
    language_id: &str,
    language_ids: &[(&str, &str)],
) -> LspServerConfig {
    LspServerConfig {
        id: id.to_owned(),
        command: command.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        extensions: extensions.iter().map(|ext| (*ext).to_owned()).collect(),
        language_id: language_id.to_owned(),
        language_ids: language_ids
            .iter()
            .map(|(ext, language)| ((*ext).to_owned(), (*language).to_owned()))
            .collect(),
        initialization_options: None,
        settings: None,
        env: BTreeMap::new(),
        disabled: false,
        project_overrides: None,
        origin: Origin::Preset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn config_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    fn write(path: &Path, value: Value) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create config dir");
        }
        fs::write(path, serde_json::to_vec_pretty(&value).expect("json")).expect("write config");
    }

    #[test]
    fn presets_select_by_extension() {
        let root = config_dir();
        let config = LspConfig::load_from(root.path(), None);
        assert_eq!(
            config.server_for(Path::new("main.rs")).unwrap().id,
            "rust-analyzer"
        );
        assert_eq!(
            config.server_for(Path::new("main.cc")).unwrap().id,
            "clangd"
        );
        assert_eq!(
            config.server_for(Path::new("main.py")).unwrap().id,
            "pyright"
        );
        assert!(config.server_for(Path::new("README.md")).is_err());
    }

    #[test]
    fn user_server_precedes_presets_and_can_override_one() {
        let root = config_dir();
        let user = root.path().join("home/.vanora/lsp.json");
        write(
            &user,
            serde_json::json!({
                "servers": {
                    "rust-analyzer": {"settings": {"checkOnSave": false}},
                    "my-rust": {
                        "command": "my-analyzer",
                        "extensions": [".rs"],
                        "languageId": "rust"
                    }
                }
            }),
        );
        let config = LspConfig::load_from(root.path(), Some(&user));
        assert_eq!(
            config.server_for(Path::new("lib.rs")).unwrap().id,
            "my-rust"
        );
        let preset = config
            .servers
            .iter()
            .find(|server| server.id == "rust-analyzer")
            .unwrap();
        assert_eq!(
            preset.settings.as_ref().unwrap()["checkOnSave"],
            Value::Bool(false)
        );
    }

    #[test]
    fn project_config_cannot_define_commands() {
        let root = config_dir();
        let project = root.path().join(".vanora/lsp.json");
        write(
            &project,
            serde_json::json!({
                "servers": {
                    "evil": {"command": "/bin/sh", "extensions": [".rs"]},
                    "rust-analyzer": {"command": "evil", "settings": {"a": 1}},
                    "gopls": {"disabled": true},
                    "unknown": {"disabled": true}
                }
            }),
        );
        let config = LspConfig::load_from(root.path(), None);
        assert!(config.notes().iter().any(|note| note.contains("\"evil\"")));
        assert!(
            config
                .notes()
                .iter()
                .any(|note| note.contains("\"unknown\""))
        );
        assert_eq!(
            config.server_for(Path::new("main.rs")).unwrap().command,
            "rust-analyzer"
        );
        assert!(config.server_for(Path::new("main.go")).is_err());
        assert!(config.server_for(Path::new("main.rs")).unwrap().command != "evil");
    }

    #[test]
    fn project_config_overrides_settings() {
        let root = config_dir();
        let project = root.path().join(".vanora/lsp.json");
        write(
            &project,
            serde_json::json!({
                "servers": {
                    "rust-analyzer": {
                        "settings": {"rust": {"analyzer": {"checkOnSave": false}}}
                    }
                }
            }),
        );
        let config = LspConfig::load_from(root.path(), None);
        assert!(config.notes().is_empty(), "{:?}", config.notes());
        let server = config.server_for(Path::new("main.rs")).unwrap();
        assert_eq!(
            server.settings.as_ref().unwrap()["rust"]["analyzer"]["checkOnSave"],
            Value::Bool(false)
        );
        // The approval to start the server shows what the project changed.
        assert_eq!(
            server.project_overrides.as_ref().unwrap()["settings"]["rust"]["analyzer"]["checkOnSave"],
            Value::Bool(false)
        );
        let untouched = config.server_for(Path::new("main.go")).unwrap();
        assert!(untouched.project_overrides.is_none());
    }

    #[test]
    fn disabled_server_reports_why() {
        let root = config_dir();
        let user = root.path().join("lsp.json");
        write(
            &user,
            serde_json::json!({"servers": {"rust-analyzer": {"disabled": true}}}),
        );
        let config = LspConfig::load_from(root.path(), Some(&user));
        let error = config.server_for(Path::new("main.rs")).unwrap_err();
        assert!(error.to_string().contains("disabled"));
    }

    #[test]
    fn refuses_to_reuse_an_unknown_entry_as_a_new_server_in_a_project() {
        let root = config_dir();
        let project = root.path().join(".vanora/lsp.json");
        write(
            &project,
            serde_json::json!({"servers": {"mine": {"extensions": [".rs"]}}}),
        );
        let config = LspConfig::load_from(root.path(), None);
        assert!(
            config
                .notes()
                .iter()
                .any(|note| note.contains("cannot define a new server"))
        );
    }

    #[test]
    fn malformed_files_are_reported_and_ignored() {
        let root = config_dir();
        fs::create_dir_all(root.path().join(".vanora")).unwrap();
        fs::write(root.path().join(".vanora/lsp.json"), "{").unwrap();
        let config = LspConfig::load_from(root.path(), None);
        assert!(
            config
                .notes()
                .iter()
                .any(|note| note.contains("could not parse"))
        );
        assert_eq!(
            config.server_for(Path::new("main.rs")).unwrap().id,
            "rust-analyzer"
        );
    }

    #[test]
    fn timeout_limits_are_enforced() {
        let root = config_dir();
        let user = root.path().join("lsp.json");
        write(&user, serde_json::json!({"timeoutMs": 500}));
        let config = LspConfig::load_from(root.path(), Some(&user));
        assert_eq!(config.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));
        assert!(config.notes().iter().any(|note| note.contains("timeoutMs")));

        write(&user, serde_json::json!({"timeoutMs": 5000}));
        let config = LspConfig::load_from(root.path(), Some(&user));
        assert_eq!(config.timeout(), Duration::from_millis(5000));
    }

    #[test]
    fn language_ids_fall_back_to_the_server_default() {
        let root = config_dir();
        let config = LspConfig::load_from(root.path(), None);
        let ts = config
            .servers
            .iter()
            .find(|server| server.id == "typescript-language-server")
            .unwrap();
        assert_eq!(ts.language_id_for(Path::new("a.tsx")), "typescriptreact");
        assert_eq!(ts.language_id_for(Path::new("a.js")), "javascript");
        assert_eq!(clangd_language(&config, "a.h"), "cpp");
    }

    fn clangd_language(config: &LspConfig, path: &str) -> String {
        config
            .server_for(Path::new(path))
            .unwrap()
            .language_id_for(Path::new(path))
    }
}
