//! Out-of-band desktop status, live preview, owner takeover, and revocation.

mod takeover;

pub(crate) use takeover::TakeoverRoute;

use std::{
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::watch;
use vanora_protocol::computer_use::{Preview, Reply, SessionInfo, SessionState};

use crate::CancellationToken;

/// Lets a frontend stop computer use while the agent is operating the desktop.
#[derive(Clone, Default)]
pub struct ComputerUseControl {
    inner: Arc<ControlState>,
}

#[derive(Default)]
struct ControlState {
    active: Mutex<Option<Active>>,
    previews: watch::Sender<Option<Preview>>,
    local_target_selection: AtomicBool,
    shared_session: AtomicBool,
    remote_connection: Mutex<Option<CancellationToken>>,
    #[cfg(test)]
    test_config: Mutex<Option<std::path::PathBuf>>,
}

struct Active {
    id: String,
    cancellation: CancellationToken,
    session: Option<SessionInfo>,
    takeover: Option<TakeoverRoute>,
    phase: TakeoverPhase,
    observation: ObservationPermit,
    owner_holds: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TakeoverPhase {
    Running,
    Pausing,
    Paused,
    Resuming,
}

#[derive(Clone)]
pub(crate) struct ObservationPermit {
    pub(crate) generation: u64,
    pub(crate) cancellation: CancellationToken,
}

impl ComputerUseControl {
    #[cfg(test)]
    pub(crate) fn install_test_config(&self, path: std::path::PathBuf) {
        *self
            .inner
            .test_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(path);
    }

    #[cfg(test)]
    pub(crate) fn test_config(&self) -> Option<std::path::PathBuf> {
        self.inner
            .test_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Revoke desktop use for this worker after a non-owner can send agent input.
    pub fn disable_for_shared_session(&self) {
        self.inner.shared_session.store(true, Ordering::Release);
        self.stop();
    }

    /// Whether shared-input policy permits a desktop grant for this worker.
    pub fn is_available(&self) -> bool {
        !self.inner.shared_session.load(Ordering::Acquire)
    }

    pub(crate) fn can_acquire_grant(&self) -> bool {
        self.is_available()
            && self
                .inner
                .remote_connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_none_or(|connection| !connection.is_cancelled())
    }

    /// Restrict desktop access to the lifetime of the owner connection that submitted a run.
    /// A disconnect releases the desktop while the rest of the run may continue.
    pub async fn with_remote_connection<F: Future>(
        &self,
        disconnected: CancellationToken,
        run: F,
    ) -> F::Output {
        struct Binding<'a>(&'a Mutex<Option<CancellationToken>>);
        impl Drop for Binding<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
        }

        let binding = Binding(&self.inner.remote_connection);
        *binding.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(disconnected.clone());
        tokio::pin!(run);
        tokio::select! {
            biased;
            () = disconnected.cancelled() => {
                self.stop();
                run.await
            }
            result = &mut run => result,
        }
    }

    /// Register a frontend running in the same graphical login as the helper.
    pub fn enable_local_target_selection(&self) {
        self.inner
            .local_target_selection
            .store(true, Ordering::Release);
    }

    pub(crate) fn local_target_selection_enabled(&self) -> bool {
        self.inner.local_target_selection.load(Ordering::Acquire)
    }

    /// Current desktop state, without the image or the model's input arguments.
    pub fn snapshot(&self) -> Option<SessionInfo> {
        self.active()
            .as_ref()
            .and_then(|active| active.session.clone())
    }

    /// Revoke the current desktop grant, including any active mouse or keyboard action.
    pub fn stop(&self) -> bool {
        self.stop_matching(None)
    }

    pub(crate) fn stop_lease(&self, id: &str) -> bool {
        self.stop_matching(Some(id))
    }

    fn stop_matching(&self, id: Option<&str>) -> bool {
        let mut active = self.active();
        let Some(active) = active.take_if(|active| id.is_none_or(|id| id == active.id)) else {
            return false;
        };
        active.cancellation.cancel();
        active.observation.cancellation.cancel();
        self.inner.previews.send_replace(None);
        true
    }

    /// Observe the latest ephemeral frame. The frontend must authorize the viewer.
    pub fn subscribe(&self) -> watch::Receiver<Option<Preview>> {
        self.inner.previews.subscribe()
    }

    pub(crate) fn begin(&self) -> Option<ComputerUseLease> {
        let mut active = self.active();
        if !self.can_acquire_grant() {
            return None;
        }
        if let Some(previous) = active.take() {
            previous.cancellation.cancel();
            previous.observation.cancellation.cancel();
        }
        let lease = ComputerUseLease {
            id: uuid::Uuid::new_v4().to_string(),
            cancellation: CancellationToken::new(),
            control: self.clone(),
            owner_holds: Arc::new(AtomicBool::new(false)),
        };
        self.inner.previews.send_replace(None);
        *active = Some(Active {
            id: lease.id.clone(),
            cancellation: lease.cancellation.clone(),
            session: None,
            takeover: None,
            phase: TakeoverPhase::Running,
            owner_holds: Arc::clone(&lease.owner_holds),
            observation: ObservationPermit {
                generation: 0,
                cancellation: CancellationToken::new(),
            },
        });
        Some(lease)
    }

    fn active(&self) -> MutexGuard<'_, Option<Active>> {
        self.inner
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct ComputerUseLease {
    pub(crate) id: String,
    pub(crate) cancellation: CancellationToken,
    control: ComputerUseControl,
    pub(crate) owner_holds: Arc<AtomicBool>,
}

impl ComputerUseLease {
    pub(crate) fn bind_takeover(&self, route: Option<TakeoverRoute>) {
        let mut guard = self.control.active();
        if let Some(active) = guard.as_mut().filter(|active| active.id == self.id) {
            active.takeover = route;
        }
    }

    pub(crate) fn observation(&self) -> Option<ObservationPermit> {
        self.control
            .active()
            .as_ref()
            .filter(|active| {
                active.id == self.id
                    && active.phase == TakeoverPhase::Running
                    && !active.cancellation.is_cancelled()
            })
            .map(|active| active.observation.clone())
    }

    pub(crate) fn publish(&self, reply: &Reply) -> bool {
        self.observation()
            .is_some_and(|observation| self.publish_current(reply, &observation))
    }

    pub(crate) fn publish_current(&self, reply: &Reply, observation: &ObservationPermit) -> bool {
        let mut guard = self.control.active();
        let Some(active) = guard.as_mut().filter(|active| {
            active.id == self.id
                && active.phase == TakeoverPhase::Running
                && !active.cancellation.is_cancelled()
                && active.observation.generation == observation.generation
        }) else {
            return false;
        };
        active.publish(reply, &self.control.inner.previews);
        true
    }
}

impl Active {
    fn publish(&mut self, reply: &Reply, previews: &watch::Sender<Option<Preview>>) {
        let frame = match reply {
            Reply::Session { session, frame } => {
                self.session = Some(session.clone());
                if session.state != SessionState::Active {
                    previews.send_replace(None);
                    None
                } else {
                    frame.as_ref()
                }
            }
            Reply::Observation { frame } => Some(frame),
            Reply::Act { result } => result.frame.as_ref(),
            _ => None,
        };
        if let Some(frame) = frame {
            let target_id = self
                .session
                .as_ref()
                .and_then(|session| session.target.as_ref())
                .map(|target| target.id.clone());
            previews.send_replace(Some(Preview {
                desktop_session_id: self.id.clone(),
                target_id,
                frame: frame.clone(),
            }));
        }
    }
}

impl Drop for ComputerUseLease {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.control.stop_lease(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Notify, mpsc};
    use vanora_protocol::computer_use::{Access, Capabilities, ErrorCode, Frame, Scope};

    fn observation(frame_id: &str) -> Reply {
        Reply::Observation {
            frame: Frame {
                frame_id: frame_id.into(),
                width: 1,
                height: 1,
                mime_type: "image/png".into(),
                data: "test".into(),
            },
        }
    }

    #[test]
    fn late_subscriber_receives_the_latest_frame_until_the_lease_ends() {
        let control = ComputerUseControl::default();
        let lease = control.begin().unwrap();
        assert!(lease.publish(&observation("one")));
        assert!(lease.publish(&observation("two")));

        let receiver = control.subscribe();
        assert_eq!(receiver.borrow().as_ref().unwrap().frame.frame_id, "two");

        drop(lease);
        assert!(receiver.borrow().is_none());
    }

    #[tokio::test]
    async fn stop_wins_over_a_pause_waiting_for_input_release() {
        let control = ComputerUseControl::default();
        let lease = control.begin().unwrap();
        let window = observation("before");
        let Reply::Observation { frame } = window else {
            unreachable!()
        };
        lease.publish(&Reply::Session {
            session: SessionInfo {
                desktop_session_id: lease.id.clone(),
                state: SessionState::Active,
                access: Access::Control,
                scope: Scope::TestDesktop,
                target: None,
                capabilities: Capabilities::default(),
            },
            frame: Some(frame),
        });
        let preview = control.subscribe();
        let permit = lease.observation().unwrap();
        let (pause, mut pause_requests) = mpsc::channel(1);
        lease.bind_takeover(Some(TakeoverRoute {
            pause,
            wake: Arc::new(Notify::new()),
            transport: std::sync::Weak::new(),
        }));

        let task = tokio::spawn({
            let control = control.clone();
            async move { control.pause().await }
        });
        let ticket = pause_requests.recv().await.unwrap();
        assert!(preview.borrow().is_none());
        assert!(permit.cancellation.is_cancelled());
        assert!(!lease.cancellation.is_cancelled());
        assert_eq!(
            control.resume().await.unwrap_err().code,
            ErrorCode::DesktopBusy
        );
        assert!(control.stop());
        drop(ticket);
        assert_eq!(
            task.await.unwrap().unwrap_err().code,
            ErrorCode::SessionClosed
        );
        assert!(lease.owner_holds.load(Ordering::Acquire));
        assert!(!lease.publish_current(&observation("late"), &permit));
        assert!(preview.borrow().is_none());
    }

    #[tokio::test]
    async fn disconnect_revokes_the_grant_without_cancelling_the_owner_run() {
        let control = ComputerUseControl::default();
        let connection = CancellationToken::new();
        let receiver = control.subscribe();
        let run = control.with_remote_connection(connection.clone(), async {
            let lease = control.begin().unwrap();
            lease.publish(&observation("one"));
            assert!(receiver.borrow().is_some());

            connection.cancel();
            lease.cancellation.cancelled().await;
            assert!(receiver.borrow().is_none());
            assert!(!control.can_acquire_grant());
            assert!(control.begin().is_none());
            assert!(control.is_available());
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), run)
            .await
            .unwrap();
        assert!(control.begin().is_some());
    }

    #[test]
    fn stopping_a_lease_clears_its_preview_and_rejects_late_frames() {
        let control = ComputerUseControl::default();
        let receiver = control.subscribe();
        let lease = control.begin().unwrap();
        let frame = observation("one");
        lease.publish(&frame);
        assert!(receiver.borrow().is_some());
        assert!(control.stop());
        assert!(lease.cancellation.is_cancelled());
        lease.publish(&frame);
        assert!(receiver.borrow().is_none());
        assert!(!control.stop());

        let next = control.begin().unwrap();
        drop(lease);
        next.publish(&frame);
        assert_eq!(
            receiver.borrow().as_ref().unwrap().desktop_session_id,
            next.id
        );
    }

    #[test]
    fn a_late_initial_reply_cannot_publish_after_stop_or_replacement() {
        let open = |lease: &ComputerUseLease, frame_id: &str| {
            let Reply::Observation { frame } = observation(frame_id) else {
                unreachable!()
            };
            Reply::Session {
                session: SessionInfo {
                    desktop_session_id: lease.id.clone(),
                    state: SessionState::Active,
                    access: Access::Observe,
                    scope: Scope::TestDesktop,
                    target: None,
                    capabilities: Capabilities::default(),
                },
                frame: Some(frame),
            }
        };
        let control = ComputerUseControl::default();
        let receiver = control.subscribe();
        let stopped = control.begin().unwrap();
        assert!(control.stop());
        assert!(!stopped.publish(&open(&stopped, "stopped")));
        assert!(control.snapshot().is_none());
        assert!(receiver.borrow().is_none());

        let replaced = control.begin().unwrap();
        let current = control.begin().unwrap();
        assert!(!replaced.publish(&open(&replaced, "replaced")));
        assert!(control.snapshot().is_none());
        assert!(receiver.borrow().is_none());
        assert!(current.publish(&open(&current, "current")));
        assert!(!replaced.publish(&open(&replaced, "still-replaced")));
        assert_eq!(control.snapshot().unwrap().desktop_session_id, current.id);
        assert_eq!(
            receiver.borrow().as_ref().unwrap().frame.frame_id,
            "current"
        );
    }

    #[test]
    fn a_shared_worker_revokes_existing_grants_and_rejects_new_ones() {
        let control = ComputerUseControl::default();
        let lease = control.begin().unwrap();
        control.disable_for_shared_session();
        assert!(lease.cancellation.is_cancelled());
        assert!(!control.is_available());
        assert!(control.begin().is_none());
    }
}
