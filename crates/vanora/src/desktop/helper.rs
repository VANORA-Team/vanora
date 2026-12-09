//! The local desktop helper runs its backend on one thread and reads cancellation separately.

use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
};

use crate::protocol::computer_use::{
    Access, ErrorCode, Failure, Grant, HelperCommand, HelperReply, HelperRequest, HelperResponse,
    OPERATION_ID_PROTOCOL_VERSION, Observation, Reply, Request, SUPPORTED_PROTOCOL_VERSIONS, Scope,
    TargetKind,
    framing::{FramedReader, FramedWriter},
};
use anyhow::{Context, Result, anyhow, bail};

use crate::desktop::{
    Backend, DesktopSession,
    session::{
        OperationCancellation, user_paused_failure, validate_clipboard_access,
        validate_grant_parameters,
    },
};

const QUEUE_CAPACITY: usize = 8;

/// Serve the trusted parent over its inherited stdin and stdout pipes.
///
/// Backend calls stay on the invocation thread. The stdin reader watches for
/// cancellation even while a backend is delivering input or waiting for the OS.
pub fn run_helper(connect: impl FnMut() -> Result<Box<dyn Backend>>) -> Result<()> {
    run_connection(
        BufReader::new(io::stdin()),
        io::stdout().lock(),
        connect,
        OpenPolicy::Inherited,
    )
}

/// Serve a registered runtime whose authority is limited to the configured test desktop.
pub fn run_registered_helper(
    connect: impl FnMut() -> Result<Box<dyn Backend>>,
    allow_control: bool,
    allow_clipboard_write: bool,
) -> Result<()> {
    anyhow::ensure!(
        !allow_clipboard_write || allow_control,
        "registered clipboard writes require desktop control"
    );
    run_connection(
        BufReader::new(io::stdin()),
        io::stdout().lock(),
        connect,
        OpenPolicy::Registered {
            allow_control,
            allow_clipboard_write,
        },
    )
}

#[derive(Clone, Copy)]
enum OpenPolicy {
    Inherited,
    Registered {
        allow_control: bool,
        allow_clipboard_write: bool,
    },
}

impl OpenPolicy {
    fn permits(self, command: &HelperCommand) -> bool {
        match self {
            Self::Inherited => true,
            Self::Registered {
                allow_control,
                allow_clipboard_write,
            } => matches!(command, HelperCommand::Open { grant }
                if grant.scope == Scope::TestDesktop
                    && (grant.access == Access::Observe || allow_control)
                    && (!grant.clipboard_write || allow_clipboard_write)),
        }
    }
}

fn run_connection(
    input: impl BufRead + Send + 'static,
    output: impl Write,
    connect: impl FnMut() -> Result<Box<dyn Backend>>,
    policy: OpenPolicy,
) -> Result<()> {
    let signals = Arc::new(Signals::default());
    let (send, receive) = mpsc::sync_channel(QUEUE_CAPACITY);
    let reader = thread::Builder::new()
        .name("desktop-helper-reader".to_owned())
        .spawn({
            let signals = signals.clone();
            move || {
                let result = read_requests(input, &send, &signals);
                signals.disconnect();
                result
            }
        })
        .context("start desktop helper reader")?;

    let mut worker = Worker {
        connect,
        policy,
        candidate: None,
        session: None,
        newest_operation_id: 0,
        last_operation: None,
    };
    let mut writer = FramedWriter::new(output);
    for work in receive {
        let (reply, processed) = match work.command {
            WorkCommand::Dispatch {
                command,
                interruption,
                version,
            } => {
                let reply = worker.dispatch(command, interruption.cancellation(), version);
                (reply, true)
            }
            WorkCommand::Reply(reply) => (reply, false),
        };
        if processed {
            signals.finish(work.id);
        }
        if let Err(error) = writer.write(&HelperResponse { id: work.id, reply }) {
            // The caller may still hold stdin open. Do not wait for its reader
            // after a broken response pipe. Dropping the worker releases input.
            signals.disconnect();
            return Err(error).context("write desktop helper response");
        }
    }
    let release = worker.close_registered_session();
    drop(worker);
    reader
        .join()
        .map_err(|_| anyhow!("desktop helper reader panicked"))??;
    release.context("confirm registered desktop input release")
}

#[derive(Default)]
struct Signals {
    pending: Mutex<HashMap<u64, Pending>>,
    disconnected: AtomicBool,
}

struct Pending {
    desktop_session_id: Option<String>,
    pausable: bool,
    interruption: Arc<Interruption>,
}

#[derive(Default)]
struct Interruption {
    interrupted: AtomicBool,
    hard: AtomicBool,
}

impl Interruption {
    fn cancel(&self) {
        self.hard.store(true, Ordering::Release);
        self.interrupted.store(true, Ordering::Release);
    }

    fn cancellation(&self) -> OperationCancellation<'_> {
        OperationCancellation {
            interrupted: &self.interrupted,
            hard: &self.hard,
        }
    }
}

impl Signals {
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn register(
        &self,
        id: u64,
        desktop_session_id: Option<String>,
        pausable: bool,
    ) -> Arc<Interruption> {
        let mut pending = self.lock_pending();
        let interruption = Arc::new(Interruption::default());
        if self.disconnected.load(Ordering::Acquire) {
            interruption.cancel();
        }
        pending.insert(
            id,
            Pending {
                desktop_session_id,
                pausable,
                interruption: interruption.clone(),
            },
        );
        interruption
    }

    fn cancel(&self, target: &str) {
        for pending in self.lock_pending().values() {
            if pending.desktop_session_id.as_deref() == Some(target) {
                pending.interruption.cancel();
            }
        }
    }

    fn pause(&self, target: &str) {
        for pending in self.lock_pending().values() {
            if pending.pausable && pending.desktop_session_id.as_deref() == Some(target) {
                pending
                    .interruption
                    .interrupted
                    .store(true, Ordering::Release);
            }
        }
    }

    fn finish(&self, id: u64) {
        self.lock_pending().remove(&id);
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::Release);
        for pending in self.lock_pending().values() {
            pending.interruption.cancel();
        }
    }
}

struct Work {
    id: u64,
    command: WorkCommand,
}

enum WorkCommand {
    Dispatch {
        command: HelperCommand,
        interruption: Arc<Interruption>,
        version: u32,
    },
    Reply(HelperReply),
}

fn read_requests(input: impl BufRead, send: &SyncSender<Work>, signals: &Signals) -> Result<()> {
    let mut reader = FramedReader::new(input);
    let mut negotiated = None;
    let mut last_id = 0;
    while !signals.disconnected.load(Ordering::Acquire)
        && let Some(HelperRequest { id, command }) = reader.read()?
    {
        let work = if id <= last_id {
            WorkCommand::Reply(error(
                ErrorCode::InvalidRequest,
                "Desktop helper request IDs must increase on this connection.",
            ))
        } else {
            last_id = id;
            match command {
                HelperCommand::Hello { version }
                    if negotiated.is_none() && SUPPORTED_PROTOCOL_VERSIONS.contains(&version) =>
                {
                    negotiated = Some(version);
                    WorkCommand::Reply(HelperReply::Hello { version })
                }
                HelperCommand::Hello { .. } => WorkCommand::Reply(error(
                    ErrorCode::InvalidRequest,
                    if negotiated.is_some() {
                        "Desktop helper already negotiated a protocol version."
                    } else {
                        "Unsupported desktop helper protocol version."
                    },
                )),
                _ if negotiated.is_none() => WorkCommand::Reply(error(
                    ErrorCode::InvalidRequest,
                    "Negotiate the desktop helper protocol first.",
                )),
                command
                    if negotiated
                        .is_some_and(|version| version < command.minimum_protocol_version()) =>
                {
                    WorkCommand::Reply(error(
                        ErrorCode::CapabilityUnavailable,
                        format!(
                            "This request requires desktop helper protocol version {}.",
                            command.minimum_protocol_version()
                        ),
                    ))
                }
                HelperCommand::Execute {
                    ref request,
                    operation_id,
                } if operation_id == Some(0)
                    || operation_id.is_some()
                        != (negotiated
                            .is_some_and(|version| version >= OPERATION_ID_PROTOCOL_VERSION)
                            && request.sends_input()) =>
                {
                    WorkCommand::Reply(error(
                        ErrorCode::InvalidRequest,
                        "This desktop helper request has an invalid operation ID.",
                    ))
                }
                command => {
                    let pausable = match &command {
                        HelperCommand::Execute { request, .. } => {
                            !matches!(request, Request::Status { .. } | Request::Close { .. })
                        }
                        HelperCommand::Resume { .. } => true,
                        _ => false,
                    };
                    let desktop_session_id = match &command {
                        HelperCommand::Open { grant } => Some(grant.desktop_session_id.clone()),
                        HelperCommand::OpenNative {
                            desktop_session_id, ..
                        } => Some(desktop_session_id.clone()),
                        HelperCommand::Execute { request, .. } => {
                            request.desktop_session_id().map(str::to_owned)
                        }
                        HelperCommand::Cancel { desktop_session_id } => {
                            signals.cancel(desktop_session_id);
                            None
                        }
                        HelperCommand::Pause { desktop_session_id } => {
                            signals.pause(desktop_session_id);
                            Some(desktop_session_id.clone())
                        }
                        HelperCommand::Resume { desktop_session_id } => {
                            Some(desktop_session_id.clone())
                        }
                        HelperCommand::AvailableTargets
                        | HelperCommand::NativeSelectionAvailability { .. } => None,
                        HelperCommand::Hello { .. } => unreachable!(),
                    };
                    WorkCommand::Dispatch {
                        command,
                        interruption: signals.register(id, desktop_session_id, pausable),
                        version: negotiated.expect("negotiated desktop helper version"),
                    }
                }
            }
        };
        match send.try_send(Work { id, command: work }) {
            Ok(()) => {}
            Err(TrySendError::Disconnected(_)) => return Ok(()),
            Err(TrySendError::Full(_)) => bail!("too many outstanding desktop helper requests"),
        }
    }
    Ok(())
}

struct Worker<F> {
    connect: F,
    policy: OpenPolicy,
    candidate: Option<Box<dyn Backend>>,
    session: Option<DesktopSession>,
    // Takeover discards the old result while retaining its operation ID.
    newest_operation_id: u64,
    last_operation: Option<RecordedOperation>,
}

struct RecordedOperation {
    id: u64,
    request: Request,
    result: Reply,
}

impl RecordedOperation {
    fn replay(&self, id: u64, request: &Request) -> Reply {
        let message = if self.id != id {
            "The desktop operation is older than the retained result."
        } else if &self.request != request {
            "This desktop operation ID belongs to a different action batch."
        } else {
            return self.result.clone();
        };
        Reply::Error {
            error: Failure::new(ErrorCode::InvalidRequest, message),
        }
    }
}

impl<F: FnMut() -> Result<Box<dyn Backend>>> Worker<F> {
    fn has_active_session(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| !session.is_closed())
    }

    fn close_registered_session(&mut self) -> Result<(), Failure> {
        if matches!(self.policy, OpenPolicy::Registered { .. })
            && let Some(session) = &mut self.session
        {
            session.close()?;
        }
        Ok(())
    }

    fn dispatch(
        &mut self,
        command: HelperCommand,
        cancellation: OperationCancellation<'_>,
        version: u32,
    ) -> HelperReply {
        match command {
            HelperCommand::Cancel { desktop_session_id } => self.execute(
                Request::Close { desktop_session_id },
                None,
                cancellation,
                version,
            ),
            HelperCommand::Execute {
                request,
                operation_id,
            } => self.execute(request, operation_id, cancellation, version),
            HelperCommand::Pause { desktop_session_id } => {
                self.takeover(&desktop_session_id, cancellation, DesktopSession::pause)
            }
            HelperCommand::Resume { desktop_session_id } => {
                self.takeover(&desktop_session_id, cancellation, DesktopSession::resume)
            }
            _ if cancellation.interrupted.load(Ordering::Acquire) => cancelled_reply(),
            HelperCommand::Open { .. } | HelperCommand::OpenNative { .. } => {
                self.open(command, cancellation.interrupted)
            }
            HelperCommand::AvailableTargets => self.available_targets(),
            HelperCommand::NativeSelectionAvailability { access } => {
                self.native_selection_availability(access)
            }
            HelperCommand::Hello { .. } => unreachable!(),
        }
    }

    fn prepare_candidate(&mut self) -> Result<()> {
        if self.candidate.is_none() {
            self.candidate = Some((self.connect)()?);
        }
        Ok(())
    }

    fn available_targets(&mut self) -> HelperReply {
        if self.has_active_session() {
            return busy();
        }
        if let Err(error) = self.prepare_candidate() {
            return backend_error(error);
        }
        match self.candidate.as_mut().unwrap().targets() {
            Ok(targets) => HelperReply::Targets { targets },
            Err(error) => {
                self.candidate = None;
                backend_error(error)
            }
        }
    }

    fn native_selection_availability(&mut self, access: Access) -> HelperReply {
        if !matches!(self.policy, OpenPolicy::Inherited) {
            return error(
                ErrorCode::PermissionDenied,
                "This registered desktop does not authorize native source selection.",
            );
        }
        if self.has_active_session() {
            return busy();
        }
        if let Err(error) = self.prepare_candidate() {
            return backend_error(error);
        }
        HelperReply::NativeSelectionAvailability {
            available: self
                .candidate
                .as_ref()
                .unwrap()
                .supports_native_selection(access),
        }
    }

    fn open(&mut self, command: HelperCommand, cancelled: &AtomicBool) -> HelperReply {
        if !self.policy.permits(&command) {
            return HelperReply::Error {
                error: Failure::new(
                    ErrorCode::PermissionDenied,
                    "This registered desktop does not authorize the requested scope or input permissions.",
                ),
            };
        }
        if self.has_active_session() {
            return busy();
        }
        if let Err(error) = self.close_registered_session() {
            return HelperReply::Error { error };
        }
        let mut backend = match self.candidate.take().map_or_else(&mut self.connect, Ok) {
            Ok(backend) => backend,
            Err(error) => return backend_error(error),
        };
        if cancelled.load(Ordering::Acquire) {
            return cancelled_reply();
        }
        let grant = match command {
            HelperCommand::Open { grant } => {
                if let Err(error) = validate_clipboard_access(grant.access, grant.clipboard_write) {
                    return HelperReply::Error { error };
                }
                grant
            }
            HelperCommand::OpenNative {
                desktop_session_id,
                access,
                clipboard_write,
                max_image_width,
                max_image_height,
            } => {
                if let Err(error) = validate_grant_parameters(
                    &desktop_session_id,
                    max_image_width,
                    max_image_height,
                ) {
                    return HelperReply::Error { error };
                }
                if let Err(error) = validate_clipboard_access(access, clipboard_write) {
                    return HelperReply::Error { error };
                }
                let selected = backend.select_native_target(access, cancelled);
                if cancelled.load(Ordering::Acquire) {
                    return cancelled_reply();
                }
                let target = match selected {
                    Ok(target) => target,
                    Err(error) => return HelperReply::Error { error },
                };
                let target_id = target.id;
                if target_id.is_empty() {
                    return error(
                        ErrorCode::TargetUnsafe,
                        "The selected desktop source has no identity.",
                    );
                }
                let scope = match (target.kind, access) {
                    (TargetKind::Display, _) => Scope::Display { target_id },
                    (TargetKind::Window | TargetKind::Surface, Access::Observe) => {
                        Scope::Target { target_id }
                    }
                    (_, Access::Control) => {
                        return error(
                            ErrorCode::CapabilityUnavailable,
                            "Choose a display with a verifiable identity for desktop control.",
                        );
                    }
                };
                Grant {
                    desktop_session_id,
                    scope,
                    access,
                    clipboard_write,
                    max_image_width,
                    max_image_height,
                }
            }
            _ => unreachable!("only desktop open commands are dispatched here"),
        };
        if let Err(error) = backend.authorize(&grant, cancelled) {
            return if cancelled.load(Ordering::Acquire) {
                cancelled_reply()
            } else {
                backend_error(error)
            };
        }
        if cancelled.load(Ordering::Acquire) {
            return cancelled_reply();
        }
        match DesktopSession::open(backend, grant) {
            Ok((session, _)) if cancelled.load(Ordering::Acquire) => {
                drop(session);
                cancelled_reply()
            }
            Ok((session, result)) => {
                self.newest_operation_id = 0;
                self.last_operation = None;
                self.session = Some(session);
                HelperReply::Result { result }
            }
            Err(error) => HelperReply::Error { error },
        }
    }

    fn execute(
        &mut self,
        request: Request,
        operation_id: Option<u64>,
        cancellation: OperationCancellation<'_>,
        version: u32,
    ) -> HelperReply {
        let Some(desktop_session_id) = request.desktop_session_id() else {
            return error(
                ErrorCode::PermissionDenied,
                "Opening a desktop requires a host grant.",
            );
        };
        let Some(session) = self.session.as_mut() else {
            return error(ErrorCode::SessionClosed, "There is no desktop session.");
        };
        if desktop_session_id != session.desktop_session_id() {
            return error(
                ErrorCode::PermissionDenied,
                "Desktop session ID does not match this grant.",
            );
        }

        let closing = matches!(request, Request::Close { .. });
        if cancellation.hard.load(Ordering::Acquire) && !closing {
            let _ = session.close();
            self.newest_operation_id = 0;
            self.last_operation = None;
            return cancelled_reply();
        }

        let pausing = cancellation.interrupted.load(Ordering::Acquire) || session.is_user_paused();
        let previous_id = operation_id
            .filter(|id| !pausing && !session.is_closed() && *id <= self.newest_operation_id);
        let replayed = previous_id.is_some();
        let mut result = if let Some(id) = previous_id {
            match session.validate_grant() {
                Ok(()) => match &self.last_operation {
                    Some(previous) => previous.replay(id, &request),
                    None => Reply::Error {
                        error: Failure::new(
                            ErrorCode::InvalidRequest,
                            "The desktop operation result is no longer retained.",
                        ),
                    },
                },
                Err(error) => Reply::Error { error },
            }
        } else if let Some(id) = operation_id {
            let result = session.execute_with_cancellation(request.clone(), cancellation, version);
            self.newest_operation_id = self.newest_operation_id.max(id);
            self.last_operation = (!pausing).then(|| RecordedOperation {
                id,
                request,
                result: result.clone(),
            });
            result
        } else {
            session.execute_with_cancellation(request, cancellation, version)
        };

        let hard = cancellation.hard.load(Ordering::Acquire);
        if !closing && (hard || cancellation.interrupted.load(Ordering::Acquire)) {
            self.last_operation = None;
            if hard {
                let _ = session.close();
                self.newest_operation_id = 0;
            }
            match &mut result {
                Reply::Act { result } if !replayed => {
                    if result.frame.take().is_some() {
                        result.observation = Observation::Unavailable;
                    }
                }
                _ if hard => return cancelled_reply(),
                _ => {
                    result = Reply::Error {
                        error: user_paused_failure(),
                    };
                }
            }
        }
        if session.is_closed() {
            self.newest_operation_id = 0;
            self.last_operation = None;
        }
        HelperReply::Result { result }
    }

    fn takeover(
        &mut self,
        desktop_session_id: &str,
        cancellation: OperationCancellation<'_>,
        transition: impl FnOnce(
            &mut DesktopSession,
            OperationCancellation<'_>,
        ) -> Result<Reply, Failure>,
    ) -> HelperReply {
        let Some(session) = self.session.as_mut() else {
            return error(ErrorCode::SessionClosed, "There is no desktop session.");
        };
        if session.desktop_session_id() != desktop_session_id {
            return error(
                ErrorCode::PermissionDenied,
                "Desktop session ID does not match this grant.",
            );
        }
        let result = transition(session, cancellation);
        if cancellation.hard.load(Ordering::Acquire) {
            let _ = session.close();
            self.newest_operation_id = 0;
            self.last_operation = None;
            return cancelled_reply();
        }
        if result.is_ok() || session.is_user_paused() || session.is_closed() {
            self.last_operation = None;
        }
        if session.is_closed() {
            self.newest_operation_id = 0;
        } else if cancellation.interrupted.load(Ordering::Acquire) {
            return HelperReply::Error {
                error: user_paused_failure(),
            };
        }
        match result {
            Ok(result) => HelperReply::Result { result },
            Err(error) => HelperReply::Error { error },
        }
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> HelperReply {
    HelperReply::Error {
        error: Failure::new(code, message),
    }
}

fn backend_error(error_value: anyhow::Error) -> HelperReply {
    match error_value.downcast::<Failure>() {
        Ok(error) => HelperReply::Error { error },
        Err(error_value) => error(
            ErrorCode::BackendUnavailable,
            format!("Desktop backend unavailable: {error_value:#}"),
        ),
    }
}

fn busy() -> HelperReply {
    error(
        ErrorCode::DesktopBusy,
        "This helper already owns an active desktop session.",
    )
}

fn cancelled_reply() -> HelperReply {
    error(ErrorCode::Cancelled, "Desktop operation was cancelled.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{BackendInputFailure, Capture, Geometry, Input};
    use crate::protocol::computer_use::SessionState;
    use crate::protocol::computer_use::{
        Access, Action, Capabilities, Delivery, LEGACY_PROTOCOL_VERSION,
        NATIVE_SELECTION_PROTOCOL_VERSION, PROTOCOL_VERSION, Scope, Target, TargetKind,
    };
    use std::{
        io::{Cursor, PipeReader, PipeWriter},
        sync::{atomic::AtomicUsize, mpsc::Receiver},
        time::{Duration, Instant},
    };

    struct FixtureBackend {
        started: mpsc::Sender<()>,
        releases: Arc<AtomicUsize>,
        release_fails: Arc<AtomicBool>,
        authorized: Arc<AtomicBool>,
        block_input: bool,
        native: Option<(TargetKind, bool)>,
        selected: Option<Target>,
    }

    impl Backend for FixtureBackend {
        fn supports_native_selection(&self, access: Access) -> bool {
            self.native
                .is_some_and(|(kind, _)| access == Access::Observe || kind == TargetKind::Display)
        }

        fn select_native_target(
            &mut self,
            _: Access,
            cancelled: &AtomicBool,
        ) -> Result<Target, Failure> {
            let Some((kind, block)) = self.native else {
                return Err(Failure::new(
                    ErrorCode::CapabilityUnavailable,
                    "Picker unavailable",
                ));
            };
            self.started.send(()).unwrap();
            if block {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !cancelled.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "picker did not receive cancellation"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // Even when a late OS result succeeds, cancellation must win before a grant exists.
            let target = Target {
                id: "picked".to_owned(),
                title: "Shared fixture".to_owned(),
                kind,
            };
            self.selected = Some(target.clone());
            Ok(target)
        }

        fn validate_grant(&mut self, _: &Grant) -> Result<()> {
            anyhow::ensure!(
                self.authorized.load(Ordering::Acquire),
                "fixture grant ended"
            );
            Ok(())
        }

        fn targets(&mut self) -> Result<Vec<Target>> {
            let mut targets = vec![Target {
                id: "test".to_owned(),
                title: "Test desktop".to_owned(),
                kind: TargetKind::Display,
            }];
            targets.extend(self.selected.clone());
            Ok(targets)
        }

        fn capture(&mut self, _: &Target) -> Result<Capture> {
            Ok(Capture {
                image: image::RgbaImage::new(2, 2),
                geometry: Geometry {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                    revision: 1,
                },
            })
        }

        fn perform(
            &mut self,
            _: &Target,
            _: Geometry,
            _: &Input,
            cancelled: &AtomicBool,
        ) -> Result<()> {
            self.started.send(())?;
            if !self.block_input {
                return Ok(());
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancelled.load(Ordering::Acquire) {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "fixture did not receive cancellation"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Err(BackendInputFailure {
                error: Failure::new(ErrorCode::Cancelled, "Fixture action cancelled."),
                delivery: Delivery::NotSent,
            }
            .into())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                pointer: true,
                ..Capabilities::default()
            }
        }

        fn release(&mut self) -> Result<()> {
            self.releases.fetch_add(1, Ordering::Relaxed);
            anyhow::ensure!(
                !self.release_fails.load(Ordering::Acquire),
                "fixture did not release input"
            );
            Ok(())
        }
    }

    struct TestConnection {
        writer: Option<FramedWriter<PipeWriter>>,
        reader: FramedReader<BufReader<PipeReader>>,
        helper: thread::JoinHandle<Result<()>>,
        started: Receiver<()>,
        connections: Arc<AtomicUsize>,
        releases: Arc<AtomicUsize>,
        release_fails: Arc<AtomicBool>,
        authorized: Arc<AtomicBool>,
    }

    impl TestConnection {
        fn start() -> Self {
            Self::start_with_input_blocked(true)
        }

        fn start_with_input_blocked(block_input: bool) -> Self {
            Self::start_with_options(block_input, None)
        }

        fn start_with_options(block_input: bool, native: Option<(TargetKind, bool)>) -> Self {
            Self::start_with_policy(block_input, native, OpenPolicy::Inherited)
        }

        fn start_with_policy(
            block_input: bool,
            native: Option<(TargetKind, bool)>,
            policy: OpenPolicy,
        ) -> Self {
            let (command_read, command_write) = io::pipe().unwrap();
            let (response_read, response_write) = io::pipe().unwrap();
            let (start_tx, started) = mpsc::channel();
            let connections = Arc::new(AtomicUsize::new(0));
            let releases = Arc::new(AtomicUsize::new(0));
            let release_fails = Arc::new(AtomicBool::new(false));
            let authorized = Arc::new(AtomicBool::new(true));
            let helper = thread::spawn({
                let connections = connections.clone();
                let releases = releases.clone();
                let release_fails = release_fails.clone();
                let authorized = authorized.clone();
                move || {
                    run_connection(
                        BufReader::new(command_read),
                        response_write,
                        || {
                            connections.fetch_add(1, Ordering::Relaxed);
                            Ok(Box::new(FixtureBackend {
                                started: start_tx.clone(),
                                releases: releases.clone(),
                                release_fails: release_fails.clone(),
                                authorized: authorized.clone(),
                                block_input,
                                native,
                                selected: None,
                            }))
                        },
                        policy,
                    )
                }
            });
            Self {
                writer: Some(FramedWriter::new(command_write)),
                reader: FramedReader::new(BufReader::new(response_read)),
                helper,
                started,
                connections,
                releases,
                release_fails,
                authorized,
            }
        }

        fn send(&mut self, id: u64, command: HelperCommand) {
            self.writer
                .as_mut()
                .unwrap()
                .write(&HelperRequest { id, command })
                .unwrap();
        }

        fn receive(&mut self, id: u64) -> HelperReply {
            let response: HelperResponse = self.reader.read().unwrap().unwrap();
            assert_eq!(response.id, id);
            response.reply
        }

        fn hello(&mut self, id: u64) {
            self.hello_version(id, PROTOCOL_VERSION);
        }

        fn hello_version(&mut self, id: u64, version: u32) {
            self.send(id, HelperCommand::Hello { version });
            assert_eq!(self.receive(id), HelperReply::Hello { version });
        }

        fn open(&mut self, id: u64) -> String {
            self.send(id, HelperCommand::Open { grant: grant() });
            let HelperReply::Result {
                result:
                    Reply::Session {
                        frame: Some(frame), ..
                    },
            } = self.receive(id)
            else {
                panic!("opening the test desktop must return a frame");
            };
            frame.frame_id
        }

        fn open_and_begin_action(&mut self) {
            self.hello(1);
            let frame_id = self.open(2);
            self.send(
                3,
                HelperCommand::Execute {
                    request: Request::Act {
                        desktop_session_id: "desktop".to_owned(),
                        frame_id,
                        actions: vec![Action::Move { x: 0, y: 0 }],
                        observe_after: false,
                    },
                    operation_id: Some(1),
                },
            );
            self.started.recv_timeout(Duration::from_secs(2)).unwrap();
        }

        fn close_input_and_wait(mut self) -> Result<()> {
            drop(self.writer.take());
            self.helper.join().unwrap()
        }

        fn finish(self) {
            self.close_input_and_wait().unwrap();
        }
    }

    fn native_open(access: Access) -> HelperCommand {
        HelperCommand::OpenNative {
            desktop_session_id: "native".to_owned(),
            access,
            clipboard_write: false,
            max_image_width: 100,
            max_image_height: 100,
        }
    }

    #[test]
    fn registered_helpers_reject_unconfigured_desktop_opens_before_connecting() {
        let mode = OpenPolicy::Registered {
            allow_control: false,
            allow_clipboard_write: false,
        };
        let mut connection = TestConnection::start_with_policy(false, None, mode);
        connection.hello(1);
        connection.send(
            2,
            HelperCommand::NativeSelectionAvailability {
                access: Access::Observe,
            },
        );
        assert_error(connection.receive(2), ErrorCode::PermissionDenied);
        connection.send(3, native_open(Access::Observe));
        assert_error(connection.receive(3), ErrorCode::PermissionDenied);
        connection.send(4, HelperCommand::Open { grant: grant() });
        assert_error(connection.receive(4), ErrorCode::PermissionDenied);
        let mut observed = grant();
        observed.access = Access::Observe;
        connection.send(
            5,
            HelperCommand::Open {
                grant: Grant {
                    scope: Scope::Target {
                        target_id: "window".to_owned(),
                    },
                    ..observed.clone()
                },
            },
        );
        assert_error(connection.receive(5), ErrorCode::PermissionDenied);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 0);
        connection.send(6, HelperCommand::Open { grant: observed });
        assert!(matches!(
            connection.receive(6),
            HelperReply::Result { result: Reply::Session { session, frame: Some(_) } }
                if session.access == Access::Observe
        ));
        connection.finish();

        let clipboard = HelperCommand::Open {
            grant: Grant {
                clipboard_write: true,
                ..grant()
            },
        };
        assert!(
            !OpenPolicy::Registered {
                allow_control: true,
                allow_clipboard_write: false
            }
            .permits(&clipboard)
        );
        assert!(
            OpenPolicy::Registered {
                allow_control: true,
                allow_clipboard_write: true
            }
            .permits(&clipboard)
        );
    }

    #[test]
    fn native_selection_queries_do_not_show_the_picker_and_reuse_the_candidate() {
        let mut connection =
            TestConnection::start_with_options(false, Some((TargetKind::Window, false)));
        connection.hello(1);
        for (id, access, available) in [(2, Access::Observe, true), (3, Access::Control, false)] {
            connection.send(id, HelperCommand::NativeSelectionAvailability { access });
            assert_eq!(
                connection.receive(id),
                HelperReply::NativeSelectionAvailability { available }
            );
        }
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        connection.send(4, HelperCommand::AvailableTargets);
        assert!(
            matches!(connection.receive(4), HelperReply::Targets { targets } if targets.len() == 1)
        );
        assert!(matches!(
            connection.started.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        connection.send(5, native_open(Access::Observe));
        assert!(matches!(
            connection.receive(5),
            HelperReply::Result {
                result: Reply::Session { frame: Some(_), .. }
            }
        ));
        connection.started.try_recv().unwrap();
        connection.send(
            6,
            HelperCommand::NativeSelectionAvailability {
                access: Access::Observe,
            },
        );
        assert_error(connection.receive(6), ErrorCode::DesktopBusy);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        connection.finish();
    }

    #[test]
    fn legacy_native_selection_opens_without_an_availability_query() {
        let mut connection =
            TestConnection::start_with_options(false, Some((TargetKind::Window, false)));
        connection.hello_version(1, NATIVE_SELECTION_PROTOCOL_VERSION);
        connection.send(
            2,
            HelperCommand::NativeSelectionAvailability {
                access: Access::Observe,
            },
        );
        assert_error(connection.receive(2), ErrorCode::CapabilityUnavailable);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 0);
        connection.send(3, native_open(Access::Observe));
        assert!(matches!(
            connection.receive(3),
            HelperReply::Result {
                result: Reply::Session { frame: Some(_), .. }
            }
        ));
        connection.finish();
    }

    #[test]
    fn opens_only_the_native_choice_and_keeps_opaque_targets_observation_only() {
        let mut connection =
            TestConnection::start_with_options(false, Some((TargetKind::Surface, false)));
        connection.hello(1);
        connection.send(2, native_open(Access::Control));
        assert_error(connection.receive(2), ErrorCode::CapabilityUnavailable);
        connection.send(3, native_open(Access::Observe));
        let HelperReply::Result {
            result:
                Reply::Session {
                    session,
                    frame: Some(_),
                },
        } = connection.receive(3)
        else {
            panic!("expected the selected surface and its frame");
        };
        let target = session.target.unwrap();
        assert_eq!(target.kind, TargetKind::Surface);
        assert_eq!(
            session.scope,
            Scope::Target {
                target_id: target.id.clone()
            }
        );
        assert_eq!(session.capabilities, Capabilities::default());
        connection.send(
            4,
            HelperCommand::Execute {
                request: Request::Targets {
                    desktop_session_id: "native".to_owned(),
                },
                operation_id: None,
            },
        );
        assert_eq!(
            connection.receive(4),
            HelperReply::Result {
                result: Reply::Targets {
                    targets: vec![target]
                }
            }
        );
        connection.finish();
    }

    #[test]
    fn cancelled_native_picker_never_opens_a_late_selection() {
        let mut connection =
            TestConnection::start_with_options(false, Some((TargetKind::Display, true)));
        connection.hello(1);
        connection.send(2, native_open(Access::Control));
        connection
            .started
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        connection.send(3, cancel("native"));
        assert_error(connection.receive(2), ErrorCode::Cancelled);
        assert_error(connection.receive(3), ErrorCode::SessionClosed);
        assert_eq!(connection.releases.load(Ordering::Relaxed), 0);
        connection.open(4);
        connection.finish();
    }

    fn grant() -> Grant {
        Grant {
            desktop_session_id: "desktop".to_owned(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            clipboard_write: false,
            max_image_width: 2,
            max_image_height: 2,
        }
    }

    fn cancel(id: &str) -> HelperCommand {
        HelperCommand::Cancel {
            desktop_session_id: id.to_owned(),
        }
    }

    fn act(frame_id: &str, operation_id: Option<u64>, x: u32) -> HelperCommand {
        HelperCommand::Execute {
            request: Request::Act {
                desktop_session_id: "desktop".to_owned(),
                frame_id: frame_id.to_owned(),
                actions: vec![Action::Move { x, y: 0 }],
                observe_after: true,
            },
            operation_id,
        }
    }

    fn accessibility() -> HelperCommand {
        HelperCommand::Execute {
            request: Request::Accessibility {
                desktop_session_id: "desktop".to_owned(),
            },
            operation_id: None,
        }
    }

    fn successful_action(reply: &HelperReply) -> &str {
        let HelperReply::Result {
            result: Reply::Act { result },
        } = reply
        else {
            panic!("expected action result, got {reply:?}");
        };
        assert_eq!(result.completed_actions, 1);
        assert!(result.error.is_none());
        &result.frame.as_ref().unwrap().frame_id
    }

    fn assert_error(reply: HelperReply, code: ErrorCode) {
        match reply {
            HelperReply::Error { error }
            | HelperReply::Result {
                result: Reply::Error { error },
            } => assert_eq!(error.code, code),
            _ => panic!("expected desktop error, got {reply:?}"),
        }
    }

    fn assert_cancelled_action(reply: HelperReply) {
        let HelperReply::Result {
            result: Reply::Act { result },
        } = reply
        else {
            panic!("an interrupted action must return its partial result");
        };
        assert_eq!(result.completed_actions, 0);
        assert_eq!(result.error.unwrap().code, ErrorCode::Cancelled);
    }

    #[test]
    fn negotiates_before_connecting_and_uses_the_same_backend_for_selection() {
        let mut connection = TestConnection::start();
        connection.send(1, HelperCommand::AvailableTargets);
        assert!(matches!(connection.receive(1), HelperReply::Error { .. }));
        assert_eq!(connection.connections.load(Ordering::Relaxed), 0);
        connection.hello(2);
        connection.send(3, HelperCommand::AvailableTargets);
        assert!(matches!(connection.receive(3), HelperReply::Targets { .. }));
        connection.send(
            4,
            HelperCommand::Execute {
                request: Request::Open {
                    source: crate::protocol::computer_use::Source::UserSelected {},
                    access: Access::Control,
                    purpose: "Fixture".to_owned(),
                    clipboard_write: false,
                },
                operation_id: None,
            },
        );
        assert!(matches!(
            connection.receive(4),
            HelperReply::Error {
                error: Failure {
                    code: ErrorCode::PermissionDenied,
                    ..
                },
            }
        ));
        connection.send(5, HelperCommand::Open { grant: grant() });
        assert!(matches!(
            connection.receive(5),
            HelperReply::Result {
                result: Reply::Session { .. },
            }
        ));
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        connection.send(6, HelperCommand::Open { grant: grant() });
        assert!(matches!(
            connection.receive(6),
            HelperReply::Error {
                error: Failure {
                    code: ErrorCode::DesktopBusy,
                    ..
                },
            }
        ));
        connection.finish();
    }

    #[test]
    fn cancel_interrupts_active_input_and_responses_stay_in_order() {
        let mut connection = TestConnection::start();
        connection.open_and_begin_action();
        connection.send(4, cancel("desktop"));
        assert_cancelled_action(connection.receive(3));
        assert!(matches!(
            connection.receive(4),
            HelperReply::Result {
                result: Reply::Session {
                    session: crate::protocol::computer_use::SessionInfo {
                        state: SessionState::Closed,
                        ..
                    },
                    ..
                },
            }
        ));
        assert!(connection.releases.load(Ordering::Relaxed) >= 1);
        connection.finish();
    }

    #[test]
    fn pause_interrupts_input_and_releases_it_before_acknowledging() {
        let mut connection = TestConnection::start();
        connection.open_and_begin_action();
        connection.send(
            4,
            HelperCommand::Pause {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        let HelperReply::Result {
            result: Reply::Act { result },
        } = connection.receive(3)
        else {
            panic!("the interrupted input should return its own result");
        };
        assert_eq!(result.completed_actions, 0);
        assert_eq!(result.error.unwrap().code, ErrorCode::UserPaused);
        assert!(result.frame.is_none());

        let HelperReply::Result {
            result: Reply::Session { session, frame },
        } = connection.receive(4)
        else {
            panic!("pause should acknowledge the retained session");
        };
        assert_eq!(session.state, SessionState::Paused);
        assert_eq!(session.capabilities, Capabilities::default());
        assert!(frame.is_none());
        assert_eq!(connection.releases.load(Ordering::Relaxed), 1);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        connection.finish();
    }

    #[test]
    fn takeover_rejects_model_recovery_and_discards_replay_before_resuming_with_a_fresh_frame() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello(1);
        let frame_id = connection.open(2);
        let first = act(&frame_id, Some(1), 0);
        connection.send(3, first.clone());
        let first_result = connection.receive(3);
        let latest = successful_action(&first_result);
        connection.send(
            4,
            HelperCommand::Pause {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        assert!(matches!(
            connection.receive(4),
            HelperReply::Result { result: Reply::Session { session, frame: None } }
                if session.state == SessionState::Paused
        ));
        let observe = HelperCommand::Execute {
            request: Request::Observe {
                desktop_session_id: "desktop".to_owned(),
                crop: None,
            },
            operation_id: None,
        };
        connection.send(5, observe);
        assert_error(connection.receive(5), ErrorCode::UserPaused);
        connection.send(6, first.clone());
        assert_error(connection.receive(6), ErrorCode::UserPaused);

        connection.send(
            7,
            HelperCommand::Resume {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        let HelperReply::Result {
            result:
                Reply::Session {
                    session,
                    frame: Some(new_frame),
                },
        } = connection.receive(7)
        else {
            panic!("resume should return a fresh frame");
        };
        assert_eq!(session.state, SessionState::Active);
        assert_eq!(session.desktop_session_id, "desktop");
        assert_ne!(new_frame.frame_id, latest);
        connection.send(8, first);
        assert_error(connection.receive(8), ErrorCode::InvalidRequest);
        connection.send(9, act(latest, Some(2), 0));
        let HelperReply::Result {
            result: Reply::Act { result },
        } = connection.receive(9)
        else {
            panic!("input using a pre-pause frame should fail");
        };
        assert_eq!(result.error.unwrap().code, ErrorCode::FrameStale);
        connection.send(10, act(&new_frame.frame_id, Some(3), 0));
        successful_action(&connection.receive(10));
        assert_eq!(connection.started.try_iter().count(), 2);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        connection.finish();
    }

    #[test]
    fn resume_rechecks_the_native_grant_after_takeover() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello(1);
        connection.open(2);
        connection.send(
            3,
            HelperCommand::Pause {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        assert!(matches!(
            connection.receive(3),
            HelperReply::Result { result: Reply::Session { session, frame: None } }
                if session.state == SessionState::Paused
        ));
        connection.authorized.store(false, Ordering::Release);
        connection.send(
            4,
            HelperCommand::Resume {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        assert_error(connection.receive(4), ErrorCode::SessionClosed);
        assert_eq!(connection.releases.load(Ordering::Relaxed), 2);
        connection.finish();
    }

    #[test]
    fn version_five_still_negotiates_and_preserves_its_session_when_pause_is_requested() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello_version(1, NATIVE_SELECTION_PROTOCOL_VERSION);
        let frame_id = connection.open(2);
        connection.send(
            3,
            HelperCommand::Pause {
                desktop_session_id: "desktop".to_owned(),
            },
        );
        assert_error(connection.receive(3), ErrorCode::CapabilityUnavailable);
        connection.send(4, act(&frame_id, Some(1), 0));
        successful_action(&connection.receive(4));
        connection.finish();
    }

    #[test]
    fn stdin_eof_cancels_a_running_action_and_releases_its_input() {
        let mut connection = TestConnection::start();
        connection.open_and_begin_action();
        drop(connection.writer.take());
        assert_cancelled_action(connection.receive(3));
        assert!(connection.releases.load(Ordering::Relaxed) >= 1);
        connection.finish();
    }

    #[test]
    fn registered_helper_reports_unconfirmed_release_on_eof_even_after_hard_cancel() {
        let mut connection = TestConnection::start_with_policy(
            true,
            None,
            OpenPolicy::Registered {
                allow_control: true,
                allow_clipboard_write: false,
            },
        );
        connection.open_and_begin_action();
        connection.release_fails.store(true, Ordering::Release);
        drop(connection.writer.take());
        assert_cancelled_action(connection.receive(3));
        let error = connection.close_input_and_wait().unwrap_err();
        assert_eq!(
            error.downcast_ref::<Failure>().unwrap().code,
            ErrorCode::BackendUnavailable
        );
    }

    #[test]
    fn registered_helper_retries_input_release_before_replacing_a_closed_session() {
        let mut connection = TestConnection::start_with_policy(
            false,
            None,
            OpenPolicy::Registered {
                allow_control: true,
                allow_clipboard_write: false,
            },
        );
        connection.hello(1);
        connection.open(2);
        connection.release_fails.store(true, Ordering::Release);
        connection.send(3, cancel("desktop"));
        assert_error(connection.receive(3), ErrorCode::BackendUnavailable);
        connection.send(
            4,
            HelperCommand::Execute {
                request: Request::Status {
                    desktop_session_id: "desktop".to_owned(),
                },
                operation_id: None,
            },
        );
        assert!(matches!(
            connection.receive(4),
            HelperReply::Result { result: Reply::Session { session, frame: None } }
                if session.state == SessionState::Closed
        ));
        connection.send(5, HelperCommand::Open { grant: grant() });
        assert_error(connection.receive(5), ErrorCode::BackendUnavailable);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 1);
        assert_eq!(connection.releases.load(Ordering::Relaxed), 2);

        connection.release_fails.store(false, Ordering::Release);
        connection.open(6);
        assert_eq!(connection.connections.load(Ordering::Relaxed), 2);
        assert_eq!(connection.releases.load(Ordering::Relaxed), 3);
        let releases = connection.releases.clone();
        connection.finish();
        assert_eq!(releases.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn replays_only_the_latest_exact_action_from_a_live_grant() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello(1);
        let first_frame = connection.open(2);
        let first = act(&first_frame, Some(1), 0);
        connection.send(3, first.clone());
        let first_result = connection.receive(3);
        let second_frame = successful_action(&first_result);

        connection.send(4, first);
        assert_eq!(connection.receive(4), first_result);
        connection.send(5, act(&first_frame, Some(1), 1));
        assert_error(connection.receive(5), ErrorCode::InvalidRequest);

        let second = act(second_frame, Some(2), 1);
        connection.send(6, second.clone());
        let second_result = connection.receive(6);
        let third_frame = successful_action(&second_result);
        connection.send(7, act(third_frame, Some(1), 1));
        assert_error(connection.receive(7), ErrorCode::InvalidRequest);

        connection.authorized.store(false, Ordering::Release);
        connection.send(8, second);
        assert_error(connection.receive(8), ErrorCode::SessionClosed);
        assert_eq!(connection.started.try_iter().count(), 2);
        assert_eq!(connection.releases.load(Ordering::Relaxed), 1);
        connection.finish();
    }

    #[test]
    fn negotiates_version_one_and_keeps_its_frame_replay_protection() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello_version(1, LEGACY_PROTOCOL_VERSION);
        let frame = connection.open(2);
        connection.send(3, act(&frame, Some(1), 0));
        assert_error(connection.receive(3), ErrorCode::InvalidRequest);
        connection.send(4, act(&frame, None, 0));
        successful_action(&connection.receive(4));
        connection.send(5, act(&frame, None, 0));
        let HelperReply::Result {
            result: Reply::Act { result },
        } = connection.receive(5)
        else {
            panic!("a reused frame must return a failed action");
        };
        assert_eq!(result.error.unwrap().code, ErrorCode::FrameStale);
        connection.send(6, accessibility());
        assert_error(connection.receive(6), ErrorCode::CapabilityUnavailable);
        assert_eq!(connection.started.try_iter().count(), 1);
        connection.finish();
    }

    #[test]
    fn version_two_keeps_exact_input_replay_and_declines_accessibility() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello_version(1, OPERATION_ID_PROTOCOL_VERSION);
        let frame = connection.open(2);
        connection.send(3, accessibility());
        assert!(matches!(
            connection.receive(3),
            HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
        ));

        connection.send(4, act(&frame, None, 0));
        assert_error(connection.receive(4), ErrorCode::InvalidRequest);
        let command = act(&frame, Some(1), 0);
        connection.send(5, command.clone());
        let result = connection.receive(5);
        successful_action(&result);
        connection.send(6, command);
        assert_eq!(connection.receive(6), result);
        assert_eq!(connection.started.try_iter().count(), 1);
        connection.finish();
    }

    #[test]
    fn latest_version_forwards_accessibility_to_the_selected_backend() {
        let mut connection = TestConnection::start_with_input_blocked(false);
        connection.hello(1);
        connection.open(2);
        connection.send(3, accessibility());
        assert!(matches!(
            connection.receive(3),
            HelperReply::Result { result: Reply::Error { error } }
                if error.code == ErrorCode::CapabilityUnavailable
        ));
        connection.finish();
    }

    #[test]
    fn replayed_ids_and_other_session_cancels_do_not_interrupt_a_grant() {
        let mut bytes = Vec::new();
        let mut writer = FramedWriter::new(&mut bytes);
        for (id, command) in [
            (
                1,
                HelperCommand::Hello {
                    version: PROTOCOL_VERSION,
                },
            ),
            (2, HelperCommand::Open { grant: grant() }),
            (2, cancel("desktop")),
            (3, cancel("another-desktop")),
        ] {
            writer.write(&HelperRequest { id, command }).unwrap();
        }
        let signals = Signals::default();
        let (send, receive) = mpsc::sync_channel(QUEUE_CAPACITY);
        read_requests(Cursor::new(bytes), &send, &signals).unwrap();
        let mut work = receive.try_iter();
        assert!(matches!(
            work.next().unwrap().command,
            WorkCommand::Reply(HelperReply::Hello { .. })
        ));
        let WorkCommand::Dispatch { interruption, .. } = work.next().unwrap().command else {
            panic!("authorized Open must reach the worker");
        };
        assert!(matches!(
            work.next().unwrap().command,
            WorkCommand::Reply(HelperReply::Error { .. })
        ));
        assert!(matches!(
            work.next().unwrap().command,
            WorkCommand::Dispatch { .. }
        ));
        assert!(!interruption.interrupted.load(Ordering::Acquire));
    }

    #[test]
    fn poisoned_signals_lock_does_not_panic_emergency_stop_paths() {
        let signals = Arc::new(Signals::default());
        let pausable = signals.register(1, Some("desktop".to_owned()), true);
        let non_pausable = signals.register(2, Some("desktop".to_owned()), false);

        let poison = Arc::clone(&signals);
        let _ = thread::spawn(move || {
            let _guard = poison.pending.lock().unwrap();
            panic!("simulate panic while holding signals lock");
        })
        .join();
        assert!(signals.pending.is_poisoned());

        signals.pause("desktop");
        assert!(pausable.interrupted.load(Ordering::Acquire));
        assert!(!pausable.hard.load(Ordering::Acquire));
        assert!(!non_pausable.interrupted.load(Ordering::Acquire));

        signals.cancel("desktop");
        assert!(pausable.hard.load(Ordering::Acquire));
        assert!(non_pausable.hard.load(Ordering::Acquire));

        signals.finish(1);
        signals.disconnect();
        let after_disconnect = signals.register(3, Some("desktop".to_owned()), true);
        assert!(after_disconnect.hard.load(Ordering::Acquire));
    }
}
