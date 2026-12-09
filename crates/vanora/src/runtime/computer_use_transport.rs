//! The private connection between the agent and its desktop helper.

use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};

use crate::protocol::computer_use::{
    ACCESSIBILITY_ACTION_PROTOCOL_VERSION, Access, DESKTOP_TAKEOVER_PROTOCOL_VERSION, ErrorCode,
    Failure, HelperCommand, HelperReply, HelperRequest, HelperResponse, LEGACY_PROTOCOL_VERSION,
    MAX_RECORD_BYTES, NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION,
    OPERATION_ID_PROTOCOL_VERSION, PROTOCOL_VERSION, Reply, Request, SUPPORTED_PROTOCOL_VERSIONS,
    framing::FramedWriter,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::runtime::{CancellationToken, DesktopLaunch};

#[cfg(test)]
mod installed_tests;

#[cfg(windows)]
mod registered_windows;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const OPEN_TIMEOUT: Duration = Duration::from_secs(120);
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(750);

fn unsupported_version(version: u32) -> HelperReply {
    HelperReply::Error {
        error: Failure::new(
            ErrorCode::CapabilityUnavailable,
            format!("This request requires desktop helper protocol version {version}."),
        ),
    }
}

pub(crate) struct Transport {
    connection: Option<Connection>,
    pause: Option<PauseQueue>,
    next_id: u64,
    next_operation_id: u64,
    protocol_version: u32,
}

struct PauseQueue {
    desktop_session_id: String,
    receiver: mpsc::Receiver<oneshot::Sender<HelperReply>>,
}

pub(crate) type CloseReply = oneshot::Sender<std::result::Result<HelperReply, ()>>;

/// One explicitly correlated close may interrupt the current input request.
pub(crate) struct PriorityClose {
    pub(crate) receiver: oneshot::Receiver<CloseReply>,
    pub(crate) started: bool,
}

struct Connection {
    child: Option<Child>,
    writer: Option<HelperWriter>,
    reader: HelperReader,
}

type HelperWriter = Box<dyn AsyncWrite + Send + Unpin>;
type HelperReader = BufReader<Box<dyn AsyncRead + Send + Unpin>>;

impl Drop for Connection {
    fn drop(&mut self) {
        // EOF tells the helper to cancel operations and release input. With a named
        // pipe, dropping the reader also closes the other half of the same handle.
        drop(self.writer.take());
        if let Some(mut child) = self.child.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if !matches!(timeout(SHUTDOWN_TIMEOUT, child.wait()).await, Ok(Ok(_))) {
                    let _ = child.kill().await;
                }
            });
        }
    }
}

impl Transport {
    #[cfg(test)]
    pub(crate) async fn from_test_stream(
        stream: tokio::io::DuplexStream,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        let (reader, writer) = tokio::io::split(stream);
        Self::negotiate(Connection::new(None, reader, writer), cancellation).await
    }

    pub(crate) async fn start(
        path: &Path,
        args: &[OsString],
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        Self::start_with_desktop(path, args, cancellation, None).await
    }

    pub(crate) async fn start_with_desktop(
        path: &Path,
        args: &[OsString],
        cancellation: &CancellationToken,
        desktop: Option<&DesktopLaunch>,
    ) -> Result<Self> {
        ensure!(!cancellation.is_cancelled(), "cancelled");
        ensure!(path.is_absolute(), "desktop helper path must be absolute");
        let executable = path
            .canonicalize()
            .context("resolve desktop helper executable")?;
        let directory = executable
            .parent()
            .context("desktop helper must be a file")?;
        let mut helper = Command::new(&executable);
        helper.env_remove(crate::runtime::OSC7577_TOKEN_ENV);
        if let Some(DesktopLaunch::X11 {
            display,
            xauthority,
            accessibility_bus,
        }) = desktop
        {
            ensure!(
                display
                    .strip_prefix(':')
                    .is_some_and(|id| id.parse::<u16>().is_ok())
                    && xauthority.is_absolute(),
                "invalid X11 test desktop display or authority file"
            );
            for (index, argument) in args.iter().enumerate() {
                if argument == "--display" {
                    ensure!(
                        args.get(index + 1)
                            .is_some_and(|arg| arg == display.as_str()),
                        "helper display does not match the configured test desktop"
                    );
                }
                if let Some(value) = argument
                    .to_str()
                    .and_then(|arg| arg.strip_prefix("--display="))
                {
                    ensure!(
                        value == display,
                        "helper display does not match the configured test desktop"
                    );
                }
            }
            helper
                .env("DISPLAY", display)
                .env("XAUTHORITY", xauthority)
                .env_remove("VANORA_COMPUTER_USE_X11_A11Y_BUS")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env_remove("XDG_SESSION_TYPE");
            if let Some(bus) = accessibility_bus {
                helper.env("VANORA_COMPUTER_USE_X11_A11Y_BUS", bus);
            }
        }
        let mut child = helper
            .args(args)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Terminal output is reserved for the active frontend.
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("start desktop helper process")?;
        let stdin = child
            .stdin
            .take()
            .context("desktop helper stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("desktop helper stdout unavailable")?;
        Self::negotiate(Connection::new(Some(child), stdout, stdin), cancellation).await
    }

    pub(crate) async fn connect_windows_pipe(
        name: &str,
        helper_sid: &str,
        session_id: u32,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            ensure!(!cancellation.is_cancelled(), "cancelled");
            let pipe = registered_windows::connect(name, helper_sid, session_id)?;
            let (reader, writer) = tokio::io::split(pipe);
            Self::negotiate(Connection::new(None, reader, writer), cancellation).await
        }
        #[cfg(not(windows))]
        {
            let _ = (name, helper_sid, session_id, cancellation);
            bail!("a registered Windows desktop helper is only available on Windows")
        }
    }

    async fn negotiate(connection: Connection, cancellation: &CancellationToken) -> Result<Self> {
        let mut transport = Self {
            connection: Some(connection),
            pause: None,
            next_id: 1,
            next_operation_id: 1,
            protocol_version: PROTOCOL_VERSION,
        };
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            let reply = transport
                .request(HelperCommand::Hello { version }, cancellation)
                .await?;
            match reply {
                HelperReply::Hello { version: accepted } if accepted == version => {
                    transport.protocol_version = version;
                    return Ok(transport);
                }
                // An older helper can decline newer versions before opening any grant.
                HelperReply::Error { error }
                    if version > LEGACY_PROTOCOL_VERSION
                        && error.code == ErrorCode::InvalidRequest => {}
                _ => bail!("desktop helper rejected protocol version {version}"),
            }
        }
        bail!("desktop helper rejected the protocol handshake")
    }

    pub(crate) fn enable_pause(
        &mut self,
        desktop_session_id: String,
    ) -> Option<mpsc::Sender<oneshot::Sender<HelperReply>>> {
        if self.protocol_version < DESKTOP_TAKEOVER_PROTOCOL_VERSION || self.connection.is_none() {
            return None;
        }
        let (sender, receiver) = mpsc::channel(1);
        self.pause = Some(PauseQueue {
            desktop_session_id,
            receiver,
        });
        Some(sender)
    }

    pub(crate) async fn flush_pause(&mut self, cancellation: &CancellationToken) -> Result<()> {
        let Some((desktop_session_id, ticket)) = self.pause.as_mut().and_then(|pause| {
            pause
                .receiver
                .try_recv()
                .ok()
                .map(|ticket| (pause.desktop_session_id.clone(), ticket))
        }) else {
            return Ok(());
        };
        match self
            .request(HelperCommand::Pause { desktop_session_id }, cancellation)
            .await
        {
            Ok(reply) => {
                let _ = ticket.send(reply);
                Ok(())
            }
            Err(error) => {
                self.connection = None;
                self.pause = None;
                Err(error)
            }
        }
    }

    pub(crate) async fn execute(
        &mut self,
        request: Request,
        cancellation: &CancellationToken,
    ) -> Result<HelperReply> {
        self.execute_interruptible(request, cancellation, None)
            .await
    }

    pub(crate) async fn execute_interruptible(
        &mut self,
        request: Request,
        cancellation: &CancellationToken,
        close: Option<&mut PriorityClose>,
    ) -> Result<HelperReply> {
        if self.protocol_version < request.minimum_protocol_version() {
            return Ok(unsupported_version(request.minimum_protocol_version()));
        }
        let operation_id =
            if self.protocol_version >= OPERATION_ID_PROTOCOL_VERSION && request.sends_input() {
                let id = self.next_operation_id;
                self.next_operation_id = id
                    .checked_add(1)
                    .context("desktop operation IDs exhausted")?;
                Some(id)
            } else {
                None
            };
        self.request_interruptible(
            HelperCommand::Execute {
                request,
                operation_id,
            },
            cancellation,
            close,
        )
        .await
    }

    /// Older helpers did not provide an explicit capability answer.
    pub(crate) async fn native_selection_available(
        &mut self,
        access: Access,
        cancellation: &CancellationToken,
    ) -> Result<Option<bool>> {
        if self.protocol_version < NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION {
            return Ok(None);
        }
        match self
            .request(
                HelperCommand::NativeSelectionAvailability { access },
                cancellation,
            )
            .await?
        {
            HelperReply::NativeSelectionAvailability { available } => Ok(Some(available)),
            HelperReply::Error { error } => Err(error.into()),
            _ => bail!("unexpected desktop helper response"),
        }
    }

    pub(crate) async fn request(
        &mut self,
        command: HelperCommand,
        cancellation: &CancellationToken,
    ) -> Result<HelperReply> {
        self.request_interruptible(command, cancellation, None)
            .await
    }

    async fn request_interruptible(
        &mut self,
        command: HelperCommand,
        cancellation: &CancellationToken,
        close: Option<&mut PriorityClose>,
    ) -> Result<HelperReply> {
        ensure!(!cancellation.is_cancelled(), "cancelled");
        if self.protocol_version < command.minimum_protocol_version() {
            return Ok(unsupported_version(command.minimum_protocol_version()));
        }
        let (expected, cancel_session, request_timeout) = match &command {
            HelperCommand::Hello { .. } => (ExpectedReply::Hello, None, HANDSHAKE_TIMEOUT),
            HelperCommand::AvailableTargets => (ExpectedReply::Targets, None, REQUEST_TIMEOUT),
            HelperCommand::NativeSelectionAvailability { .. } => (
                ExpectedReply::NativeSelectionAvailability,
                None,
                REQUEST_TIMEOUT,
            ),
            HelperCommand::Execute { request, .. } => (
                if matches!(request, Request::Accessibility { .. }) {
                    ExpectedReply::Accessibility {
                        interactive: self.protocol_version >= ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
                    }
                } else {
                    ExpectedReply::Result
                },
                request.desktop_session_id().map(str::to_owned),
                REQUEST_TIMEOUT,
            ),
            HelperCommand::Open { grant } => (
                ExpectedReply::Result,
                Some(grant.desktop_session_id.clone()),
                OPEN_TIMEOUT,
            ),
            HelperCommand::OpenNative {
                desktop_session_id, ..
            } => (
                ExpectedReply::Result,
                Some(desktop_session_id.clone()),
                OPEN_TIMEOUT,
            ),
            HelperCommand::Cancel { .. } => (ExpectedReply::Result, None, REQUEST_TIMEOUT),
            HelperCommand::Pause { desktop_session_id }
            | HelperCommand::Resume { desktop_session_id } => (
                ExpectedReply::Session,
                Some(desktop_session_id.clone()),
                REQUEST_TIMEOUT,
            ),
        };
        let may_send_input =
            matches!(&command, HelperCommand::Execute { request, .. } if request.sends_input());
        let mut close = close.filter(|_| may_send_input);
        let close_session = cancel_session.as_deref();
        let can_pause = !matches!(&command, HelperCommand::Pause { .. });
        let id = allocate_id(&mut self.next_id)?;
        let record = encode(&HelperRequest { id, command })?;

        // Keep exclusive ownership for the whole exchange. Dropping its future can leave a
        // partial record or a submitted action, so the connection must then be closed.
        let mut connection = self
            .connection
            .take()
            .context("desktop helper connection is closed")?;
        let mut pause = self.pause.take();
        let mut started = false;
        let mut record_aligned = false;
        let mut close_ticket = None;
        // Keep the in-flight frame readers off the agent worker's stack, even
        // when the current turn is executing an unrelated tool.
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(anyhow!("cancelled")),
            result = timeout(request_timeout, Box::pin(async {
                if let (Some(close), Some(session)) = (close.as_deref_mut(), close_session)
                    && let Ok(ticket) = close.receiver.try_recv()
                {
                    // A queued close must not cause a still-unsubmitted input to start.
                    close.started = true;
                    close_ticket = Some(ticket);
                    let id = allocate_id(&mut self.next_id)?;
                    Connection::write(&mut connection.writer, &cancel_record(id, session)?).await?;
                    let reply = Connection::read_reply(&mut connection.reader, id, ExpectedReply::Result).await?;
                    let _ = close_ticket.take().expect("correlated close").send(Ok(reply));
                    return Ok(HelperReply::Error {
                        error: Failure::new(ErrorCode::Cancelled, "The desktop closed before input was sent."),
                    });
                }
                started = true;
                Connection::write(&mut connection.writer, &record).await?;
                record_aligned = true;
                let mut pending_pause = None;
                let mut pending_close = None;
                let reply = {
                    // A pause must not discard any partial bytes already read for this reply.
                    let reading = Connection::read_reply(&mut connection.reader, id, expected);
                    tokio::pin!(reading);
                    let queue = pause.as_mut().filter(|queue| {
                        can_pause && close_session == Some(&queue.desktop_session_id)
                    });
                    tokio::select! {
                        biased;
                        Some(ticket) = async { (&mut close.as_deref_mut()?.receiver).await.ok() } => {
                            let close = close.as_deref_mut().expect("active close queue");
                            close.started = true;
                            close_ticket = Some(ticket);
                            let id = allocate_id(&mut self.next_id)?;
                            let record = cancel_record(id, close_session.expect("input belongs to a grant"))?;
                            record_aligned = false;
                            Connection::write(&mut connection.writer, &record).await?;
                            record_aligned = true;
                            pending_close = Some(id);
                            reading.await
                        }
                        Some((desktop_session_id, ticket)) = async {
                            let queue = queue?;
                            Some((queue.desktop_session_id.clone(), queue.receiver.recv().await?))
                        } => {
                            let id = allocate_id(&mut self.next_id)?;
                            let command = HelperCommand::Pause { desktop_session_id };
                            let record = encode(&HelperRequest { id, command })?;
                            record_aligned = false;
                            Connection::write(&mut connection.writer, &record).await?;
                            record_aligned = true;
                            pending_pause = Some((id, ticket));
                            reading.await
                        }
                        reply = &mut reading => reply,
                    }
                }?;
                if let Some((id, ticket)) = pending_pause {
                    let reply = Connection::read_reply(&mut connection.reader, id, ExpectedReply::Session).await?;
                    let _ = ticket.send(reply);
                }
                if let Some(id) = pending_close {
                    let reply = Connection::read_reply(&mut connection.reader, id, ExpectedReply::Result).await?;
                    let _ = close_ticket.take().expect("correlated close").send(Ok(reply));
                }
                Ok(reply)
            })) => result.unwrap_or_else(|_| Err(anyhow!("desktop helper request timed out"))),
        };
        match result {
            Ok(reply) => {
                self.connection = Some(connection);
                self.pause = pause;
                Ok(reply)
            }
            Err(error) => {
                if let Some(ticket) = close_ticket {
                    let _ = ticket.send(Err(()));
                } else if record_aligned && let Some(desktop_session_id) = cancel_session {
                    let _ = timeout(CANCEL_WRITE_TIMEOUT, async {
                        let id = allocate_id(&mut self.next_id)?;
                        Connection::write(
                            &mut connection.writer,
                            &cancel_record(id, &desktop_session_id)?,
                        )
                        .await
                    })
                    .await;
                }
                if may_send_input && started {
                    return Err(error.context("delivery_unknown"));
                }
                Err(error)
            }
        }
    }
}

fn cancel_record(id: u64, desktop_session_id: &str) -> Result<Vec<u8>> {
    encode(&HelperRequest {
        id,
        command: HelperCommand::Cancel {
            desktop_session_id: desktop_session_id.to_owned(),
        },
    })
}

fn allocate_id(next: &mut u64) -> Result<u64> {
    let id = *next;
    *next = id
        .checked_add(1)
        .context("desktop helper request IDs exhausted")?;
    Ok(id)
}

#[derive(Clone, Copy)]
enum ExpectedReply {
    Hello,
    Targets,
    NativeSelectionAvailability,
    Result,
    Session,
    Accessibility { interactive: bool },
}

impl Connection {
    fn new(
        child: Option<Child>,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            child,
            writer: Some(Box::new(writer)),
            reader: BufReader::new(Box::new(reader)),
        }
    }

    async fn write(writer: &mut Option<HelperWriter>, record: &[u8]) -> Result<()> {
        let writer = writer
            .as_mut()
            .context("desktop helper writer was closed")?;
        writer
            .write_all(record)
            .await
            .context("write desktop helper request")?;
        writer.flush().await.context("flush desktop helper request")
    }

    async fn read_reply(
        reader: &mut HelperReader,
        id: u64,
        expected: ExpectedReply,
    ) -> Result<HelperReply> {
        let record = read_record(reader, MAX_RECORD_BYTES).await?;
        let response = serde_json::from_slice::<HelperResponse>(&record)
            .map_err(|_| anyhow!("invalid desktop helper response"))?;
        ensure!(
            response.id == id,
            "desktop helper response ID did not match the request"
        );
        let expected_kind = match (expected, &response.reply) {
            (_, HelperReply::Error { .. })
            | (ExpectedReply::Hello, HelperReply::Hello { .. })
            | (ExpectedReply::Targets, HelperReply::Targets { .. })
            | (
                ExpectedReply::NativeSelectionAvailability,
                HelperReply::NativeSelectionAvailability { .. },
            )
            | (
                ExpectedReply::Session,
                HelperReply::Result {
                    result: Reply::Session { .. } | Reply::Error { .. },
                },
            )
            | (
                ExpectedReply::Accessibility { .. },
                HelperReply::Result {
                    result: Reply::Accessibility { .. } | Reply::Error { .. },
                },
            )
            | (
                ExpectedReply::Accessibility { interactive: true },
                HelperReply::Result {
                    result: Reply::AccessibilityInteractive { .. },
                },
            ) => true,
            (ExpectedReply::Result, HelperReply::Result { result }) => !matches!(
                result,
                Reply::Accessibility { .. } | Reply::AccessibilityInteractive { .. }
            ),
            _ => false,
        };
        ensure!(
            expected_kind,
            "desktop helper returned the wrong reply kind"
        );
        Ok(response.reply)
    }
}

fn encode(request: &HelperRequest) -> Result<Vec<u8>> {
    let mut record = Vec::new();
    FramedWriter::new(&mut record)
        .write(request)
        .context("encode desktop helper request")?;
    Ok(record)
}

async fn read_record<R: AsyncBufRead + Unpin>(reader: &mut R, limit: usize) -> Result<Vec<u8>> {
    let mut record = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .context("read desktop helper response")?;
        ensure!(
            !available.is_empty(),
            "desktop helper closed stdout before a complete response"
        );
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.unwrap_or(available.len());
        ensure!(
            record.len().saturating_add(length) <= limit,
            "desktop helper response exceeds the record limit"
        );
        record.extend_from_slice(&available[..length]);
        reader.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(record);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_duplex_helper_handshakes_and_observes_eof_on_drop() -> Result<()> {
        let (runtime, helper) = tokio::io::duplex(1024);
        let peer = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(helper);
            let mut reader = BufReader::new(reader);
            let request: HelperRequest =
                serde_json::from_slice(&read_record(&mut reader, MAX_RECORD_BYTES).await?)?;
            assert_eq!(
                request.command,
                HelperCommand::Hello {
                    version: PROTOCOL_VERSION
                }
            );
            let mut reply = serde_json::to_vec(&HelperResponse {
                id: request.id,
                reply: HelperReply::Hello {
                    version: PROTOCOL_VERSION,
                },
            })?;
            reply.push(b'\n');
            writer.write_all(&reply).await?;
            assert!(reader.fill_buf().await?.is_empty());
            Ok::<_, anyhow::Error>(())
        });

        let (reader, writer) = tokio::io::split(runtime);
        let transport = Transport::negotiate(
            Connection::new(None, reader, writer),
            &CancellationToken::new(),
        )
        .await?;
        assert_eq!(transport.protocol_version, PROTOCOL_VERSION);
        drop(transport);
        timeout(Duration::from_secs(3), peer).await???;
        Ok(())
    }

    #[tokio::test]
    async fn a_close_queued_before_dispatch_never_sends_input() -> Result<()> {
        let (runtime, helper) = tokio::io::duplex(1024);
        let peer = async {
            let (reader, mut writer) = tokio::io::split(helper);
            let mut requests = BufReader::new(reader).lines();
            let hello: HelperRequest =
                serde_json::from_str(&requests.next_line().await?.context("helper handshake")?)?;
            let mut response = serde_json::to_vec(&HelperResponse {
                id: hello.id,
                reply: HelperReply::Hello {
                    version: PROTOCOL_VERSION,
                },
            })?;
            response.push(b'\n');
            writer.write_all(&response).await?;

            let close: HelperRequest =
                serde_json::from_str(&requests.next_line().await?.context("helper close")?)?;
            assert_eq!(
                close.command,
                HelperCommand::Cancel {
                    desktop_session_id: "desktop".to_owned(),
                }
            );
            let mut response = serde_json::to_vec(&HelperResponse {
                id: close.id,
                reply: HelperReply::Error {
                    error: Failure::new(ErrorCode::SessionClosed, "The fixture is already closed."),
                },
            })?;
            response.push(b'\n');
            writer.write_all(&response).await?;
            assert!(requests.next_line().await?.is_none());
            Ok::<(), anyhow::Error>(())
        };
        let runtime = async {
            let token = CancellationToken::new();
            let mut runtime = Transport::from_test_stream(runtime, &token).await?;
            let (interrupt, receiver) = oneshot::channel();
            let (acknowledge, reply) = oneshot::channel();
            assert!(interrupt.send(acknowledge).is_ok());
            let mut close = PriorityClose {
                receiver,
                started: false,
            };
            let input = runtime
                .execute_interruptible(
                    Request::Act {
                        desktop_session_id: "desktop".to_owned(),
                        frame_id: "stale".to_owned(),
                        actions: Vec::new(),
                        observe_after: true,
                    },
                    &token,
                    Some(&mut close),
                )
                .await?;
            assert!(close.started);
            assert!(
                matches!(input, HelperReply::Error { error } if error.code == ErrorCode::Cancelled)
            );
            assert!(
                matches!(reply.await?, Ok(HelperReply::Error { error }) if error.code == ErrorCode::SessionClosed)
            );
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(peer, runtime)
        })
        .await??;
        Ok(())
    }
    #[cfg(unix)]
    use crate::protocol::computer_use::{
        ACCESSIBILITY_PROTOCOL_VERSION, NATIVE_SELECTION_PROTOCOL_VERSION,
    };

    #[tokio::test]
    async fn framing_bounds_the_record_without_counting_its_delimiter() {
        let mut reader = BufReader::with_capacity(3, b"1234\nabc\r\n12345\n".as_slice());
        assert_eq!(read_record(&mut reader, 4).await.unwrap(), b"1234");
        assert_eq!(read_record(&mut reader, 4).await.unwrap(), b"abc\r");
        let error = read_record(&mut reader, 4).await.unwrap_err();
        assert!(error.to_string().contains("exceeds the record limit"));
    }

    #[tokio::test]
    async fn framing_rejects_a_partial_record_at_eof() {
        let mut reader = BufReader::with_capacity(2, b"123".as_slice());
        let error = read_record(&mut reader, 4).await.unwrap_err();
        assert!(error.to_string().contains("before a complete response"));
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use crate::protocol::computer_use::Action;
        use std::{fs, path::PathBuf};

        fn helper_script(script: &str) -> (tempfile::TempDir, PathBuf) {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("desktop-helper");
            fs::write(&path, format!("set -eu\ncd \"${{0%/*}}\"\n{script}\n")).unwrap();
            (directory, path)
        }

        async fn start_fixture(path: &Path, token: &CancellationToken) -> Transport {
            // Let the shell read the script so concurrent test forks cannot make it busy.
            Transport::start(Path::new("/bin/sh"), &[path.as_os_str().to_owned()], token)
                .await
                .unwrap()
        }

        fn fixture(script: &str) -> (tempfile::TempDir, PathBuf) {
            fixture_at_version(PROTOCOL_VERSION, script)
        }

        fn first_request_id(version: u32) -> u64 {
            u64::from(PROTOCOL_VERSION - version) + 2
        }

        fn fixture_at_version(version: u32, script: &str) -> (tempfile::TempDir, PathBuf) {
            let mut source = String::new();
            for offered in (version..=PROTOCOL_VERSION).rev() {
                let reply = if offered == version {
                    HelperReply::Hello { version }
                } else {
                    HelperReply::Error {
                        error: Failure::new(ErrorCode::InvalidRequest, "unsupported version"),
                    }
                };
                let response = serde_json::to_string(&HelperResponse {
                    id: u64::from(PROTOCOL_VERSION - offered) + 1,
                    reply,
                })
                .unwrap();
                source.push_str(&format!(
                    "IFS= read -r hello\nprintf '%s\\n' \"$hello\" > hello-{offered}\nprintf '%s\\n' '{response}'\n"
                ));
            }
            source.push_str(&format!("next_id={}\n", first_request_id(version)));
            source.push_str(script);
            helper_script(&source)
        }

        fn action() -> Request {
            Request::Act {
                desktop_session_id: "desktop".to_owned(),
                frame_id: "frame".to_owned(),
                actions: vec![Action::Move { x: 2, y: 4 }],
                observe_after: true,
            }
        }

        async fn wait_for_file(path: PathBuf) {
            timeout(Duration::from_secs(3), async {
                while !path.is_file() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn validates_reply_id_and_discards_unmatched_connection() {
            let (_directory, path) = fixture(
                "IFS= read -r request\n\
                 printf '%s\\n' '{\"id\":2,\"reply\":{\"type\":\"targets\",\"targets\":[]}}'\n\
                 IFS= read -r request\n\
                 printf '%s\\n' '{\"id\":9,\"reply\":{\"type\":\"targets\",\"targets\":[]}}'",
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let reply = transport
                .request(HelperCommand::AvailableTargets, &token)
                .await
                .unwrap();
            assert_eq!(
                reply,
                HelperReply::Targets {
                    targets: Vec::new()
                }
            );
            let error = transport
                .request(HelperCommand::AvailableTargets, &token)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("ID did not match"));
            let error = transport
                .request(HelperCommand::AvailableTargets, &token)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("connection is closed"));
        }

        #[tokio::test]
        async fn isolated_x11_helper_receives_the_configured_accessibility_bus() -> Result<()> {
            let hello = serde_json::to_string(&HelperResponse {
                id: 1,
                reply: HelperReply::Hello {
                    version: PROTOCOL_VERSION,
                },
            })?;
            let (directory, path) = helper_script(&format!(
                "test \"$DISPLAY\" = ':91'\n\
                 test \"$VANORA_COMPUTER_USE_X11_A11Y_BUS\" = 'unix:path=/tmp/fixture-a11y-bus'\n\
                 IFS= read -r hello\n\
                 printf '%s\\n' '{hello}'"
            ));
            let desktop = DesktopLaunch::X11 {
                display: ":91".into(),
                xauthority: directory.path().join("Xauthority"),
                accessibility_bus: Some("unix:path=/tmp/fixture-a11y-bus".into()),
            };
            Transport::start_with_desktop(
                Path::new("/bin/sh"),
                &[path.into_os_string()],
                &CancellationToken::new(),
                Some(&desktop),
            )
            .await?;
            Ok(())
        }

        #[tokio::test]
        async fn cancel_sends_a_correlated_command_then_closes_the_helper_input() {
            let (directory, path) = fixture(
                "IFS= read -r request\n\
                 printf '%s\\n' \"$request\" > request-record\n\
                 : > received\n\
                 IFS= read -r cancel\n\
                 printf '%s\\n' \"$cancel\" > cancel-record\n\
                 if ! IFS= read -r unused; then : > released; fi",
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let pause = transport.enable_pause("desktop".into()).unwrap();
            let mut operation = Box::pin(transport.execute(action(), &token));
            tokio::select! {
                result = &mut operation => panic!("unexpected early reply: {result:?}"),
                () = wait_for_file(directory.path().join("received")) => {}
            }
            let line = fs::read(directory.path().join("request-record")).unwrap();
            assert_eq!(
                serde_json::from_slice::<HelperRequest>(&line).unwrap(),
                HelperRequest {
                    id: 2,
                    command: HelperCommand::Execute {
                        request: action(),
                        operation_id: Some(1),
                    },
                }
            );
            let (ticket, result) = oneshot::channel();
            pause.try_send(ticket).unwrap();
            token.cancel();
            let error = operation.await.unwrap_err();
            assert_eq!(error.to_string(), "delivery_unknown");
            assert!(result.await.is_err());
            wait_for_file(directory.path().join("released")).await;
            let line = fs::read(directory.path().join("cancel-record")).unwrap();
            let request: HelperRequest = serde_json::from_slice(&line).unwrap();
            assert_eq!(
                request,
                HelperRequest {
                    id: 3,
                    command: HelperCommand::Cancel {
                        desktop_session_id: "desktop".to_owned()
                    },
                }
            );
            assert!(transport.connection.is_none());
        }

        fn desktop_state(
            id: u64,
            state: crate::protocol::computer_use::SessionState,
        ) -> HelperResponse {
            HelperResponse {
                id,
                reply: HelperReply::Result {
                    result: Reply::Session {
                        session: crate::protocol::computer_use::SessionInfo {
                            desktop_session_id: "desktop".into(),
                            state,
                            access: crate::protocol::computer_use::Access::Control,
                            scope: crate::protocol::computer_use::Scope::TestDesktop,
                            target: None,
                            capabilities: Default::default(),
                        },
                        frame: None,
                    },
                },
            }
        }

        #[tokio::test]
        async fn pause_interleaves_with_an_action_without_losing_partial_response_bytes() {
            use crate::protocol::computer_use::SessionState;

            let paused = desktop_state(3, SessionState::Paused);
            let serialized = serde_json::to_string(&paused).unwrap();
            let (directory, path) = fixture(&format!(
                r#"IFS= read -r action
printf '%s' '{{"id":2,"reply":{{"type":'
: > partial
IFS= read -r pause
printf '%s\n' "$pause" > pause-record
printf '%s\n' '"error","error":{{"code":"user_paused","message":"fixture paused"}}}}}}'
printf '%s\n' '{serialized}'"#
            ));
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let pause = transport.enable_pause("desktop".into()).unwrap();
            let mut operation = Box::pin(transport.execute(action(), &token));
            tokio::select! {
                biased;
                result = &mut operation => panic!("unexpected early reply: {result:?}"),
                () = wait_for_file(directory.path().join("partial")) => {}
            }
            let (ticket, response) = oneshot::channel();
            pause.try_send(ticket).unwrap();
            assert!(matches!(
                operation.await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::UserPaused
            ));
            assert_eq!(response.await.unwrap(), paused.reply);
            let request: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("pause-record")).unwrap())
                    .unwrap();
            assert_eq!(
                request,
                HelperRequest {
                    id: 3,
                    command: HelperCommand::Pause {
                        desktop_session_id: "desktop".into()
                    },
                }
            );
        }

        #[tokio::test]
        async fn idle_flush_delivers_the_helper_pause_and_accepts_resume() {
            use crate::protocol::computer_use::SessionState;

            let paused = desktop_state(2, SessionState::Paused);
            let active = desktop_state(3, SessionState::Active);
            let (directory, path) = fixture(&format!(
                r#"IFS= read -r pause
printf '%s\n' "$pause" > pause-record
printf '%s\n' '{}'
IFS= read -r resume
printf '%s\n' "$resume" > resume-record
printf '%s\n' '{}'"#,
                serde_json::to_string(&paused).unwrap(),
                serde_json::to_string(&active).unwrap(),
            ));
            let token = CancellationToken::new();
            let desktop_session_id = "desktop".to_owned();
            let mut transport = start_fixture(&path, &token).await;
            let pause = transport.enable_pause(desktop_session_id.clone()).unwrap();
            transport.flush_pause(&token).await.unwrap();
            assert!(!directory.path().join("pause-record").exists());
            let (ticket, response) = oneshot::channel();
            pause.try_send(ticket).unwrap();
            transport.flush_pause(&token).await.unwrap();
            assert_eq!(response.await.unwrap(), paused.reply);
            assert_eq!(
                transport
                    .request(HelperCommand::Resume { desktop_session_id }, &token)
                    .await
                    .unwrap(),
                active.reply
            );
        }

        #[tokio::test]
        async fn unmatched_pause_response_closes_the_connection_and_drops_the_ticket() {
            let (directory, path) = fixture(
                r#"IFS= read -r action
: > received
IFS= read -r pause
printf '%s\n' '{"id":2,"reply":{"type":"error","error":{"code":"user_paused","message":"fixture paused"}}}'
printf '%s\n' '{"id":9,"reply":{"type":"error","error":{"code":"session_closed","message":"wrong request"}}}'
IFS= read -r cancel
printf '%s\n' "$cancel" > cancel-record
if ! IFS= read -r unused; then : > released; fi"#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let pause = transport.enable_pause("desktop".into()).unwrap();
            let mut operation = Box::pin(transport.execute(action(), &token));
            tokio::select! {
                result = &mut operation => panic!("unexpected early reply: {result:?}"),
                () = wait_for_file(directory.path().join("received")) => {}
            }
            let (ticket, response) = oneshot::channel();
            pause.try_send(ticket).unwrap();
            let error = operation.await.unwrap_err();
            assert_eq!(error.to_string(), "delivery_unknown");
            assert!(format!("{error:#}").contains("response ID did not match"));
            assert!(response.await.is_err());
            assert!(pause.is_closed());
            assert!(transport.connection.is_none());
            wait_for_file(directory.path().join("released")).await;
            let request: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("cancel-record")).unwrap())
                    .unwrap();
            assert_eq!(
                request,
                HelperRequest {
                    id: 4,
                    command: HelperCommand::Cancel {
                        desktop_session_id: "desktop".into(),
                    },
                }
            );
        }

        #[tokio::test]
        async fn legacy_handshake_omits_operation_ids_before_sending_any_input() {
            let (directory, path) = fixture_at_version(
                LEGACY_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"error","error":{"code":"session_closed","message":"fixture request matched"}}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            assert!(matches!(
                transport.execute(action(), &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::SessionClosed
            ));
            for version in LEGACY_PROTOCOL_VERSION..=PROTOCOL_VERSION {
                let bytes = fs::read(directory.path().join(format!("hello-{version}"))).unwrap();
                let hello = serde_json::from_slice::<HelperRequest>(&bytes).unwrap();
                assert_eq!(hello.command, HelperCommand::Hello { version });
            }
            let bytes = fs::read(directory.path().join("request")).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["id"], first_request_id(LEGACY_PROTOCOL_VERSION));
            assert!(request["command"].get("operationId").is_none());
        }

        #[tokio::test]
        async fn version_two_refuses_accessibility_and_preserves_operation_ids() {
            let (directory, path) = fixture_at_version(
                OPERATION_ID_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"error","error":{"code":"session_closed","message":"fixture request matched"}}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let accessibility = Request::Accessibility {
                desktop_session_id: "desktop".into(),
            };
            assert!(matches!(
                transport.execute(accessibility, &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            transport.execute(action(), &token).await.unwrap();
            let bytes = fs::read(directory.path().join("request")).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                request["id"],
                first_request_id(OPERATION_ID_PROTOCOL_VERSION)
            );
            assert_eq!(request["command"]["operationId"], 1);
        }

        #[tokio::test]
        async fn version_three_reads_accessibility_and_refuses_invocation() {
            let (directory, path) = fixture_at_version(
                ACCESSIBILITY_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"result","result":{"type":"accessibility","snapshotId":"scoped","tree":{"nodes":[],"truncated":false}}}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let invoke = Request::Invoke {
                desktop_session_id: "desktop".into(),
                snapshot_id: "scoped".into(),
                element_id: "opaque".into(),
                observe_after: false,
            };
            assert!(matches!(
                transport.execute(invoke, &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            let accessibility = Request::Accessibility {
                desktop_session_id: "desktop".into(),
            };
            assert!(matches!(
                transport.execute(accessibility, &token).await.unwrap(),
                HelperReply::Result {
                    result: Reply::Accessibility { .. }
                }
            ));
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.path().join("request")).unwrap())
                    .unwrap();
            assert_eq!(record["command"]["request"]["action"], "accessibility");
            assert!(record["command"].get("operationId").is_none());
        }

        #[tokio::test]
        async fn version_four_keeps_interactive_snapshots_but_does_not_open_a_picker() {
            let (directory, path) = fixture_at_version(
                ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"result","result":{"type":"accessibility_interactive","snapshotId":"scoped","tree":{"nodes":[],"truncated":false},"invokable":[]}}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let open = HelperCommand::OpenNative {
                desktop_session_id: "desktop".into(),
                access: crate::protocol::computer_use::Access::Observe,
                clipboard_write: false,
                max_image_width: 120,
                max_image_height: 120,
            };
            assert!(matches!(
                transport.request(open, &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            let accessibility = Request::Accessibility {
                desktop_session_id: "desktop".into(),
            };
            assert!(matches!(
                transport
                    .execute(accessibility.clone(), &token)
                    .await
                    .unwrap(),
                HelperReply::Result {
                    result: Reply::AccessibilityInteractive { .. }
                }
            ));
            let record: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("request")).unwrap())
                    .unwrap();
            assert_eq!(
                record,
                HelperRequest {
                    id: first_request_id(ACCESSIBILITY_ACTION_PROTOCOL_VERSION),
                    command: HelperCommand::Execute {
                        request: accessibility,
                        operation_id: None
                    },
                }
            );
        }

        #[tokio::test]
        async fn native_selection_probe_matches_the_requested_access() {
            let (directory, path) = fixture(
                r#"IFS= read -r observe
printf '%s\n' "$observe" > observe
printf '{"id":%s,"reply":{"type":"native_selection_availability","available":true}}\n' "$next_id"
IFS= read -r control
printf '%s\n' "$control" > control
printf '{"id":%s,"reply":{"type":"native_selection_availability","available":false}}\n' "$((next_id + 1))""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            for (file, access, available) in [
                ("observe", Access::Observe, true),
                ("control", Access::Control, false),
            ] {
                assert_eq!(
                    transport
                        .native_selection_available(access, &token)
                        .await
                        .unwrap(),
                    Some(available)
                );
                let request: HelperRequest =
                    serde_json::from_slice(&fs::read(directory.path().join(file)).unwrap())
                        .unwrap();
                assert_eq!(
                    request.command,
                    HelperCommand::NativeSelectionAvailability { access }
                );
            }
        }

        #[tokio::test]
        async fn version_seven_skips_native_selection_probe_without_spending_an_id() {
            use crate::protocol::computer_use::CLIPBOARD_PROTOCOL_VERSION;

            let (directory, path) = fixture_at_version(
                CLIPBOARD_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"targets","targets":[]}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            assert_eq!(
                transport
                    .native_selection_available(Access::Observe, &token)
                    .await
                    .unwrap(),
                None
            );
            assert!(matches!(
                transport
                    .request(HelperCommand::AvailableTargets, &token)
                    .await
                    .unwrap(),
                HelperReply::Targets { .. }
            ));
            let request: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("request")).unwrap())
                    .unwrap();
            assert_eq!(request.id, first_request_id(CLIPBOARD_PROTOCOL_VERSION));
            assert_eq!(request.command, HelperCommand::AvailableTargets);
        }

        #[tokio::test]
        async fn version_five_refuses_takeover_without_spending_a_request_id() {
            let (directory, path) = fixture_at_version(
                NATIVE_SELECTION_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"targets","targets":[]}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let desktop_session_id = "desktop".to_owned();
            assert!(transport.enable_pause(desktop_session_id.clone()).is_none());
            assert!(matches!(
                transport
                    .request(HelperCommand::Pause { desktop_session_id }, &token)
                    .await
                    .unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            assert!(matches!(
                transport
                    .request(HelperCommand::AvailableTargets, &token)
                    .await
                    .unwrap(),
                HelperReply::Targets { .. }
            ));
            let request: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("request")).unwrap())
                    .unwrap();
            assert_eq!(
                request.id,
                first_request_id(NATIVE_SELECTION_PROTOCOL_VERSION)
            );
            assert_eq!(request.command, HelperCommand::AvailableTargets);
        }

        #[tokio::test]
        async fn version_six_keeps_control_and_rejects_clipboard_requests() {
            use crate::protocol::computer_use::{Access, Grant, Scope, TypeMethod};

            let (directory, path) = fixture_at_version(
                DESKTOP_TAKEOVER_PROTOCOL_VERSION,
                r#"IFS= read -r request
printf '%s\n' "$request" > request
printf '{"id":%s,"reply":{"type":"error","error":{"code":"session_closed","message":"fixture request matched"}}}\n' "$next_id""#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let desktop_session_id = "desktop".to_owned();
            assert!(transport.enable_pause(desktop_session_id.clone()).is_some());
            let grant = Grant {
                desktop_session_id: desktop_session_id.clone(),
                scope: Scope::TestDesktop,
                access: Access::Control,
                clipboard_write: true,
                max_image_width: 120,
                max_image_height: 120,
            };
            assert!(matches!(
                transport.request(HelperCommand::Open { grant }, &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            let paste = Request::Act {
                desktop_session_id,
                frame_id: "frame".to_owned(),
                actions: vec![Action::Type {
                    text: "test".to_owned(),
                    method: TypeMethod::Paste,
                }],
                observe_after: false,
            };
            assert!(matches!(
                transport.execute(paste, &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::CapabilityUnavailable
            ));
            assert!(matches!(
                transport.execute(action(), &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::SessionClosed
            ));
            let request: HelperRequest =
                serde_json::from_slice(&fs::read(directory.path().join("request")).unwrap())
                    .unwrap();
            assert_eq!(
                request.id,
                first_request_id(DESKTOP_TAKEOVER_PROTOCOL_VERSION)
            );
            assert_eq!(
                request.command,
                HelperCommand::Execute {
                    request: action(),
                    operation_id: Some(1)
                }
            );
        }

        #[tokio::test]
        async fn dropping_an_in_flight_future_closes_the_connection() {
            let (directory, path) = fixture(
                "IFS= read -r request\n\
                 : > received\n\
                 if ! IFS= read -r unused; then : > released; fi",
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let mut operation = Box::pin(transport.execute(action(), &token));
            tokio::select! {
                result = &mut operation => panic!("unexpected early reply: {result:?}"),
                () = wait_for_file(directory.path().join("received")) => {}
            }
            drop(operation);
            wait_for_file(directory.path().join("released")).await;
            assert!(transport.connection.is_none());
        }
    }
}
