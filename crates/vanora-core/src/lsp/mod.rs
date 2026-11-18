//! Built-in language server client for local workspaces.

mod config;
mod position;
mod protocol;
mod server;
mod tool;
mod uri;

pub(crate) use server::WorkspaceLsp;
pub(crate) use tool::{execute_diagnostics, execute_navigation};
