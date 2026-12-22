//! Delivery of one session's events to one attached connection.

use std::time::Duration;

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::Instant,
};

use super::output::{ConnectionOutbound, Output, SessionOutput};
use super::subagents::bounded_subagent_runs;
use crate::protocol::{
    EVENT_SUBAGENT_RUNS, RpcOutputRecord, SessionEventEnvelope, SessionEventType,
};
use crate::runtime::SessionId;
use crate::service::sessions::{
    PublishedRecord, PublishedSessionEvent, SessionHandle, SessionSubscription,
};

const SUBAGENT_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(100);

enum SubscriptionSwitch {
    Prepare {
        // The handle is the largest payload of this switch; boxing keeps the enum small enough to
        // move through the channel without copying it every time.
        session: Box<SessionHandle>,
        acknowledged: oneshot::Sender<()>,
    },
    Activate {
        acknowledged: oneshot::Sender<()>,
    },
}

/// Moves a connection's event delivery to another session.
pub(super) struct SessionSwitcher(mpsc::Sender<SubscriptionSwitch>);

impl SessionSwitcher {
    /// Deliver what the current session published so far, then follow
    /// `next`. Returns false once the connection is closed.
    pub(super) async fn switch(&self, next: &SessionHandle, outbound: &ConnectionOutbound) -> bool {
        let (acknowledged, prepared) = oneshot::channel();
        let prepare = SubscriptionSwitch::Prepare {
            session: Box::new(next.clone()),
            acknowledged,
        };
        if self.0.send(prepare).await.is_err() || prepared.await.is_err() {
            return false;
        }

        let (acknowledged, sent) = oneshot::channel();
        let set_session = Output::SetSession {
            session_id: next.session_id(),
            acknowledged,
        };
        if outbound.send(set_session).await.is_err() || sent.await.is_err() {
            return false;
        }

        let (acknowledged, activated) = oneshot::channel();
        self.0
            .send(SubscriptionSwitch::Activate { acknowledged })
            .await
            .is_ok()
            && activated.await.is_ok()
    }
}

enum DrainSubscriptionResult {
    CaughtUp,
    Lagged,
    Closed,
}

/// The event half of an attachment, following owner session switches.
pub(super) struct EventDelivery {
    session: SessionHandle,
    subscription: SessionSubscription,
    outbound: ConnectionOutbound,
    last_cursor: Option<u64>,
    stream_subagents: bool,
    switches: mpsc::Receiver<SubscriptionSwitch>,
    shutdown_updates: watch::Sender<watch::Receiver<bool>>,
}

impl EventDelivery {
    /// Subscribe to `session`. The receiver follows the shutdown signal of
    /// the worker the connection is attached to.
    pub(super) fn subscribe(
        session: &SessionHandle,
        after: Option<u64>,
        stream_subagents: bool,
        outbound: ConnectionOutbound,
    ) -> (
        Self,
        SessionSwitcher,
        watch::Receiver<watch::Receiver<bool>>,
    ) {
        let (shutdown_updates, shutdown) = watch::channel(session.shutdown.clone());
        let (switcher, switches) = mpsc::channel(1);
        let subscription = session.subscribe_from(after);
        let last_cursor = Some(after.unwrap_or(subscription.base_cursor));
        (
            Self {
                session: session.clone(),
                subscription,
                outbound,
                last_cursor,
                stream_subagents,
                switches,
                shutdown_updates,
            },
            SessionSwitcher(switcher),
            shutdown,
        )
    }

    pub(super) async fn run(mut self) {
        let mut prepared_session = None;
        let mut paused = false;
        let mut subagent_runs = self
            .stream_subagents
            .then(|| self.session.subagent_runs.clone());
        let mut send_subagent_snapshot = true;
        let mut next_subagent_update = Instant::now();
        loop {
            let session_id = self.session.session_id();
            tokio::select! {
                biased;
                switch = self.switches.recv() => {
                    let Some(switch) = switch else {
                        break;
                    };
                    match switch {
                        SubscriptionSwitch::Prepare { session, acknowledged } => {
                            if !self.catch_up().await {
                                return;
                            }
                            prepared_session = Some(*session);
                            paused = true;
                            let _ = acknowledged.send(());
                        }
                        SubscriptionSwitch::Activate { acknowledged } => {
                            if let Some(session) = prepared_session.take() {
                                self.session = session;
                                self.shutdown_updates
                                    .send_replace(self.session.shutdown.clone());
                                self.subscription = self.session.subscribe_from(None);
                                self.last_cursor = Some(self.subscription.base_cursor);
                                subagent_runs = self
                                    .stream_subagents
                                    .then(|| self.session.subagent_runs.clone());
                                send_subagent_snapshot = true;
                            }
                            paused = false;
                            let _ = acknowledged.send(());
                        }
                    }
                }
                runs = async {
                    let runs = subagent_runs.as_mut()?;
                    if !send_subagent_snapshot {
                        tokio::time::sleep_until(next_subagent_update).await;
                        runs.changed().await.ok()?;
                    }
                    Some(bounded_subagent_runs(&runs.borrow_and_update(), session_id))
                }, if !paused && subagent_runs.is_some() => {
                    let Some(runs) = runs else {
                        subagent_runs = None;
                        continue;
                    };
                    send_subagent_snapshot = false;
                    next_subagent_update = Instant::now() + SUBAGENT_SNAPSHOT_INTERVAL;
                    // This is a live view, independent of the durable session event cursor.
                    let record = RpcOutputRecord::Event(serde_json::json!({
                        "type": EVENT_SUBAGENT_RUNS,
                        "sessionId": session_id,
                        "runs": runs,
                    }));
                    if !self.deliver(session_id, SessionOutput::Record(record)).await {
                        break;
                    }
                }
                event = self.subscription.recv_published(), if !paused => {
                    match event {
                        Ok(event) => {
                            if !self.publish(session_id, event).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if !self.recover().await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    async fn deliver(&self, session_id: SessionId, record: SessionOutput) -> bool {
        self.outbound
            .send(Output::SessionEvent { session_id, record })
            .await
            .is_ok()
    }

    async fn publish(&mut self, session_id: SessionId, event: PublishedSessionEvent) -> bool {
        let record = match (event.cursor, event.replayed, event.record) {
            (Some(cursor), replayed, PublishedRecord::Event(event)) => {
                self.last_cursor = Some(cursor);
                SessionOutput::Event {
                    cursor,
                    replayed,
                    event,
                }
            }
            (Some(cursor), replayed, PublishedRecord::Record(RpcOutputRecord::Event(event))) => {
                self.last_cursor = Some(cursor);
                SessionOutput::Record(RpcOutputRecord::SessionEvent(SessionEventEnvelope {
                    event_type: SessionEventType::Event,
                    session_id: session_id.to_string(),
                    cursor,
                    replayed,
                    event,
                }))
            }
            (cursor, _, record) => {
                if let Some(cursor) = cursor {
                    self.last_cursor = Some(cursor);
                }
                SessionOutput::Record(record.into_output())
            }
        };
        self.deliver(session_id, record).await
    }

    async fn drain_pending(&mut self) -> DrainSubscriptionResult {
        let session_id = self.session.session_id();
        loop {
            match self.subscription.try_recv_published() {
                Ok(event) => {
                    if !self.publish(session_id, event).await {
                        return DrainSubscriptionResult::Closed;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    return DrainSubscriptionResult::CaughtUp;
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    return DrainSubscriptionResult::Lagged;
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    return DrainSubscriptionResult::Closed;
                }
            }
        }
    }

    /// Deliver everything the session published so far.
    async fn catch_up(&mut self) -> bool {
        loop {
            match self.drain_pending().await {
                DrainSubscriptionResult::CaughtUp => return true,
                DrainSubscriptionResult::Lagged => {
                    if !self.recover().await {
                        return false;
                    }
                }
                DrainSubscriptionResult::Closed => return false,
            }
        }
    }

    /// Continue from the last delivered cursor after the client fell behind
    /// the live channel: from the journal, or with a resync request when the
    /// journal no longer reaches back that far.
    async fn recover(&mut self) -> bool {
        loop {
            self.subscription = self.session.subscribe_after_lag(self.last_cursor);
            match self.drain_pending().await {
                DrainSubscriptionResult::CaughtUp => return true,
                DrainSubscriptionResult::Lagged => continue,
                DrainSubscriptionResult::Closed => return false,
            }
        }
    }
}
