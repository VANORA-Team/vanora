//! Stable Core-facing names for embedders and connection adapters.
//!
//! The Session Service handles and the protocol records they exchange, without
//! the worker implementation behind them.

pub use crate::protocol::remote::{
    ConnectionStatus, CoreDefaultsStatus, FallbackStatus, P2pStatus, RelayStatus,
    RemoteSettingsStatus, RemoteSwitches, StunStatus,
};
pub use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, SessionEventEnvelope};
pub use crate::server::{SessionFrontend, SessionHandle, SessionService, SessionSubscription};
