//! Applies an authorized desktop scope, owns frame coordinates, and orders input.

use std::{
    borrow::Cow,
    collections::HashSet,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::protocol::computer_use::{
    ACCESSIBILITY_ACTION_PROTOCOL_VERSION, Access, ActResult, Action, ActionOutcome, Capabilities,
    Crop, Delivery, ErrorCode, Failure, Frame, Grant, InvokableElement, MAX_ACTIONS, MAX_BATCH_MS,
    MAX_DRAG_POINTS, MAX_TEXT_BYTES, Observation, PROTOCOL_VERSION, Point, Reply, Request, Scope,
    SessionInfo, SessionState, Target, TargetKind, TypeMethod,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ExtendedColorType, ImageEncoder, RgbaImage, codecs::png::PngEncoder, imageops};
use uuid::Uuid;

use crate::desktop::{Backend, Capture, Geometry, Input};

const MAX_CAPTURE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 8192;
const MAX_SCROLL_STEPS: u32 = 32;
const CANCEL_POLL: Duration = Duration::from_millis(10);
const ACCESSIBILITY_SNAPSHOT_LIFETIME: Duration = Duration::from_secs(60);
const MAX_INVOKABLE_NODES: usize = 128;

pub(crate) fn validate_grant_parameters(id: &str, width: u32, height: u32) -> Result<(), Failure> {
    if id.is_empty()
        || !(1..=MAX_IMAGE_SIDE).contains(&width)
        || !(1..=MAX_IMAGE_SIDE).contains(&height)
    {
        return Err(Failure::new(
            ErrorCode::InvalidRequest,
            "Desktop grant requires an ID and valid image dimensions.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_clipboard_access(
    access: Access,
    clipboard_write: bool,
) -> Result<(), Failure> {
    if clipboard_write && access != Access::Control {
        return Err(Failure::new(
            ErrorCode::InvalidRequest,
            "Clipboard writes require desktop control access.",
        ));
    }
    Ok(())
}

/// Backends use this when they know whether a failed operation sent input.
#[derive(Debug)]
pub struct BackendInputFailure {
    pub error: Failure,
    pub delivery: Delivery,
}

impl fmt::Display for BackendInputFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.error.message)
    }
}

impl std::error::Error for BackendInputFailure {}

/// A backend connection and the grant that bounds every action on it.
pub struct DesktopSession {
    backend: Box<dyn Backend>,
    grant: Grant,
    state: SessionState,
    backend_closed: bool,
    user_paused: bool,
    target: Option<Target>,
    captured: Option<ObservedCapture>,
    accessibility_snapshot: Option<InteractiveSnapshot>,
}

#[derive(Clone, Copy)]
pub(crate) struct OperationCancellation<'a> {
    pub(crate) interrupted: &'a AtomicBool,
    pub(crate) hard: &'a AtomicBool,
}

impl OperationCancellation<'_> {
    fn hard_cancelled(self) -> bool {
        self.hard.load(Ordering::Acquire)
    }

    fn interrupted(self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }
}

struct InteractiveSnapshot {
    id: String,
    target_id: String,
    observed_at: Instant,
    invokable: Vec<InvokableElement>,
}

impl DesktopSession {
    /// Opens a session after the caller has authorized a particular desktop or target.
    pub fn open(backend: Box<dyn Backend>, grant: Grant) -> Result<(Self, Reply), Failure> {
        validate_grant_parameters(
            &grant.desktop_session_id,
            grant.max_image_width,
            grant.max_image_height,
        )?;
        validate_clipboard_access(grant.access, grant.clipboard_write)?;

        let mut desktop = Self {
            backend,
            grant,
            state: SessionState::Active,
            backend_closed: false,
            user_paused: false,
            target: None,
            captured: None,
            accessibility_snapshot: None,
        };
        desktop.validate_grant()?;
        if desktop.grant.access == Access::Control {
            let capabilities = desktop.capabilities();
            if !capabilities.pointer && !capabilities.keyboard && !capabilities.text {
                return Err(Failure::new(
                    ErrorCode::CapabilityUnavailable,
                    "This desktop scope only supports observe access.",
                ));
            }
        }

        let targets = desktop.targets()?;
        desktop.target = targets
            .iter()
            .find(|target| target.kind == TargetKind::Display)
            .or_else(|| targets.first())
            .cloned();
        if desktop.target.is_none() && desktop.grant.scope != Scope::TestDesktop {
            return Err(Failure::new(
                ErrorCode::TargetChanged,
                "The authorized desktop target is unavailable.",
            ));
        }

        let mut frame = None;
        if desktop.target.is_some() {
            frame = Some(desktop.observe(None)?);
        }
        let reply = Reply::Session {
            session: desktop.session_info(),
            frame,
        };
        Ok((desktop, reply))
    }

    pub fn desktop_session_id(&self) -> &str {
        &self.grant.desktop_session_id
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state == SessionState::Closed
    }

    pub(crate) fn is_user_paused(&self) -> bool {
        self.user_paused && !self.is_closed()
    }

    /// Checks the scope and session identity again at the point of use.
    pub fn execute(&mut self, request: Request, cancelled: &AtomicBool) -> Reply {
        self.execute_with_protocol_version(request, cancelled, PROTOCOL_VERSION)
    }

    pub(crate) fn execute_with_protocol_version(
        &mut self,
        request: Request,
        cancelled: &AtomicBool,
        protocol_version: u32,
    ) -> Reply {
        self.execute_with_cancellation(
            request,
            OperationCancellation {
                interrupted: cancelled,
                hard: cancelled,
            },
            protocol_version,
        )
    }

    pub(crate) fn execute_with_cancellation(
        &mut self,
        request: Request,
        cancellation: OperationCancellation<'_>,
        protocol_version: u32,
    ) -> Reply {
        self.execute_request(request, cancellation, protocol_version)
            .unwrap_or_else(|error| Reply::Error { error })
    }

    fn execute_request(
        &mut self,
        request: Request,
        cancellation: OperationCancellation<'_>,
        protocol_version: u32,
    ) -> Result<Reply, Failure> {
        let desktop_session_id = request
            .desktop_session_id()
            .ok_or_else(|| invalid_action("Open requires a new desktop grant."))?;
        if desktop_session_id != self.desktop_session_id() {
            return Err(Failure::new(
                ErrorCode::PermissionDenied,
                "Desktop session ID does not match this grant.",
            ));
        }
        if matches!(request, Request::Close { .. }) {
            self.close()?;
            return Ok(self.session_reply(None));
        }
        self.check_cancellation(cancellation)?;
        let authorization = self.validate_grant();
        if matches!(request, Request::Status { .. }) {
            return Ok(self.session_reply(None));
        }
        authorization?;
        self.require_open()?;
        if self.user_paused {
            return Err(user_paused_failure());
        }

        if protocol_version < request.minimum_protocol_version() {
            return Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "This desktop helper protocol version does not support the requested action.",
            ));
        }

        let may_send_input = request.sends_input();
        let reply = match request {
            Request::Targets { .. } => Ok(Reply::Targets {
                targets: self.targets()?,
            }),
            Request::Select { target_id, .. } => {
                let target = self
                    .targets()?
                    .into_iter()
                    .find(|target| target.id == target_id)
                    .ok_or_else(|| {
                        Failure::new(
                            ErrorCode::TargetChanged,
                            "Target is unavailable in the authorized desktop scope.",
                        )
                    })?;
                self.invalidate_accessibility_snapshot();
                self.target = Some(target);
                let frame = self.observe(None)?;
                Ok(self.session_reply(Some(frame)))
            }
            Request::Observe { crop, .. } => Ok(Reply::Observation {
                frame: self.observe(crop.as_ref())?,
            }),
            Request::Accessibility { .. } => {
                self.accessibility(cancellation.interrupted, protocol_version)
            }
            Request::Act {
                frame_id,
                actions,
                observe_after,
                ..
            } => Ok(Reply::Act {
                result: self.act(&frame_id, actions, observe_after, cancellation),
            }),
            Request::Invoke {
                snapshot_id,
                element_id,
                observe_after,
                ..
            } => Ok(Reply::Act {
                result: self.invoke(&snapshot_id, &element_id, observe_after, cancellation),
            }),
            Request::Open { .. } | Request::Status { .. } | Request::Close { .. } => unreachable!(),
        };
        if !may_send_input {
            self.check_cancellation(cancellation)?;
        }
        reply
    }

    pub(crate) fn pause(
        &mut self,
        cancellation: OperationCancellation<'_>,
    ) -> Result<Reply, Failure> {
        self.check_cancellation(cancellation)?;
        self.require_open()?;
        self.validate_grant()?;
        if self.user_paused {
            return Ok(self.session_reply(None));
        }
        if self.backend.release().is_err() {
            let _ = self.close();
            return Err(Failure::new(
                ErrorCode::SessionClosed,
                "The desktop session closed because input release could not be confirmed.",
            ));
        }
        self.check_cancellation(cancellation)?;
        self.validate_grant()?;
        self.clear_observation();
        self.user_paused = true;
        self.state = SessionState::Paused;
        Ok(self.session_reply(None))
    }

    pub(crate) fn resume(
        &mut self,
        cancellation: OperationCancellation<'_>,
    ) -> Result<Reply, Failure> {
        self.check_cancellation(cancellation)?;
        self.require_open()?;
        self.validate_grant()?;
        if !self.user_paused {
            return Err(invalid_action(
                "The user has not paused this desktop session.",
            ));
        }
        let frame = self.observe(None)?;
        self.validate_grant()?;
        if let Err(error) = self.check_cancellation(cancellation) {
            if !self.is_closed() {
                self.clear_observation();
                self.state = SessionState::Paused;
            }
            return Err(error);
        }
        self.user_paused = false;
        Ok(self.session_reply(Some(frame)))
    }

    fn check_cancellation(
        &mut self,
        cancellation: OperationCancellation<'_>,
    ) -> Result<(), Failure> {
        if cancellation.hard_cancelled() {
            self.close()?;
            return Err(cancelled_failure());
        }
        if cancellation.interrupted() {
            return Err(user_paused_failure());
        }
        Ok(())
    }

    fn require_open(&self) -> Result<(), Failure> {
        if self.is_closed() {
            return Err(Failure::new(
                ErrorCode::SessionClosed,
                "Desktop session is closed.",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_grant(&mut self) -> Result<(), Failure> {
        if self.is_closed() {
            return Ok(());
        }
        if let Err(error) = self.backend.validate_grant(&self.grant) {
            let mut message = format!("Desktop authorization ended: {error}.");
            if self.close().is_err() {
                message.push_str(" Input release could not be confirmed.");
            }
            return Err(Failure::new(ErrorCode::SessionClosed, message));
        }
        if self
            .accessibility_snapshot
            .as_ref()
            .is_some_and(|snapshot| {
                snapshot.observed_at.elapsed() >= ACCESSIBILITY_SNAPSHOT_LIFETIME
            })
        {
            self.invalidate_accessibility_snapshot();
        }
        Ok(())
    }

    /// Releases input owned by the session even if no frame has been captured.
    pub fn close(&mut self) -> Result<(), Failure> {
        if self.backend_closed {
            return Ok(());
        }
        if !self.is_closed() {
            self.state = SessionState::Closed;
            self.clear_observation();
            self.target = None;
        }
        self.backend.close().map_err(|_| {
            Failure::new(
                ErrorCode::BackendUnavailable,
                "Desktop backend could not confirm input release.",
            )
        })?;
        self.backend_closed = true;
        Ok(())
    }

    fn clear_observation(&mut self) {
        self.captured = None;
        self.invalidate_accessibility_snapshot();
    }

    fn session_reply(&self, frame: Option<Frame>) -> Reply {
        Reply::Session {
            session: self.session_info(),
            frame,
        }
    }

    fn session_info(&self) -> SessionInfo {
        SessionInfo {
            desktop_session_id: self.grant.desktop_session_id.clone(),
            state: self.state,
            access: self.grant.access,
            scope: self.grant.scope.clone(),
            target: self.target.clone(),
            capabilities: self.capabilities(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        if self.grant.access == Access::Observe
            || self.state == SessionState::Closed
            || self.user_paused
        {
            return Capabilities::default();
        }
        let mut capabilities = self.backend.capabilities();
        if matches!(self.grant.scope, Scope::Target { .. }) && !capabilities.window_control {
            return Capabilities::default();
        }
        capabilities.clipboard_write =
            self.grant.clipboard_write && self.backend.clipboard_paste_supported();
        capabilities
    }

    fn accessibility(
        &mut self,
        cancelled: &AtomicBool,
        protocol_version: u32,
    ) -> Result<Reply, Failure> {
        self.invalidate_accessibility_snapshot();
        let target = self.target.as_ref().ok_or_else(|| {
            Failure::new(
                ErrorCode::TargetChanged,
                "An accessibility tree requires a selected desktop target.",
            )
        })?;
        let snapshot_id = Uuid::new_v4().to_string();
        if protocol_version < ACCESSIBILITY_ACTION_PROTOCOL_VERSION
            || !self.can_invoke_accessibility()
        {
            return self
                .backend
                .accessibility(target, cancelled)
                .map(|tree| Reply::Accessibility { snapshot_id, tree });
        }

        let observed = self
            .backend
            .accessibility_snapshot(target, cancelled)
            .inspect_err(|_| {
                self.backend.discard_accessibility_snapshot();
            })?;
        let mut seen = HashSet::new();
        let invokable: Vec<_> = observed
            .invokable_nodes
            .into_iter()
            .filter(|index| *index < observed.tree.nodes.len() && seen.insert(*index))
            .take(MAX_INVOKABLE_NODES)
            .map(|node_index| InvokableElement {
                node_index,
                element_id: Uuid::new_v4().to_string(),
            })
            .collect();
        let tree = observed.tree;
        if invokable.is_empty() {
            self.backend.discard_accessibility_snapshot();
            return Ok(Reply::Accessibility { snapshot_id, tree });
        }
        self.accessibility_snapshot = Some(InteractiveSnapshot {
            id: snapshot_id.clone(),
            target_id: target.id.clone(),
            observed_at: Instant::now(),
            invokable: invokable.clone(),
        });
        Ok(Reply::AccessibilityInteractive {
            snapshot_id,
            tree,
            invokable,
        })
    }

    fn can_invoke_accessibility(&self) -> bool {
        self.grant.access == Access::Control
            && self.state == SessionState::Active
            && (!matches!(self.grant.scope, Scope::Target { .. })
                || self.capabilities().window_control)
    }

    fn invalidate_accessibility_snapshot(&mut self) {
        if self.accessibility_snapshot.take().is_some() {
            self.backend.discard_accessibility_snapshot();
        }
    }

    fn targets(&mut self) -> Result<Vec<Target>, Failure> {
        let mut targets = self.backend.targets().map_err(|error| {
            Failure::new(
                ErrorCode::BackendUnavailable,
                format!("Could not list desktop targets: {error}"),
            )
        })?;
        targets.retain(|target| match &self.grant.scope {
            Scope::Target { target_id } => {
                target.id == *target_id
                    && (target.kind == TargetKind::Window
                        || (target.kind == TargetKind::Surface
                            && self.grant.access == Access::Observe))
            }
            Scope::Display { target_id } => {
                target.kind == TargetKind::Display && target.id == *target_id
            }
            Scope::TestDesktop => target.kind != TargetKind::Surface,
        });
        Ok(targets)
    }

    fn observe(&mut self, crop: Option<&Crop>) -> Result<Frame, Failure> {
        let limits = (self.grant.max_image_width, self.grant.max_image_height);
        if let Some(crop) = crop {
            let observed = self.captured.as_mut().ok_or_else(frame_stale)?;
            if crop.frame_id != observed.full.id {
                return Err(frame_stale());
            }
            let region = observed.full.crop(crop)?;
            let (frame, mapping) = frame(&observed.raw.image, region, limits, true)?;
            observed.crop = Some(mapping);
            return Ok(frame);
        }

        self.captured = None;
        let target = self.target.as_ref().ok_or_else(|| {
            Failure::new(
                ErrorCode::TargetChanged,
                "A screenshot requires a selected desktop target.",
            )
        })?;
        let raw = self.backend.capture(target).map_err(|error| {
            self.pause_after_capture_loss();
            Failure::new(
                ErrorCode::CaptureUnavailable,
                format!("Desktop screenshot failed: {error}"),
            )
        })?;
        let (width, height) = raw.image.dimensions();
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > MAX_CAPTURE_PIXELS
            || (width, height) != (raw.geometry.width, raw.geometry.height)
        {
            self.pause_after_capture_loss();
            return Err(Failure::new(
                ErrorCode::CaptureUnavailable,
                "The capture dimensions are invalid or do not match its geometry.",
            ));
        }
        let region = Region {
            x: 0,
            y: 0,
            width,
            height,
        };
        let (frame, full) = frame(&raw.image, region, limits, false).inspect_err(|_| {
            self.pause_after_capture_loss();
        })?;
        self.captured = Some(ObservedCapture {
            raw,
            full,
            crop: None,
        });
        self.state = SessionState::Active;
        Ok(frame)
    }

    fn pause_after_capture_loss(&mut self) {
        self.invalidate_accessibility_snapshot();
        self.state = SessionState::Paused;
    }

    fn act(
        &mut self,
        frame_id: &str,
        actions: Vec<Action>,
        observe_after: bool,
        cancellation: OperationCancellation<'_>,
    ) -> ActResult {
        let (target, geometry, actions) = match self.prepare_actions(frame_id, actions) {
            Ok(prepared) => prepared,
            Err(error) => return action_not_sent(error),
        };

        // A frame used for input may no longer represent the UI, even if the backend
        // loses its reply after delivering an event.
        self.clear_observation();
        let cancelled = cancellation.interrupted;
        let deadline = Instant::now() + Duration::from_millis(u64::from(MAX_BATCH_MS));
        let batch_cancelled = AtomicBool::new(cancelled.load(Ordering::Acquire));
        let result = thread::scope(|scope| {
            let (done, finished) = mpsc::channel::<()>();
            let batch_cancelled = &batch_cancelled;
            scope.spawn(move || {
                loop {
                    if check_active(cancelled, deadline).is_err() {
                        batch_cancelled.store(true, Ordering::Release);
                        break;
                    }
                    if !matches!(
                        finished.recv_timeout(CANCEL_POLL),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            });
            let result =
                self.dispatch_batch(&target, geometry, &actions, batch_cancelled, deadline);
            drop(done);
            result
        });
        self.finish_action(result, observe_after, cancellation)
    }

    fn invoke(
        &mut self,
        snapshot_id: &str,
        element_id: &str,
        observe_after: bool,
        cancellation: OperationCancellation<'_>,
    ) -> ActResult {
        if self.grant.access != Access::Control {
            return action_not_sent(Failure::new(
                ErrorCode::PermissionDenied,
                "This is an observation-only desktop session.",
            ));
        }
        if !self.can_invoke_accessibility() {
            return action_not_sent(snapshot_stale());
        }
        if let Err(error) = self.check_cancellation(cancellation) {
            return action_not_sent(error);
        }
        let Some(target) = &self.target else {
            return action_not_sent(snapshot_stale());
        };
        let Some(snapshot) = self
            .accessibility_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.id == snapshot_id && snapshot.target_id == target.id)
        else {
            return action_not_sent(snapshot_stale());
        };
        let Some(element) = snapshot
            .invokable
            .iter()
            .find(|entry| entry.element_id == element_id)
        else {
            return action_not_sent(snapshot_stale());
        };
        let node_index = element.node_index;

        // Consume the model's reference before dispatch while keeping the backend's native handle
        // alive for this call. Both must be discarded even if dispatch is uncertain.
        self.accessibility_snapshot = None;
        self.captured = None;
        let dispatch =
            self.backend
                .invoke_accessibility(target, node_index, cancellation.interrupted);
        self.backend.discard_accessibility_snapshot();
        let result = match dispatch {
            Ok(()) => ActResult {
                outcome: ActionOutcome::Completed,
                completed_actions: 1,
                delivery: Delivery::Sent,
                observation: Observation::Skipped,
                frame: None,
                failed_action_index: None,
                error: None,
            },
            Err(failure) => {
                self.state = SessionState::Paused;
                let mut result = action_not_sent(failure.error);
                result.delivery = failure.delivery;
                result.failed_action_index = Some(0);
                result
            }
        };
        self.finish_action(result, observe_after, cancellation)
    }

    fn finish_action(
        &mut self,
        mut result: ActResult,
        observe_after: bool,
        cancellation: OperationCancellation<'_>,
    ) -> ActResult {
        if cancellation.hard_cancelled() || cancellation.interrupted() {
            self.finish_interrupted_action(&mut result, observe_after, cancellation);
        } else if let Err(error) = self.validate_grant() {
            if observe_after {
                result.observation = Observation::Unavailable;
            }
            result.error.get_or_insert(error);
        } else if let Some(error) = &mut result.error
            && self.backend.release().is_err()
        {
            // Do not give the model a usable new frame while an old input may be held.
            let _ = self.close();
            error.message.push_str(
                " The desktop session closed because input release could not be confirmed.",
            );
        } else if observe_after {
            let observation = self.observe(None);
            if cancellation.hard_cancelled() || cancellation.interrupted() {
                self.finish_interrupted_action(&mut result, observe_after, cancellation);
            } else {
                match observation {
                    Ok(frame) => {
                        result.observation = Observation::Fresh;
                        result.frame = Some(frame);
                    }
                    Err(error) => {
                        result.observation = Observation::Unavailable;
                        if result.error.is_none() {
                            result.error = Some(error);
                        }
                    }
                }
            }
        }
        result
    }

    fn finish_interrupted_action(
        &mut self,
        result: &mut ActResult,
        observe_after: bool,
        cancellation: OperationCancellation<'_>,
    ) {
        if cancellation.hard_cancelled() {
            let _ = self.close();
            return;
        }
        self.clear_observation();
        if observe_after {
            result.observation = Observation::Unavailable;
        }
        if result
            .error
            .as_ref()
            .is_some_and(|error| error.code == ErrorCode::Cancelled)
        {
            result.error = Some(user_paused_failure());
        }
    }

    fn dispatch_batch(
        &mut self,
        target: &Target,
        geometry: Geometry,
        actions: &[PreparedAction],
        cancelled: &AtomicBool,
        deadline: Instant,
    ) -> ActResult {
        let mut result = ActResult {
            outcome: ActionOutcome::Completed,
            completed_actions: 0,
            delivery: Delivery::NotSent,
            observation: Observation::Skipped,
            frame: None,
            failed_action_index: None,
            error: None,
        };

        for (index, action) in actions.iter().enumerate() {
            let mut failure_delivery = Delivery::NotSent;
            let failure = check_active(cancelled, deadline).and_then(|()| {
                let dispatched = match action {
                    PreparedAction::Wait(duration) => return wait(*duration, cancelled, deadline),
                    PreparedAction::Input(input) => self.backend.perform(target, geometry, input, cancelled),
                    PreparedAction::Paste(text) => self.backend.paste(target, geometry, text, cancelled),
                };
                match dispatched {
                    Ok(()) => {
                        result.delivery = Delivery::Sent;
                        Ok(())
                    }
                    Err(error) => {
                        let (failure, delivery) = match error.downcast::<BackendInputFailure>() {
                            Ok(error) => (error.error, error.delivery),
                            Err(_) => (
                                Failure::new(ErrorCode::DeliveryUnknown, "Desktop input delivery could not be confirmed. A retry can duplicate the input. A new screenshot shows the current state."),
                                Delivery::Unknown,
                            ),
                        };
                        failure_delivery = delivery;
                        Err(failure)
                    }
                }
            });
            if let Err(error) = failure {
                // On a partial batch this describes the failed action. Earlier
                // successful input is already accounted for in completed_actions.
                result.delivery = failure_delivery;
                result.outcome = if index == 0 {
                    ActionOutcome::Failed
                } else {
                    ActionOutcome::Partial
                };
                result.failed_action_index = Some(index);
                result.error = Some(error);
                self.state = SessionState::Paused;
                break;
            }
            result.completed_actions += 1;
        }
        result
    }

    fn prepare_actions(
        &self,
        frame_id: &str,
        actions: Vec<Action>,
    ) -> Result<(Target, Geometry, Vec<PreparedAction>), Failure> {
        if self.grant.access != Access::Control {
            return Err(Failure::new(
                ErrorCode::PermissionDenied,
                "This is an observation-only desktop session.",
            ));
        }
        if self.state != SessionState::Active {
            return Err(frame_stale());
        }
        if actions.is_empty() || actions.len() > MAX_ACTIONS {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                format!("A desktop batch must contain 1 to {MAX_ACTIONS} actions."),
            ));
        }
        let observed = self.captured.as_ref().ok_or_else(frame_stale)?;
        let mapping = observed.mapping(frame_id).ok_or_else(frame_stale)?;
        let target = self.target.clone().ok_or_else(frame_stale)?;
        let capabilities = self.capabilities();
        let mut total_delay = 0u64;
        let mut prepared = Vec::with_capacity(actions.len());
        for action in actions {
            let (action, delay_ms) = prepare_action(action, mapping, capabilities)?;
            total_delay = total_delay.saturating_add(u64::from(delay_ms));
            if total_delay >= u64::from(MAX_BATCH_MS) {
                return Err(invalid_action(
                    "The requested waits and key holds exceed the batch time limit.",
                ));
            }
            prepared.push(action);
        }
        Ok((target, observed.raw.geometry, prepared))
    }
}

impl Drop for DesktopSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn action_not_sent(error: Failure) -> ActResult {
    ActResult {
        outcome: ActionOutcome::Failed,
        completed_actions: 0,
        delivery: Delivery::NotSent,
        observation: Observation::Skipped,
        frame: None,
        failed_action_index: None,
        error: Some(error),
    }
}

fn snapshot_stale() -> Failure {
    Failure::new(
        ErrorCode::SnapshotStale,
        "The accessibility element is no longer available. A current snapshot identifies elements available for invocation.",
    )
}

enum PreparedAction {
    Input(Input),
    Paste(String),
    Wait(Duration),
}

fn prepare_action(
    action: Action,
    mapping: &FrameMapping,
    capabilities: Capabilities,
) -> Result<(PreparedAction, u32), Failure> {
    let (input, delay_ms) = match action {
        Action::Move { x, y } => {
            require_capability(capabilities.pointer, "pointer")?;
            (
                Input::Move {
                    point: mapping.point(x, y)?,
                },
                0,
            )
        }
        Action::Click {
            x,
            y,
            button,
            count,
        } => {
            require_capability(capabilities.pointer, "pointer")?;
            if !(1..=2).contains(&count) {
                return Err(invalid_action("Click count must be 1 or 2."));
            }
            (
                Input::Click {
                    point: mapping.point(x, y)?,
                    button,
                    count,
                },
                0,
            )
        }
        Action::Drag { path } => {
            require_capability(capabilities.pointer, "pointer")?;
            if !(2..=MAX_DRAG_POINTS).contains(&path.len()) {
                return Err(invalid_action("Drag path must contain 2 to 64 points."));
            }
            let path = path
                .into_iter()
                .map(|point| mapping.point(point.x, point.y))
                .collect::<Result<Vec<_>, _>>()?;
            (Input::Drag { path }, 0)
        }
        Action::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => {
            require_capability(capabilities.pointer, "pointer")?;
            if delta_x
                .unsigned_abs()
                .saturating_add(delta_y.unsigned_abs())
                > MAX_SCROLL_STEPS
            {
                return Err(invalid_action("Scroll action is limited to 32 steps."));
            }
            (
                Input::Scroll {
                    point: mapping.point(x, y)?,
                    delta_x,
                    delta_y,
                },
                0,
            )
        }
        Action::Keypress {
            key,
            modifiers,
            hold_ms,
        } => {
            require_capability(capabilities.keyboard, "keyboard")?;
            if key.is_empty() || key.len() > 32 || key.chars().any(char::is_control) {
                return Err(invalid_action("Keypress requires a valid key name."));
            }
            for (index, modifier) in modifiers.iter().enumerate() {
                if modifiers[..index].contains(modifier) {
                    return Err(invalid_action("Keypress modifiers must be unique."));
                }
            }
            (
                Input::Keypress {
                    key,
                    modifiers,
                    hold_ms,
                },
                hold_ms,
            )
        }
        Action::Type { text, method } => {
            match method {
                TypeMethod::Keyboard => require_capability(capabilities.text, "text input")?,
                TypeMethod::Paste => {
                    require_capability(capabilities.clipboard_write, "clipboard writes")?
                }
            }
            if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.chars().any(char::is_control)
            {
                return Err(invalid_action(
                    "Text input is limited to 4 KiB of printable text. keypress supports control keys.",
                ));
            }
            if method == TypeMethod::Paste {
                return Ok((PreparedAction::Paste(text), 0));
            }
            (Input::Type { text }, 0)
        }
        Action::Wait { duration_ms } => {
            return Ok((
                PreparedAction::Wait(Duration::from_millis(u64::from(duration_ms))),
                duration_ms,
            ));
        }
    };
    Ok((PreparedAction::Input(input), delay_ms))
}

fn require_capability(supported: bool, action: &str) -> Result<(), Failure> {
    if supported {
        Ok(())
    } else {
        Err(Failure::new(
            ErrorCode::CapabilityUnavailable,
            format!("Desktop grant does not support {action}."),
        ))
    }
}

fn invalid_action(message: &'static str) -> Failure {
    Failure::new(ErrorCode::InvalidRequest, message)
}

fn cancelled_failure() -> Failure {
    Failure::new(ErrorCode::Cancelled, "Desktop session was cancelled.")
}

pub(crate) fn user_paused_failure() -> Failure {
    Failure::new(
        ErrorCode::UserPaused,
        "The user paused this desktop session. Only the user can resume it.",
    )
}

fn check_active(cancelled: &AtomicBool, deadline: Instant) -> Result<(), Failure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(cancelled_failure());
    }
    if Instant::now() >= deadline {
        return Err(Failure::new(
            ErrorCode::Cancelled,
            "Desktop batch time limit elapsed.",
        ));
    }
    Ok(())
}

fn wait(duration: Duration, cancelled: &AtomicBool, deadline: Instant) -> Result<(), Failure> {
    let end = Instant::now() + duration;
    loop {
        check_active(cancelled, deadline)?;
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(CANCEL_POLL));
    }
}

struct ObservedCapture {
    raw: Capture,
    full: FrameMapping,
    crop: Option<FrameMapping>,
}

impl ObservedCapture {
    fn mapping(&self, frame_id: &str) -> Option<&FrameMapping> {
        if self.full.id == frame_id {
            Some(&self.full)
        } else {
            self.crop.as_ref().filter(|crop| crop.id == frame_id)
        }
    }
}

#[derive(Clone, Copy)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct FrameMapping {
    id: String,
    region: Region,
    width: u32,
    height: u32,
}

impl FrameMapping {
    fn point(&self, x: u32, y: u32) -> Result<Point, Failure> {
        if x >= self.width || y >= self.height {
            return Err(invalid_action(
                "Pointer coordinates are outside the screenshot.",
            ));
        }
        let map = |point: u32, source: u32, displayed: u32| {
            (((2 * u64::from(point) + 1) * u64::from(source)) / (2 * u64::from(displayed))) as u32
        };
        Ok(Point {
            x: self.region.x + map(x, self.region.width, self.width),
            y: self.region.y + map(y, self.region.height, self.height),
        })
    }

    fn crop(&self, crop: &Crop) -> Result<Region, Failure> {
        let right = crop
            .x
            .checked_add(crop.width)
            .filter(|right| *right <= self.width);
        let bottom = crop
            .y
            .checked_add(crop.height)
            .filter(|bottom| *bottom <= self.height);
        let (Some(right), Some(bottom)) = (right, bottom) else {
            return Err(invalid_action("Crop is outside the screenshot."));
        };
        if crop.width == 0 || crop.height == 0 {
            return Err(invalid_action("Crop must have positive width and height."));
        }
        let edge = |displayed: u32, full: u32, current_width: u32, ceil| {
            let numerator = u64::from(displayed) * u64::from(full);
            let denom = u64::from(current_width);
            if ceil {
                numerator.div_ceil(denom) as u32
            } else {
                (numerator / denom) as u32
            }
        };
        let x = edge(crop.x, self.region.width, self.width, false);
        let y = edge(crop.y, self.region.height, self.height, false);
        Ok(Region {
            x: self.region.x + x,
            y: self.region.y + y,
            width: edge(right, self.region.width, self.width, true) - x,
            height: edge(bottom, self.region.height, self.height, true) - y,
        })
    }
}

fn frame_stale() -> Failure {
    Failure::new(
        ErrorCode::FrameStale,
        "Input requires a current screenshot of the selected desktop target.",
    )
}

fn frame(
    image: &RgbaImage,
    region: Region,
    limits: (u32, u32),
    enlarge: bool,
) -> Result<(Frame, FrameMapping), Failure> {
    let size = (region.width, region.height);
    let pixels = if size == image.dimensions() {
        Cow::Borrowed(image)
    } else {
        Cow::Owned(
            imageops::crop_imm(image, region.x, region.y, region.width, region.height).to_image(),
        )
    };
    let fitted_size = if enlarge {
        let (width, height) = fit_image((region.width * 2, region.height * 2), limits);
        (width, height)
    } else {
        fit_image(size, limits)
    };
    let (mut width, mut height) = fitted_size;
    loop {
        let resized = if (width, height) == pixels.dimensions() {
            None
        } else {
            Some(imageops::resize(
                &*pixels,
                width,
                height,
                imageops::FilterType::Triangle,
            ))
        };
        let image = resized.as_ref().unwrap_or(&pixels);
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
            .map_err(|error| {
                Failure::new(
                    ErrorCode::CaptureUnavailable,
                    format!("Could not encode desktop screenshot: {error}"),
                )
            })?;
        if png.len() <= MAX_IMAGE_BYTES {
            let id = Uuid::new_v4().to_string();
            return Ok((
                Frame {
                    frame_id: id.clone(),
                    width,
                    height,
                    data: STANDARD.encode(png),
                    mime_type: "image/png".to_owned(),
                },
                FrameMapping {
                    id,
                    region,
                    width,
                    height,
                },
            ));
        }
        width = (width * 3 / 4).max(1);
        height = (height * 3 / 4).max(1);
    }
}

fn fit_image(size: (u32, u32), limits: (u32, u32)) -> (u32, u32) {
    let (width, height) = size;
    let (max_width, max_height) = limits;
    if width <= max_width && height <= max_height {
        size
    } else if u64::from(width) * u64::from(max_height) >= u64::from(height) * u64::from(max_width) {
        (
            max_width,
            ((u64::from(height) * u64::from(max_width) / u64::from(width)) as u32).max(1),
        )
    } else {
        (
            ((u64::from(width) * u64::from(max_height) / u64::from(height)) as u32).max(1),
            max_height,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::computer_use::{
        ACCESSIBILITY_PROTOCOL_VERSION, AccessibilityNode, AccessibilityTree,
    };
    use std::{cell::RefCell, rc::Rc};

    use super::*;
    use crate::desktop::{AccessibilitySnapshot, Button};

    #[derive(Default)]
    struct Calls {
        inputs: Vec<Point>,
        cancel_after_click: bool,
        pastes: Vec<String>,
        fail_after_paste_write: bool,
        accessibility_reads: Vec<String>,
        accessibility_invocations: Vec<(String, usize)>,
        captures: usize,
        releases: usize,
        fail: Option<(usize, Delivery)>,
        fail_capture: bool,
        grant_revoked: bool,
    }

    struct Desktop {
        calls: Rc<RefCell<Calls>>,
        window_control: bool,
    }

    impl Backend for Desktop {
        fn validate_grant(&mut self, _: &Grant) -> anyhow::Result<()> {
            anyhow::ensure!(!self.calls.borrow().grant_revoked, "desktop access revoked");
            Ok(())
        }

        fn targets(&mut self) -> anyhow::Result<Vec<Target>> {
            Ok(vec![
                Target {
                    id: "window".into(),
                    title: "Window".into(),
                    kind: TargetKind::Window,
                },
                Target {
                    id: "display".into(),
                    title: "Display".into(),
                    kind: TargetKind::Display,
                },
            ])
        }

        fn capture(&mut self, _: &Target) -> anyhow::Result<Capture> {
            let mut calls = self.calls.borrow_mut();
            calls.captures += 1;
            anyhow::ensure!(!calls.fail_capture, "capture unavailable");
            Ok(Capture {
                image: RgbaImage::from_pixel(160, 100, image::Rgba([23, 42, 12, 255])),
                geometry: Geometry {
                    x: -200,
                    y: 20,
                    width: 160,
                    height: 100,
                    revision: 2,
                },
            })
        }

        fn accessibility(
            &mut self,
            target: &Target,
            _: &AtomicBool,
        ) -> Result<AccessibilityTree, Failure> {
            self.calls
                .borrow_mut()
                .accessibility_reads
                .push(target.id.clone());
            Ok(AccessibilityTree {
                nodes: vec![AccessibilityNode {
                    depth: 0,
                    role: "AXWindow".to_owned(),
                    label: Some(target.title.clone()),
                    text: None,
                }],
                truncated: false,
            })
        }

        fn accessibility_snapshot(
            &mut self,
            target: &Target,
            cancelled: &AtomicBool,
        ) -> Result<AccessibilitySnapshot, Failure> {
            self.accessibility(target, cancelled)
                .map(|tree| AccessibilitySnapshot {
                    tree,
                    invokable_nodes: vec![0, 0, 1],
                })
        }

        fn invoke_accessibility(
            &mut self,
            target: &Target,
            node_index: usize,
            _: &AtomicBool,
        ) -> Result<(), BackendInputFailure> {
            self.calls
                .borrow_mut()
                .accessibility_invocations
                .push((target.id.clone(), node_index));
            Ok(())
        }

        fn perform(
            &mut self,
            _: &Target,
            geometry: Geometry,
            input: &Input,
            cancelled: &AtomicBool,
        ) -> anyhow::Result<()> {
            assert_eq!(geometry.x, -200);
            assert_eq!(geometry.revision, 2);
            let mut calls = self.calls.borrow_mut();
            if let Some((index, delivery)) = calls.fail
                && calls.inputs.len() == index
            {
                if delivery == Delivery::Unknown {
                    anyhow::bail!("transport failed");
                }
                return Err(BackendInputFailure {
                    error: Failure::new(ErrorCode::TargetChanged, "geometry changed"),
                    delivery,
                }
                .into());
            }
            let Input::Click { point, .. } = input else {
                panic!("expected a click");
            };
            calls.inputs.push(*point);
            if calls.cancel_after_click {
                cancelled.store(true, Ordering::Release);
            }
            Ok(())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                pointer: true,
                keyboard: true,
                text: true,
                window_control: self.window_control,
                clipboard_write: false,
            }
        }

        fn clipboard_paste_supported(&self) -> bool {
            true
        }

        fn paste(
            &mut self,
            _: &Target,
            _: Geometry,
            text: &str,
            _: &AtomicBool,
        ) -> anyhow::Result<()> {
            let mut calls = self.calls.borrow_mut();
            calls.pastes.push(text.to_owned());
            if calls.fail_after_paste_write {
                return Err(BackendInputFailure {
                    error: Failure::new(
                        ErrorCode::ClipboardChanged,
                        "The paste shortcut was not sent.",
                    ),
                    delivery: Delivery::NotSent,
                }
                .into());
            }
            Ok(())
        }

        fn release(&mut self) -> anyhow::Result<()> {
            self.calls.borrow_mut().releases += 1;
            Ok(())
        }
    }

    fn grant(scope: Scope, access: Access) -> Grant {
        Grant {
            desktop_session_id: "desktop".into(),
            scope,
            access,
            clipboard_write: false,
            max_image_width: 80,
            max_image_height: 50,
        }
    }

    fn open(scope: Scope, access: Access) -> (DesktopSession, Rc<RefCell<Calls>>, Frame) {
        open_grant(grant(scope, access))
    }

    fn open_grant(grant: Grant) -> (DesktopSession, Rc<RefCell<Calls>>, Frame) {
        let calls = Rc::new(RefCell::new(Calls::default()));
        let backend = Box::new(Desktop {
            calls: calls.clone(),
            window_control: false,
        });
        let (desktop, reply) = DesktopSession::open(backend, grant).unwrap();
        let Reply::Session {
            frame: Some(frame), ..
        } = reply
        else {
            panic!("expected an opening frame");
        };
        (desktop, calls, frame)
    }

    #[test]
    fn clipboard_requires_opt_in_and_validates_the_entire_batch_before_writing() {
        let paste = |text: &str| Action::Type {
            text: text.to_owned(),
            method: TypeMethod::Paste,
        };
        let cancelled = AtomicBool::new(false);
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        let denied = completed(desktop.execute(act(&frame, vec![paste("猫")], false), &cancelled));
        assert_eq!(denied.error.unwrap().code, ErrorCode::CapabilityUnavailable);
        assert!(calls.borrow().pastes.is_empty());

        let grant = Grant {
            clipboard_write: true,
            ..grant(Scope::TestDesktop, Access::Control)
        };
        let (mut desktop, calls, frame) = open_grant(grant);
        assert!(desktop.capabilities().clipboard_write);
        let mixed = completed(desktop.execute(
            act(&frame, vec![paste("猫"), paste("line\nbreak")], false),
            &cancelled,
        ));
        assert_eq!(mixed.error.unwrap().code, ErrorCode::InvalidRequest);
        assert!(calls.borrow().pastes.is_empty());

        let result = completed(desktop.execute(act(&frame, vec![paste("猫")], false), &cancelled));
        assert_eq!(result.outcome, ActionOutcome::Completed);
        assert_eq!(result.delivery, Delivery::Sent);
        assert_eq!(calls.borrow().pastes, ["猫"]);

        let stale =
            completed(desktop.execute(act(&frame, vec![paste("stale")], false), &cancelled));
        assert_eq!(stale.error.unwrap().code, ErrorCode::FrameStale);
        assert_eq!(calls.borrow().pastes, ["猫"]);
    }

    #[test]
    fn paste_preserves_the_clipboard_side_effect_when_the_shortcut_fails() {
        let (mut desktop, calls, frame) = open_grant(Grant {
            clipboard_write: true,
            ..grant(Scope::TestDesktop, Access::Control)
        });
        calls.borrow_mut().fail_after_paste_write = true;
        let result = completed(desktop.execute(
            act(
                &frame,
                vec![Action::Type {
                    text: "changed".into(),
                    method: TypeMethod::Paste,
                }],
                false,
            ),
            &AtomicBool::new(false),
        ));
        assert_eq!(result.outcome, ActionOutcome::Failed);
        assert_eq!(result.delivery, Delivery::NotSent);
        assert_eq!(result.error.unwrap().code, ErrorCode::ClipboardChanged);
        assert_eq!(calls.borrow().pastes, ["changed"]);
    }

    #[test]
    fn accessibility_reads_only_the_scoped_target_while_authorized() {
        let (mut desktop, calls, _) = open(
            Scope::Target {
                target_id: "window".to_owned(),
            },
            Access::Observe,
        );
        let cancelled = AtomicBool::new(false);
        let read = |id: &str| Request::Accessibility {
            desktop_session_id: id.to_owned(),
        };
        assert!(matches!(
            desktop.execute(read("outside-scope"), &cancelled),
            Reply::Error { error } if error.code == ErrorCode::PermissionDenied
        ));
        let Reply::Accessibility { snapshot_id, tree } =
            desktop.execute(read("desktop"), &cancelled)
        else {
            panic!("authorized observation must return the accessibility tree");
        };
        assert!(Uuid::parse_str(&snapshot_id).is_ok());
        assert_eq!(tree.nodes[0].label.as_deref(), Some("Window"));

        calls.borrow_mut().grant_revoked = true;
        assert!(matches!(
            desktop.execute(read("desktop"), &cancelled),
            Reply::Error { error } if error.code == ErrorCode::SessionClosed
        ));
        let calls = calls.borrow();
        assert_eq!(calls.accessibility_reads, ["window"]);
        assert_eq!(calls.captures, 1);
        assert!(calls.inputs.is_empty());
    }

    #[test]
    fn legacy_clients_and_observation_grants_receive_read_only_accessibility() {
        let cancelled = AtomicBool::new(false);
        let (mut observer, calls, _) = open(Scope::TestDesktop, Access::Observe);
        let (mut licensed, _, _) = open(Scope::TestDesktop, Access::Control);
        let read = || Request::Accessibility {
            desktop_session_id: "desktop".into(),
        };
        let invoke = || Request::Invoke {
            desktop_session_id: "desktop".into(),
            snapshot_id: "made-up".into(),
            element_id: "made-up".into(),
            observe_after: false,
        };
        assert!(matches!(
            observer.execute(read(), &cancelled),
            Reply::Accessibility { .. }
        ));
        let denied = completed(observer.execute(invoke(), &cancelled));
        assert_eq!(denied.delivery, Delivery::NotSent);
        assert_eq!(denied.error.unwrap().code, ErrorCode::PermissionDenied);
        assert!(calls.borrow().accessibility_invocations.is_empty());
        assert!(matches!(
            licensed.execute_with_protocol_version(
                read(),
                &cancelled,
                ACCESSIBILITY_PROTOCOL_VERSION
            ),
            Reply::Accessibility { .. }
        ));
        assert!(
            matches!(licensed.execute_with_protocol_version(invoke(), &cancelled, ACCESSIBILITY_PROTOCOL_VERSION), Reply::Error { error } if error.code == ErrorCode::CapabilityUnavailable)
        );
    }

    #[test]
    fn accessibility_elements_require_the_current_unexpired_snapshot_and_dispatch_once() {
        let cancelled = AtomicBool::new(false);
        let (mut desktop, calls, _) = open(Scope::TestDesktop, Access::Control);
        let read = |desktop: &mut DesktopSession| {
            let Reply::AccessibilityInteractive {
                snapshot_id,
                invokable,
                ..
            } = desktop.execute(
                Request::Accessibility {
                    desktop_session_id: "desktop".into(),
                },
                &cancelled,
            )
            else {
                panic!("expected an interactive snapshot");
            };
            let [element] = invokable.as_slice() else {
                panic!("expected only the valid and unique node index");
            };
            assert_eq!(element.node_index, 0);
            Request::Invoke {
                desktop_session_id: "desktop".into(),
                snapshot_id,
                element_id: element.element_id.clone(),
                observe_after: true,
            }
        };
        let assert_stale = |desktop: &mut DesktopSession, request| {
            let result = completed(desktop.execute(request, &cancelled));
            assert_eq!(result.delivery, Delivery::NotSent);
            assert_eq!(result.error.unwrap().code, ErrorCode::SnapshotStale);
        };

        let replaced = read(&mut desktop);
        let expired = read(&mut desktop);
        assert_stale(&mut desktop, replaced);
        desktop.accessibility_snapshot.as_mut().unwrap().observed_at =
            Instant::now() - ACCESSIBILITY_SNAPSHOT_LIFETIME;
        assert_stale(&mut desktop, expired);

        let before_capture_failure = read(&mut desktop);
        let observe = Request::Observe {
            desktop_session_id: "desktop".into(),
            crop: None,
        };
        calls.borrow_mut().fail_capture = true;
        assert!(matches!(
            desktop.execute(observe.clone(), &cancelled),
            Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable
        ));
        calls.borrow_mut().fail_capture = false;
        assert!(matches!(
            desktop.execute(observe, &cancelled),
            Reply::Observation { .. }
        ));
        assert_stale(&mut desktop, before_capture_failure);

        let other_target = read(&mut desktop);
        let Reply::Session {
            frame: Some(frame), ..
        } = desktop.execute(
            Request::Select {
                desktop_session_id: "desktop".into(),
                target_id: "window".into(),
            },
            &cancelled,
        )
        else {
            panic!("expected selected window frame");
        };
        assert_stale(&mut desktop, other_target);

        let before_click = read(&mut desktop);
        let click_result =
            completed(desktop.execute(act(&frame, vec![click(5, 5)], true), &cancelled));
        assert_eq!(click_result.delivery, Delivery::Sent);
        assert_stale(&mut desktop, before_click);

        let current = read(&mut desktop);
        let result = completed(desktop.execute(current.clone(), &cancelled));
        assert_eq!(result.completed_actions, 1);
        assert_eq!(result.delivery, Delivery::Sent);
        assert_eq!(result.observation, Observation::Fresh);
        assert_stale(&mut desktop, current);
        assert_eq!(
            calls.borrow().accessibility_invocations,
            [("window".into(), 0)]
        );
    }

    fn act(frame: &Frame, actions: Vec<Action>, observe_after: bool) -> Request {
        Request::Act {
            desktop_session_id: "desktop".into(),
            frame_id: frame.frame_id.clone(),
            actions,
            observe_after,
        }
    }

    fn click(x: u32, y: u32) -> Action {
        Action::Click {
            x,
            y,
            button: Button::Left,
            count: 1,
        }
    }

    fn completed(reply: Reply) -> ActResult {
        let Reply::Act { result } = reply else {
            panic!("expected batch result, got {reply:?}");
        };
        result
    }

    #[test]
    fn crop_coordinates_map_to_the_same_native_frame() {
        let (mut desktop, calls, full) = open(Scope::TestDesktop, Access::Control);
        let cancelled = AtomicBool::new(false);
        assert_eq!((full.width, full.height), (80, 50));
        let image = image::load_from_memory(&STANDARD.decode(&full.data).unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (full.width, full.height));
        let Reply::Observation { frame: crop } = desktop.execute(
            Request::Observe {
                desktop_session_id: "desktop".into(),
                crop: Some(Crop {
                    frame_id: full.frame_id.clone(),
                    x: 10,
                    y: 5,
                    width: 20,
                    height: 10,
                }),
            },
            &cancelled,
        ) else {
            panic!("expected cropped frame");
        };
        assert_eq!((crop.width, crop.height), (80, 40));
        let result = completed(desktop.execute(act(&crop, vec![click(10, 12)], true), &cancelled));
        assert_eq!(result.outcome, ActionOutcome::Completed);
        assert_eq!(result.observation, Observation::Fresh);
        assert_eq!(calls.borrow().inputs, [Point { x: 25, y: 16 }]);
        assert_eq!(calls.borrow().captures, 2);
        let retry = completed(desktop.execute(act(&full, vec![click(10, 12)], false), &cancelled));
        assert_eq!(retry.error.unwrap().code, ErrorCode::FrameStale);
        assert_eq!(calls.borrow().inputs.len(), 1);
    }

    #[test]
    fn revoked_grant_clears_cached_frames_and_stays_closed() {
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        let cancelled = AtomicBool::new(false);
        calls.borrow_mut().grant_revoked = true;
        let reply = desktop.execute(
            Request::Observe {
                desktop_session_id: "desktop".into(),
                crop: Some(Crop {
                    frame_id: frame.frame_id,
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                }),
            },
            &cancelled,
        );
        assert!(matches!(reply, Reply::Error { error } if error.code == ErrorCode::SessionClosed));
        assert!(desktop.captured.is_none());
        assert_eq!(calls.borrow().releases, 1);

        calls.borrow_mut().grant_revoked = false;
        let reply = desktop.execute(
            Request::Status {
                desktop_session_id: "desktop".into(),
            },
            &cancelled,
        );
        assert!(matches!(reply, Reply::Session { session, frame: None }
            if session.state == SessionState::Closed && session.target.is_none()));
    }

    #[test]
    fn target_grant_cannot_select_another_window_or_control_desktop_input() {
        let scope = Scope::Target {
            target_id: "window".into(),
        };
        let (mut desktop, calls, frame) = open(scope.clone(), Access::Observe);
        let cancelled = AtomicBool::new(false);
        let Reply::Targets { targets } = desktop.execute(
            Request::Targets {
                desktop_session_id: "desktop".into(),
            },
            &cancelled,
        ) else {
            panic!("expected authorized targets");
        };
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "window");
        let selected = desktop.execute(
            Request::Select {
                desktop_session_id: "desktop".into(),
                target_id: "display".into(),
            },
            &cancelled,
        );
        assert!(
            matches!(selected, Reply::Error { error } if error.code == ErrorCode::TargetChanged)
        );
        let result = completed(desktop.execute(act(&frame, vec![click(0, 0)], true), &cancelled));
        assert_eq!(result.error.unwrap().code, ErrorCode::PermissionDenied);
        assert!(calls.borrow().inputs.is_empty());

        let backend = Box::new(Desktop {
            calls: calls.clone(),
            window_control: false,
        });
        let control = DesktopSession::open(backend, grant(scope, Access::Control));
        assert!(matches!(control, Err(error) if error.code == ErrorCode::CapabilityUnavailable));
    }

    #[test]
    fn preflight_checks_the_whole_batch_before_sending_input() {
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        let cancelled = AtomicBool::new(false);
        let out_of_bounds = completed(desktop.execute(
            act(&frame, vec![click(10, 10), click(80, 10)], true),
            &cancelled,
        ));
        assert_eq!(out_of_bounds.error.unwrap().code, ErrorCode::InvalidRequest);
        assert_eq!(out_of_bounds.failed_action_index, None);
        assert!(calls.borrow().inputs.is_empty());

        let wrong_session = desktop.execute(
            Request::Close {
                desktop_session_id: "other".into(),
            },
            &cancelled,
        );
        assert!(
            matches!(wrong_session, Reply::Error { error } if error.code == ErrorCode::PermissionDenied)
        );
        let input = completed(desktop.execute(act(&frame, vec![click(10, 10)], false), &cancelled));
        assert_eq!(input.delivery, Delivery::Sent);
        assert_eq!(calls.borrow().inputs, [Point { x: 21, y: 21 }]);
    }

    #[test]
    fn partial_batch_preserves_delivered_prefix_and_stops_on_failure() {
        for (delivery, code) in [
            (Delivery::NotSent, ErrorCode::TargetChanged),
            (Delivery::Unknown, ErrorCode::DeliveryUnknown),
        ] {
            let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
            calls.borrow_mut().fail = Some((1, delivery));
            let cancelled = AtomicBool::new(false);
            let result = completed(desktop.execute(
                act(&frame, vec![click(1, 2), click(3, 4), click(5, 6)], false),
                &cancelled,
            ));
            assert_eq!(result.outcome, ActionOutcome::Partial);
            assert_eq!(result.completed_actions, 1);
            assert_eq!(result.failed_action_index, Some(1));
            assert_eq!(result.delivery, delivery);
            assert_eq!(result.error.unwrap().code, code);
            assert_eq!(calls.borrow().inputs.len(), 1);
            assert_eq!(calls.borrow().releases, 1);
            let retry =
                completed(desktop.execute(act(&frame, vec![click(3, 4)], false), &cancelled));
            assert_eq!(retry.error.unwrap().code, ErrorCode::FrameStale);
        }
    }

    #[test]
    fn cancellation_between_actions_reports_the_next_action_as_unsent() {
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        calls.borrow_mut().cancel_after_click = true;
        let result = completed(desktop.execute(
            act(&frame, vec![click(1, 2), click(3, 4)], false),
            &AtomicBool::new(false),
        ));
        assert_eq!(result.outcome, ActionOutcome::Partial);
        assert_eq!(result.completed_actions, 1);
        assert_eq!(result.failed_action_index, Some(1));
        assert_eq!(result.delivery, Delivery::NotSent);
        assert_eq!(result.error.unwrap().code, ErrorCode::Cancelled);
    }

    #[test]
    fn post_action_capture_failure_keeps_completed_input() {
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        calls.borrow_mut().fail_capture = true;
        let result = completed(desktop.execute(
            act(&frame, vec![click(1, 2)], true),
            &AtomicBool::new(false),
        ));
        assert_eq!(result.outcome, ActionOutcome::Completed);
        assert_eq!(result.completed_actions, 1);
        assert_eq!(result.delivery, Delivery::Sent);
        assert_eq!(result.observation, Observation::Unavailable);
        assert_eq!(result.error.unwrap().code, ErrorCode::CaptureUnavailable);
    }

    #[test]
    fn cancellation_interrupts_wait_and_closes_control() {
        let (mut desktop, calls, frame) = open(Scope::TestDesktop, Access::Control);
        let cancelled = AtomicBool::new(false);
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(40));
                cancelled.store(true, Ordering::Release);
            });
            completed(desktop.execute(
                act(
                    &frame,
                    vec![Action::Wait { duration_ms: 5_000 }, click(1, 2)],
                    true,
                ),
                &cancelled,
            ))
        });
        let status = desktop.execute(
            Request::Status {
                desktop_session_id: "desktop".into(),
            },
            &AtomicBool::new(false),
        );
        assert!(
            matches!(status, Reply::Session { session, .. } if session.state == SessionState::Closed)
        );
        assert_eq!(result.failed_action_index, Some(0));
        assert_eq!(result.error.unwrap().code, ErrorCode::Cancelled);
        assert_eq!(calls.borrow().captures, 1);
        assert!(calls.borrow().inputs.is_empty());
        let releases = calls.borrow().releases;
        desktop.close().unwrap();
        assert_eq!(calls.borrow().releases, releases);
    }
}
