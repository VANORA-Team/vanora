//! Shared Core command catalog.
//!
//! Client-only UI commands (canvas, themes, shortcuts, panel toggles) stay in
//! each client. Commands whose meaning belongs to the session or workspace are
//! described here so every client can validate names, arguments, and
//! availability before dispatching.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::protocol::PROTOCOL_VERSION;
use crate::server::ServerState;
use crate::server::access::authenticate_host;

pub(crate) async fn get_commands(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    authenticate_host(&headers, &state)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "commands": shared_commands(),
    })))
}

fn shared_commands() -> Vec<Value> {
    [
        (
            "plan",
            "Switch or update plan mode",
            "on | off | status | set <text>",
            &[][..],
        ),
        (
            "goal",
            "Manage the session goal",
            "status | set <text> | pause | resume | clear",
            &[][..],
        ),
        ("compact", "Compact the session context", "", &[][..]),
        (
            "init",
            "Create or update workspace instructions",
            "",
            &[][..],
        ),
        (
            "btw",
            "Ask a side question on this connection only",
            "<question>",
            &["side-question"][..],
        ),
        (
            "checkpoint",
            "Create or restore a checkpoint",
            "create | restore <id>",
            &[][..],
        ),
        (
            "fork",
            "Fork the session at a message",
            "[entryId]",
            &[][..],
        ),
        ("tree", "Show the session branch tree", "", &[][..]),
        ("rename", "Rename the current session", "<title>", &[][..]),
        ("export", "Export the session", "[path]", &[][..]),
        ("import", "Import a session file", "<path>", &[][..]),
        ("model", "Select the active model", "<model>", &[][..]),
        ("thinking", "Set the thinking level", "<level>", &[][..]),
        (
            "permissions",
            "Show or edit permission rules",
            "[scope] [action] [rule]",
            &[][..],
        ),
        ("search", "Search session history", "<query>", &[][..]),
        ("todos", "List session todos", "", &[][..]),
        ("steer", "Steer the active run", "<message>", &[][..]),
        (
            "follow-up",
            "Queue a follow-up message",
            "<message>",
            &[][..],
        ),
        ("team", "Manage the team board", "[action]", &[][..]),
        ("resume", "Resume a saved session", "<sessionId>", &[][..]),
        ("clone", "Clone the current session", "", &[][..]),
        ("new", "Start a new session", "[title]", &[][..]),
        ("image", "Attach an image", "<path>", &[][..]),
        ("copy", "Copy session content", "[target]", &[][..]),
        ("find", "Find in the session", "<query>", &[][..]),
        ("share", "Share the session", "", &[][..]),
        ("trust", "Manage workspace trust", "[workspace]", &[][..]),
        (
            "workspace-trust",
            "Manage workspace trust",
            "[workspace]",
            &[][..],
        ),
        ("sandbox", "Show sandbox status", "", &[][..]),
        ("help", "List available commands", "", &[][..]),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, description, arguments, aliases))| {
        json!({
            "name": name,
            "aliases": aliases,
            "description": description,
            "arguments": arguments,
            "availability": "shared",
            "priority": 100 + index,
            "source": "core",
            "executable": true,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_command_catalog_is_unique_and_typed() {
        let commands = shared_commands();
        let mut names = std::collections::HashSet::new();
        for command in &commands {
            let name = command["name"].as_str().unwrap();
            assert!(names.insert(name), "duplicate command {name}");
            assert!(command["aliases"].is_array());
            assert!(command["arguments"].is_string());
            assert_eq!(command["source"], "core");
            assert_eq!(command["availability"], "shared");
            assert!(command["executable"].as_bool().unwrap());
        }
        assert!(names.contains("plan"));
        assert!(names.contains("goal"));
        assert!(!names.contains("canvas"));
    }
}
