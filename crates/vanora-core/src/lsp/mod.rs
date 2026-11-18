//! Built-in language server client for local workspaces.

mod config;
mod position;
mod protocol;
mod server;
mod uri;

pub(crate) use server::WorkspaceLsp;
