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

use anyhow::{Context, Result, anyhow, bail};
use vanora_protocol::computer_use::{
    ErrorCode, Failure, Grant, HelperCommand, HelperReply, HelperRequest, HelperResponse,
    PROTOCOL_VERSION, Reply, Request, SessionState,
    framing::{FramedReader, FramedWriter},
};

use crate::{Backend, DesktopSession};

const QUEUE_CAPACITY: usize = 8;

/// Serve the trusted parent over its inherited stdin and stdout pipes.
///
/// Backend calls stay on the invocation thread. The stdin reader watches for
/// cancellation even while a backend is delivering input or waiting for the OS.
pub fn run_helper(connect: impl FnMut() -> Result<Box<dyn Backend>>) -> Result<()> {
    run_connection(BufReader::new(io::stdin()), io::stdout().lock(), connect)
}

fn run_connection(
    input: impl BufRead + Send + 'static,
    output: impl Write,
    connect: impl FnMut() -> Result<Box<dyn Backend>>,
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
        candidate: None,
        session: None,
        active: false,
    };
    let mut writer = FramedWriter::new(output);
    for work in receive {
        let (reply, processed) = match work.command {
            WorkCommand::Dispatch { command, cancelled } => {
                let reply = worker.dispatch(command, &cancelled);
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
    drop(worker);
    reader
        .join()
        .map_err(|_| anyhow!("desktop helper reader panicked"))?
}

#[derive(Default)]
struct Signals {
    pending: Mutex<HashMap<u64, Pending>>,
    disconnected: AtomicBool,
}

struct Pending {
    desktop_session_id: Option<String>,
    cancelled: Arc<AtomicBool>,
}

impl Signals {
    fn register(&self, id: u64, desktop_session_id: Option<String>) -> Arc<AtomicBool> {
        let mut pending = self.pending.lock().unwrap();
        let cancelled = Arc::new(AtomicBool::new(self.disconnected.load(Ordering::Acquire)));
        pending.insert(
            id,
            Pending {
                desktop_session_id,
                cancelled: cancelled.clone(),
            },
        );
        cancelled
    }

    fn cancel(&self, target: &str) {
        for pending in self.pending.lock().unwrap().values() {
            if pending.desktop_session_id.as_deref() == Some(target) {
                pending.cancelled.store(true, Ordering::Release);
            }
        }
    }

    fn finish(&self, id: u64) {
        self.pending.lock().unwrap().remove(&id);
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::Release);
        for pending in self.pending.lock().unwrap().values() {
            pending.cancelled.store(true, Ordering::Release);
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
        cancelled: Arc<AtomicBool>,
    },
    Reply(HelperReply),
}

fn read_requests(input: impl BufRead, send: &SyncSender<Work>, signals: &Signals) -> Result<()> {
    let mut reader = FramedReader::new(input);
    let mut negotiated = false;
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
                HelperCommand::Hello { version } if !negotiated && version == PROTOCOL_VERSION => {
                    negotiated = true;
                    WorkCommand::Reply(HelperReply::Hello {
                        version: PROTOCOL_VERSION,
                    })
                }
                HelperCommand::Hello { .. } => WorkCommand::Reply(error(
                    ErrorCode::InvalidRequest,
                    if negotiated {
                        "Desktop helper already negotiated a protocol version."
                    } else {
                        "Unsupported desktop helper protocol version."
                    },
                )),
                _ if !negotiated => WorkCommand::Reply(error(
                    ErrorCode::InvalidRequest,
                    "Negotiate the desktop helper protocol first.",
                )),
                command => {
                    let desktop_session_id = match &command {
                        HelperCommand::Open { grant } => Some(grant.desktop_session_id.clone()),
                        HelperCommand::Execute { request } => {
                            request.desktop_session_id().map(str::to_owned)
                        }
                        HelperCommand::Cancel { desktop_session_id } => {
                            signals.cancel(desktop_session_id);
                            None
                        }
                        HelperCommand::AvailableTargets => None,
                        HelperCommand::Hello { .. } => unreachable!(),
                    };
                    WorkCommand::Dispatch {
                        command,
                        cancelled: signals.register(id, desktop_session_id),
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
    candidate: Option<Box<dyn Backend>>,
    session: Option<DesktopSession>,
    active: bool,
}

impl<F: FnMut() -> Result<Box<dyn Backend>>> Worker<F> {
    fn dispatch(&mut self, command: HelperCommand, cancelled: &AtomicBool) -> HelperReply {
        match command {
            HelperCommand::Cancel { desktop_session_id } => {
                self.execute(Request::Close { desktop_session_id }, cancelled)
            }
            HelperCommand::Execute { request } => self.execute(request, cancelled),
            _ if cancelled.load(Ordering::Acquire) => cancelled_reply(),
            HelperCommand::Open { grant } => self.open(grant, cancelled),
            HelperCommand::AvailableTargets => self.available_targets(),
            HelperCommand::Hello { .. } => unreachable!(),
        }
    }

    fn available_targets(&mut self) -> HelperReply {
        if self.active {
            return busy();
        }
        if self.candidate.is_none() {
            match (self.connect)() {
                Ok(backend) => self.candidate = Some(backend),
                Err(error) => return backend_error(error),
            }
        }
        match self.candidate.as_mut().unwrap().targets() {
            Ok(targets) => HelperReply::Targets { targets },
            Err(error) => {
                self.candidate = None;
                backend_error(error)
            }
        }
    }

    fn open(&mut self, grant: Grant, cancelled: &AtomicBool) -> HelperReply {
        if self.active {
            return busy();
        }
        let mut backend = match self.candidate.take().map_or_else(&mut self.connect, Ok) {
            Ok(backend) => backend,
            Err(error) => return backend_error(error),
        };
        if cancelled.load(Ordering::Acquire) {
            return cancelled_reply();
        }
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
                self.session = Some(session);
                self.active = true;
                HelperReply::Result { result }
            }
            Err(error) => HelperReply::Error { error },
        }
    }

    fn execute(&mut self, request: Request, cancelled: &AtomicBool) -> HelperReply {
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
        if cancelled.load(Ordering::Acquire) && !closing {
            self.active = false;
            let _ = session.close();
            return cancelled_reply();
        }
        let result = session.execute(request, cancelled);
        if closing {
            self.active = false;
        } else if cancelled.load(Ordering::Acquire) {
            self.active = false;
            let _ = session.close();
            if !matches!(&result, Reply::Act { .. }) {
                return cancelled_reply();
            }
        } else if let Reply::Session { session, .. } = &result {
            self.active = session.state != SessionState::Closed;
        }
        HelperReply::Result { result }
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> HelperReply {
    HelperReply::Error {
        error: Failure::new(code, message),
    }
}

fn backend_error(error_value: anyhow::Error) -> HelperReply {
    error(
        ErrorCode::BackendUnavailable,
        format!("Desktop backend unavailable: {error_value:#}"),
    )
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
    use crate::{BackendInputFailure, Capture, Geometry, Input};
    use std::{
        io::{Cursor, PipeReader, PipeWriter},
        sync::{atomic::AtomicUsize, mpsc::Receiver},
        time::{Duration, Instant},
    };
    use vanora_protocol::computer_use::{
        Access, Action, Capabilities, Delivery, Scope, Target, TargetKind,
    };

    struct FixtureBackend {
        started: mpsc::Sender<()>,
        releases: Arc<AtomicUsize>,
    }

    impl Backend for FixtureBackend {
        fn targets(&mut self) -> Result<Vec<Target>> {
            Ok(vec![Target {
                id: "test".to_owned(),
                title: "Test desktop".to_owned(),
                kind: TargetKind::Display,
            }])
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
    }

    impl TestConnection {
        fn start() -> Self {
            let (command_read, command_write) = io::pipe().unwrap();
            let (response_read, response_write) = io::pipe().unwrap();
            let (start_tx, started) = mpsc::channel();
            let connections = Arc::new(AtomicUsize::new(0));
            let releases = Arc::new(AtomicUsize::new(0));
            let helper = thread::spawn({
                let connections = connections.clone();
                let releases = releases.clone();
                move || {
                    run_connection(BufReader::new(command_read), response_write, || {
                        connections.fetch_add(1, Ordering::Relaxed);
                        Ok(Box::new(FixtureBackend {
                            started: start_tx.clone(),
                            releases: releases.clone(),
                        }))
                    })
                }
            });
            Self {
                writer: Some(FramedWriter::new(command_write)),
                reader: FramedReader::new(BufReader::new(response_read)),
                helper,
                started,
                connections,
                releases,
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
            self.send(
                id,
                HelperCommand::Hello {
                    version: PROTOCOL_VERSION,
                },
            );
            assert!(matches!(
                self.receive(id),
                HelperReply::Hello {
                    version: PROTOCOL_VERSION
                }
            ));
        }

        fn open_and_begin_action(&mut self) {
            self.hello(1);
            self.send(2, HelperCommand::Open { grant: grant() });
            let HelperReply::Result {
                result:
                    Reply::Session {
                        frame: Some(frame), ..
                    },
            } = self.receive(2)
            else {
                panic!("opening the test desktop must return a frame");
            };
            self.send(
                3,
                HelperCommand::Execute {
                    request: Request::Act {
                        desktop_session_id: "desktop".to_owned(),
                        frame_id: frame.frame_id,
                        actions: vec![Action::Move { x: 0, y: 0 }],
                        observe_after: false,
                    },
                },
            );
            self.started.recv_timeout(Duration::from_secs(2)).unwrap();
        }

        fn finish(mut self) {
            drop(self.writer.take());
            self.helper.join().unwrap().unwrap();
        }
    }

    fn grant() -> Grant {
        Grant {
            desktop_session_id: "desktop".to_owned(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            max_image_width: 2,
            max_image_height: 2,
        }
    }

    fn cancel(id: &str) -> HelperCommand {
        HelperCommand::Cancel {
            desktop_session_id: id.to_owned(),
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
                    source: vanora_protocol::computer_use::Source::UserSelected {},
                    access: Access::Control,
                    purpose: "Fixture".to_owned(),
                },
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
                    session: vanora_protocol::computer_use::SessionInfo {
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
    fn stdin_eof_cancels_a_running_action_and_releases_its_input() {
        let mut connection = TestConnection::start();
        connection.open_and_begin_action();
        drop(connection.writer.take());
        assert_cancelled_action(connection.receive(3));
        assert!(connection.releases.load(Ordering::Relaxed) >= 1);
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
        let WorkCommand::Dispatch { cancelled, .. } = work.next().unwrap().command else {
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
        assert!(!cancelled.load(Ordering::Acquire));
    }
}
