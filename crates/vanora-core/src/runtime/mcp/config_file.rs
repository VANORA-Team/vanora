//! Read and update individual servers in the native MCP configuration files.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};

use super::{
    McpConfig, ProjectMcpServerEntry, mcp_server_namespace, project_config_path, user_config_path,
    validate_server, validate_server_name,
};
use crate::runtime::settings::{
    MAX_SETTINGS_BYTES, lock_settings_file, read_settings_text, write_settings_file,
};

const SERVERS: &str = "mcpServers";
const BOM: char = '\u{feff}';

/// Editable MCP definitions for a user or a single workspace.
pub struct McpConfigFile {
    path: PathBuf,
    workspace: Option<PathBuf>,
}

impl McpConfigFile {
    pub fn for_user() -> Result<Self> {
        Ok(Self {
            path: user_config_path().context("No home directory is configured")?,
            workspace: None,
        })
    }

    pub fn for_project(workspace: &Path) -> Self {
        Self {
            path: project_config_path(workspace),
            workspace: Some(workspace.to_path_buf()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_servers(&self) -> Result<Map<String, Value>> {
        let (_, mut document) = read_document(&self.resolved_path()?)?;
        Ok(take_servers(&mut document)?.unwrap_or_default())
    }

    /// Compare the original entry and save a replacement under the file lock.
    /// `None` for the original means the name must be available. `None` for the
    /// replacement deletes the entry.
    pub fn update_server(
        &self,
        name: &str,
        original: Option<&Value>,
        replacement: Option<Value>,
    ) -> Result<Map<String, Value>> {
        let path = self.resolved_path()?;
        let _lock = lock_settings_file(&path)?;
        let (bom, mut document) = read_document(&path)?;
        let servers = document
            .entry(SERVERS)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .context("MCP configuration mcpServers must be a JSON object")?;
        // Wildcard tool exposure depends on key order, which Value equality ignores.
        let original_json = original.map(serde_json::to_string).transpose()?;
        let current_json = servers.get(name).map(serde_json::to_string).transpose()?;
        ensure!(
            current_json == original_json,
            "MCP server {name:?} changed on disk. Reopen /mcp and try again."
        );
        if let Some(value) = replacement {
            self.validate_entry(name, &value, servers)?;
            if Some(serde_json::to_string(&value)?) == current_json {
                return Ok(servers.clone());
            }
            servers.insert(name.to_owned(), value);
        } else if servers.shift_remove(name).is_none() {
            return Ok(servers.clone());
        }

        let servers = servers.clone();
        let mut output = String::new();
        if bom {
            output.push(BOM);
        }
        output.push_str(&serde_json::to_string_pretty(&document)?);
        output.push('\n');
        ensure!(
            output.len() as u64 <= MAX_SETTINGS_BYTES,
            "{} exceeds the 1 MiB configuration limit",
            path.display()
        );
        write_settings_file(&path, &output)?;
        Ok(servers)
    }

    fn validate_entry(
        &self,
        name: &str,
        value: &Value,
        servers: &Map<String, Value>,
    ) -> Result<()> {
        if self.workspace.is_none() {
            return validate_server(name, &serde_json::from_value(value.clone())?);
        }
        let ProjectMcpServerEntry::Defined(server) = ProjectMcpServerEntry::parse(value)? else {
            return validate_server_name(name);
        };
        validate_server(name, &server)?;
        let namespace = mcp_server_namespace(name);
        let global = McpConfig::load_default()?;
        let conflicts = |other: &str| other != name && mcp_server_namespace(other) == namespace;
        let conflicting_server = global
            .servers
            .keys()
            .find(|other| conflicts(other))
            .or_else(|| {
                servers.iter().find_map(|(other, value)| {
                    (conflicts(other)
                        && matches!(
                            ProjectMcpServerEntry::parse(value),
                            Ok(ProjectMcpServerEntry::Defined(_))
                        ))
                    .then_some(other)
                })
            });
        if let Some(other) = conflicting_server {
            anyhow::bail!(
                "MCP server {name:?} conflicts with {other:?} after tool-name normalization"
            );
        }
        Ok(())
    }

    fn resolved_path(&self) -> Result<PathBuf> {
        let path = resolve_path(&self.path)?;
        if let Some(workspace) = &self.workspace {
            ensure!(
                path.starts_with(workspace.canonicalize()?),
                "The project MCP file must be inside the workspace"
            );
            if let Some(user) = user_config_path() {
                ensure!(
                    path != resolve_path(&user)?,
                    "Use the User scope to edit the user MCP file"
                );
            }
        }
        Ok(path)
    }
}

fn resolve_path(path: &Path) -> Result<PathBuf> {
    match path.symlink_metadata() {
        Ok(_) => path.canonicalize(),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let name = path
                .file_name()
                .context("Missing MCP configuration filename")?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            return Ok(resolve_path(parent)?.join(name));
        }
        Err(error) => Err(error),
    }
    .with_context(|| format!("Resolve MCP configuration {}", path.display()))
}

fn read_document(path: &Path) -> Result<(bool, Map<String, Value>)> {
    let Some(content) = read_settings_text(path)? else {
        return Ok((false, Map::new()));
    };
    let body = content.strip_prefix(BOM);
    let document = serde_json::from_str(body.unwrap_or(&content))
        .with_context(|| format!("Parse MCP configuration {}", path.display()))?;
    Ok((body.is_some(), document))
}

fn take_servers(document: &mut Map<String, Value>) -> Result<Option<Map<String, Value>>> {
    document
        .remove(SERVERS)
        .map(|value| match value {
            Value::Object(servers) => Ok(servers),
            _ => anyhow::bail!("MCP configuration mcpServers must be a JSON object"),
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn updating_a_server_preserves_other_fields_and_rejects_a_stale_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mcp.json");
        let file = McpConfigFile {
            path: path.clone(),
            workspace: None,
        };
        let source = "\u{feff}{\"autoEnableCodemode\":false,\"mcpServers\":{\"docs\":{\"url\":\"https://example.com/mcp\"}},\"extra\":7}";
        std::fs::write(&path, source).unwrap();
        let original = file.read_servers().unwrap().remove("docs").unwrap();
        let other = json!({"command": "example", "args": ["--flag", "two words"]});
        file.update_server("stdio", None, Some(other.clone()))
            .unwrap();
        let replacement = json!({"url": "https://example.com/mcp", "enabled": false});
        file.update_server("docs", Some(&original), Some(replacement.clone()))
            .unwrap();

        let saved = std::fs::read_to_string(&path).unwrap();
        let document: Value = serde_json::from_str(saved.strip_prefix(BOM).unwrap()).unwrap();
        assert_eq!(document["autoEnableCodemode"], false);
        assert_eq!(document["extra"], 7);
        assert_eq!(document[SERVERS]["stdio"], other);
        assert_eq!(document[SERVERS]["docs"], replacement);
        assert!(file.update_server("docs", Some(&original), None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn project_overrides_are_validated_before_creating_the_file() {
        let workspace = tempfile::tempdir().unwrap();
        let file = McpConfigFile::for_project(workspace.path());
        assert!(file.read_servers().unwrap().is_empty());
        let auth = json!({"url": "https://example.com/mcp", "auth": {"provider": "openai"}});
        assert!(file.update_server("docs", None, Some(auth)).is_err());
        assert!(!file.path().exists());
        let override_entry = json!({"enabled": false, "exposure": "deferred"});
        file.update_server("docs", None, Some(override_entry.clone()))
            .unwrap();
        assert_eq!(
            file.read_servers().unwrap().get("docs"),
            Some(&override_entry)
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_config_cannot_write_outside_the_workspace_via_symlink() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join(".vanora")).unwrap();
        let file = McpConfigFile::for_project(workspace.path());
        assert!(
            file.update_server("docs", None, Some(json!({"enabled": true})))
                .is_err()
        );
        assert!(!outside.path().join("mcp.json").exists());
    }
}
