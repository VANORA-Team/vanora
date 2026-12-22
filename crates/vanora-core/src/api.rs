//! Stable Core-facing APIs for in-process and connection adapters.
//!
//! The facade reuses the existing Session Service and protocol records. It
//! gives Direct Core Client callers the same lifecycle and event primitives as
//! HTTP, WebSocket, and IPC adapters without exposing worker implementation
//! details.

use anyhow::Result;

pub use crate::protocol::remote::{
    ConnectionStatus, CoreDefaultsStatus, FallbackStatus, P2pStatus, RelayStatus,
    RemoteSettingsStatus, RemoteSwitches, StunStatus,
};
pub use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, SessionEventEnvelope};
pub use crate::server::{SessionFrontend, SessionHandle, SessionService, SessionSubscription};

/// In-process client for the Core Session Service.
#[derive(Clone)]
pub struct DirectCoreClient {
    service: SessionService,
}

impl DirectCoreClient {
    /// Attach a client to an existing Core Session Service.
    pub fn new(service: SessionService) -> Self {
        Self { service }
    }

    /// Access the shared service for operations exposed by the facade.
    pub fn service(&self) -> &SessionService {
        &self.service
    }

    /// Create a live session and return its stable handle.
    pub fn create_session(&self) -> Result<SessionHandle> {
        self.service.create_session()
    }

    /// Resume a saved session through the shared worker lifecycle.
    pub async fn resume_session(
        &self,
        session_id: crate::runtime::SessionId,
    ) -> Result<SessionHandle> {
        self.service.resume_session(session_id).await
    }

    /// Submit a command through the same worker queue used by remote clients.
    pub async fn submit(
        &self,
        session: &SessionHandle,
        record: RpcInputRecord,
    ) -> Result<Option<RpcOutputRecord>> {
        session.request(record).await
    }

    /// Subscribe to live events from a session.
    pub fn subscribe(&self, session: &SessionHandle) -> SessionSubscription {
        session.subscribe()
    }

    /// Close one session through the service lifecycle.
    pub async fn close_session(&self, session_id: crate::runtime::SessionId) {
        self.service.close_session(session_id).await;
    }
}
