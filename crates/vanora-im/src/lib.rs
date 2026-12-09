//! Chat IM bridge, and a re-export of the channel adapter protocol.
//!
//! Native adapters can use the existing `vanora-plugin-sdk` directly. The
//! [`channel`] re-export remains available without the default `bridge`
//! feature for compatibility. The bridge runs as `vanora im` or inside the
//! server with `vanora serve --im`.

pub use vanora_plugin_sdk::channel;

#[cfg(feature = "bridge")]
pub mod binding;
#[cfg(feature = "bridge")]
pub mod bridge;
#[cfg(feature = "bridge")]
pub mod commands;
#[cfg(feature = "bridge")]
pub mod config;
#[cfg(feature = "bridge")]
pub mod interactions;
#[cfg(feature = "bridge")]
pub mod pacing;
#[cfg(feature = "bridge")]
pub mod render;
#[cfg(feature = "bridge")]
mod runtime;
#[cfg(feature = "bridge")]
pub mod setup;
#[cfg(feature = "bridge")]
pub mod spool;
#[cfg(feature = "bridge")]
pub mod state;
#[cfg(feature = "bridge")]
pub mod supervisor;

#[cfg(feature = "bridge")]
pub use bridge::{Bridge, forward_inbound};
#[cfg(feature = "bridge")]
pub use config::{
    ChannelConfig, GroupConfig, GroupMemberConfig, GroupMemberRole, ImConfig, ServerConfig,
};
#[cfg(feature = "bridge")]
pub use runtime::{RunningBridge, run, start};
#[cfg(feature = "bridge")]
pub use supervisor::{Channel, InboundRecord, spawn_channels};
