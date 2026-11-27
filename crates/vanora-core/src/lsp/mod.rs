//! Built-in language server client for local workspaces.

mod approval;
mod config;
mod position;
mod protocol;
mod server;
mod tool;
mod uri;

pub(crate) use approval::StartGate;
pub(crate) use server::WorkspaceLsp;
pub(crate) use tool::{execute_diagnostics, execute_navigation};
