//! Chat IM bridge, and a re-export of the channel adapter protocol.
//!
//! Native adapters can use the existing `vanora-plugin-sdk` directly. The
//! [`channel`] re-export gives the host the same wire types. The bridge
//! runs as `vanora im` or inside the server with `vanora serve --im`.

pub use vanora_plugin_sdk::channel;

pub mod binding;
pub mod bridge;
pub mod commands;
pub mod config;
pub mod interactions;
pub(crate) mod managed;
mod native;
pub mod pacing;
mod presentation;
pub mod render;
mod runtime;
pub mod setup;
pub mod spool;
pub mod state;
pub mod supervisor;

pub use bridge::{Bridge, forward_inbound};
pub use config::{
    ChannelConfig, GroupConfig, GroupMemberConfig, GroupMemberRole, ImConfig, ServerConfig,
};
pub use runtime::{RunningBridge, run, start, start_with_plugins};
pub use supervisor::{Channel, InboundRecord, spawn_channels};
