//! Owner controls for temporarily yielding a live desktop grant.

use std::{sync::Weak, time::Duration};

use crate::protocol::computer_use::{ErrorCode, Failure, HelperCommand, HelperReply};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot},
    time::timeout,
};

use super::*;
use crate::runtime::computer_use_transport::Transport;

const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub(crate) struct TakeoverRoute {
    pub(crate) pause: mpsc::Sender<oneshot::Sender<HelperReply>>,
    pub(crate) wake: Arc<Notify>,
    pub(crate) transport: Weak<AsyncMutex<Option<Transport>>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Command {
    Pause,
    Resume,
}

impl ComputerUseControl {
    /// Interrupt input and yield the current desktop, retaining its native grant.
    pub async fn pause(&self) -> Result<SessionInfo, Failure> {
        self.takeover(Command::Pause).await
    }

    /// Revalidate a user-paused grant and take a fresh observation before input can resume.
    pub async fn resume(&self) -> Result<SessionInfo, Failure> {
        self.takeover(Command::Resume).await
    }

    async fn takeover(&self, command: Command) -> Result<SessionInfo, Failure> {
        let (id, cancellation, route) = {
            let mut active = self.active();
            let active = active
                .as_mut()
                .filter(|active| !active.cancellation.is_cancelled())
                .ok_or_else(closed)?;
            let session = active.session.as_ref().ok_or_else(|| {
                Failure::new(
                    ErrorCode::DesktopBusy,
                    "The desktop is still being authorized.",
                )
            })?;
            match (command, active.phase) {
                (Command::Pause, TakeoverPhase::Paused) => return Ok(session.clone()),
                (Command::Resume, TakeoverPhase::Running) => {
                    return Err(Failure::new(
                        ErrorCode::InvalidRequest,
                        "The owner has not paused this desktop grant.",
                    ));
                }
                (_, TakeoverPhase::Pausing | TakeoverPhase::Resuming) => {
                    return Err(Failure::new(
                        ErrorCode::DesktopBusy,
                        "A desktop takeover request is already in progress.",
                    ));
                }
                _ => {}
            }
            let route = active.takeover.clone().ok_or_else(|| {
                Failure::new(
                    ErrorCode::CapabilityUnavailable,
                    "Pausing this desktop requires helper protocol version 6. Stop can release it.",
                )
            })?;
            active.phase = match command {
                Command::Pause => {
                    active.owner_holds.store(true, Ordering::Release);
                    active.observation.cancellation.cancel();
                    self.inner.previews.send_replace(None);
                    TakeoverPhase::Pausing
                }
                Command::Resume => TakeoverPhase::Resuming,
            };
            (active.id.clone(), active.cancellation.clone(), route)
        };

        // A frontend may disconnect or time out while waiting. Finish the transition under
        // the separately revocable lease rather than leave it between states.
        let control = self.clone();
        let task_id = id.clone();
        tokio::spawn(async move {
            let reply = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(closed()),
                reply = timeout(TAKEOVER_TIMEOUT, route.send(command, &task_id, &cancellation)) => reply.ok().flatten(),
            };
            control.finish_takeover(&task_id, command, reply)
        })
        .await
        .unwrap_or_else(|_| {
            self.stop_lease(&id);
            Err(connection_failed())
        })
    }

    fn finish_takeover(
        &self,
        id: &str,
        command: Command,
        reply: Option<HelperReply>,
    ) -> Result<SessionInfo, Failure> {
        let expected_phase = match command {
            Command::Pause => TakeoverPhase::Pausing,
            Command::Resume => TakeoverPhase::Resuming,
        };
        let result = {
            let mut active = self.active();
            let active = active
                .as_mut()
                .filter(|active| {
                    active.id == id
                        && active.phase == expected_phase
                        && !active.cancellation.is_cancelled()
                })
                .ok_or_else(closed)?;
            match reply {
                Some(HelperReply::Result { result }) => match &result {
                    Reply::Session { session, frame }
                        if session.desktop_session_id == id
                            && match command {
                                Command::Pause => {
                                    session.state == SessionState::Paused && frame.is_none()
                                }
                                Command::Resume => {
                                    session.state == SessionState::Active && frame.is_some()
                                }
                            } =>
                    {
                        active.phase = match command {
                            Command::Pause => TakeoverPhase::Paused,
                            Command::Resume => {
                                active.observation = ObservationPermit {
                                    generation: active.observation.generation.wrapping_add(1),
                                    cancellation: CancellationToken::new(),
                                };
                                active.owner_holds.store(false, Ordering::Release);
                                TakeoverPhase::Running
                            }
                        };
                        active.publish(&result, &self.inner.previews);
                        return Ok(session.clone());
                    }
                    Reply::Error { error } => error.clone(),
                    _ => connection_failed(),
                },
                Some(HelperReply::Error { error }) => error,
                _ => connection_failed(),
            }
        };

        if command == Command::Resume && result.code == ErrorCode::CaptureUnavailable {
            let mut active = self.active();
            if let Some(active) = active.as_mut().filter(|active| active.id == id) {
                active.phase = TakeoverPhase::Paused;
            }
        } else {
            self.stop_lease(id);
        }
        Err(result)
    }
}

impl TakeoverRoute {
    async fn send(
        &self,
        command: Command,
        id: &str,
        cancellation: &CancellationToken,
    ) -> Option<HelperReply> {
        match command {
            Command::Pause => {
                let (reply, response) = oneshot::channel();
                self.pause.try_send(reply).ok()?;
                self.wake.notify_one();
                response.await.ok()
            }
            Command::Resume => {
                let transport = self.transport.upgrade()?;
                let mut transport = transport.lock().await;
                transport
                    .as_mut()?
                    .request(
                        HelperCommand::Resume {
                            desktop_session_id: id.to_owned(),
                        },
                        cancellation,
                    )
                    .await
                    .ok()
            }
        }
    }
}

fn closed() -> Failure {
    Failure::new(ErrorCode::SessionClosed, "There is no open desktop grant.")
}

fn connection_failed() -> Failure {
    Failure::new(
        ErrorCode::BackendUnavailable,
        "The desktop helper did not confirm the takeover request.",
    )
}
