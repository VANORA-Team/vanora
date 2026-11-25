//! The private stdio connection between the agent and its desktop helper.

use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};
use vanora_protocol::computer_use::{
    ACCESSIBILITY_ACTION_PROTOCOL_VERSION, ACCESSIBILITY_PROTOCOL_VERSION, ErrorCode, Failure,
    HelperCommand, HelperReply, HelperRequest, HelperResponse, LEGACY_PROTOCOL_VERSION,
    MAX_RECORD_BYTES, OPERATION_ID_PROTOCOL_VERSION, PROTOCOL_VERSION, Reply, Request,
    framing::FramedWriter,
};

use crate::{CancellationToken, DesktopLaunch};

#[cfg(test)]
mod installed_tests;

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
    next_id: u64,
    next_operation_id: u64,
    protocol_version: u32,
}

struct Connection {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // EOF tells the helper to cancel active operations and release held input.
        drop(self.stdin.take());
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
        let mut transport = Self {
            connection: Some(Connection {
                child: Some(child),
                stdin: Some(stdin),
                stdout: BufReader::new(stdout),
            }),
            next_id: 1,
            next_operation_id: 1,
            protocol_version: PROTOCOL_VERSION,
        };
        for version in [
            PROTOCOL_VERSION,
            ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
            ACCESSIBILITY_PROTOCOL_VERSION,
            OPERATION_ID_PROTOCOL_VERSION,
            LEGACY_PROTOCOL_VERSION,
        ] {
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

    pub(crate) async fn execute(
        &mut self,
        request: Request,
        cancellation: &CancellationToken,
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
        self.request(
            HelperCommand::Execute {
                request,
                operation_id,
            },
            cancellation,
        )
        .await
    }

    pub(crate) async fn request(
        &mut self,
        command: HelperCommand,
        cancellation: &CancellationToken,
    ) -> Result<HelperReply> {
        ensure!(!cancellation.is_cancelled(), "cancelled");
        if self.protocol_version < command.minimum_protocol_version() {
            return Ok(unsupported_version(command.minimum_protocol_version()));
        }
        let (expected, cancel_session, request_timeout) = match &command {
            HelperCommand::Hello { .. } => (ExpectedReply::Hello, None, HANDSHAKE_TIMEOUT),
            HelperCommand::AvailableTargets => (ExpectedReply::Targets, None, REQUEST_TIMEOUT),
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
        };
        let may_send_input =
            matches!(&command, HelperCommand::Execute { request, .. } if request.sends_input());
        let id = self.allocate_id()?;
        let record = encode(&HelperRequest { id, command })?;

        // Keep exclusive ownership for the whole exchange. Dropping its future can leave a
        // partial record or a submitted action, so the connection must then be closed.
        let mut connection = self
            .connection
            .take()
            .context("desktop helper connection is closed")?;
        let mut started = false;
        let mut written = false;
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(anyhow!("cancelled")),
            result = timeout(request_timeout, async {
                started = true;
                connection.write(&record).await?;
                written = true;
                connection.read_reply(id, expected).await
            }) => result.unwrap_or_else(|_| Err(anyhow!("desktop helper request timed out"))),
        };
        match result {
            Ok(reply) => {
                self.connection = Some(connection);
                Ok(reply)
            }
            Err(error) => {
                if written && let Some(desktop_session_id) = cancel_session {
                    let _ = timeout(CANCEL_WRITE_TIMEOUT, async {
                        let id = self.allocate_id()?;
                        let command = HelperCommand::Cancel { desktop_session_id };
                        connection
                            .write(&encode(&HelperRequest { id, command })?)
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

    fn allocate_id(&mut self) -> Result<u64> {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .context("desktop helper request IDs exhausted")?;
        Ok(id)
    }
}

#[derive(Clone, Copy)]
enum ExpectedReply {
    Hello,
    Targets,
    Result,
    Accessibility { interactive: bool },
}

impl Connection {
    async fn write(&mut self, record: &[u8]) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .context("desktop helper stdin was closed")?;
        stdin
            .write_all(record)
            .await
            .context("write desktop helper request")?;
        stdin.flush().await.context("flush desktop helper request")
    }

    async fn read_reply(&mut self, id: u64, expected: ExpectedReply) -> Result<HelperReply> {
        let record = read_record(&mut self.stdout, MAX_RECORD_BYTES).await?;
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
        use std::{fs, path::PathBuf};
        use vanora_protocol::computer_use::Action;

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
            let hello = serde_json::to_string(&HelperResponse {
                id: 1,
                reply: HelperReply::Hello {
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();
            helper_script(&format!(
                "IFS= read -r hello\nprintf '%s\\n' '{hello}'\n{script}"
            ))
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
            token.cancel();
            let error = operation.await.unwrap_err();
            assert_eq!(error.to_string(), "delivery_unknown");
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

        #[tokio::test]
        async fn legacy_handshake_omits_operation_ids_before_sending_any_input() {
            let (directory, path) = helper_script(
                "IFS= read -r latest\n\
                 printf '%s\\n' \"$latest\" > latest\n\
                 printf '%s\\n' '{\"id\":1,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r accessibility_actions\n\
                 printf '%s\\n' \"$accessibility_actions\" > accessibility-actions\n\
                 printf '%s\\n' '{\"id\":2,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' \"$previous\" > previous\n\
                 printf '%s\\n' '{\"id\":3,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r operation_ids\n\
                 printf '%s\\n' \"$operation_ids\" > operation-ids\n\
                 printf '%s\\n' '{\"id\":4,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r legacy\n\
                 printf '%s\\n' \"$legacy\" > legacy\n\
                 printf '%s\\n' '{\"id\":5,\"reply\":{\"type\":\"hello\",\"version\":1}}'\n\
                 IFS= read -r request\n\
                 printf '%s\\n' \"$request\" > request\n\
                 printf '%s\\n' '{\"id\":6,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"session_closed\",\"message\":\"fixture request matched\"}}}'",
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            assert!(matches!(
                transport.execute(action(), &token).await.unwrap(),
                HelperReply::Error { error } if error.code == ErrorCode::SessionClosed
            ));
            for (file, version) in [
                ("latest", PROTOCOL_VERSION),
                (
                    "accessibility-actions",
                    ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
                ),
                ("previous", ACCESSIBILITY_PROTOCOL_VERSION),
                ("operation-ids", OPERATION_ID_PROTOCOL_VERSION),
                ("legacy", LEGACY_PROTOCOL_VERSION),
            ] {
                let bytes = fs::read(directory.path().join(file)).unwrap();
                let hello = serde_json::from_slice::<HelperRequest>(&bytes).unwrap();
                assert_eq!(hello.command, HelperCommand::Hello { version });
            }
            let bytes = fs::read(directory.path().join("request")).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["id"], 6);
            assert!(request["command"].get("operationId").is_none());
        }

        #[tokio::test]
        async fn version_two_refuses_accessibility_and_preserves_operation_ids() {
            let (directory, path) = helper_script(
                "IFS= read -r newest\n\
                 printf '%s\\n' '{\"id\":1,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' '{\"id\":2,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' '{\"id\":3,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' '{\"id\":4,\"reply\":{\"type\":\"hello\",\"version\":2}}'\n\
                 IFS= read -r request\n\
                 printf '%s\\n' \"$request\" > request\n\
                 printf '%s\\n' '{\"id\":5,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"session_closed\",\"message\":\"fixture request matched\"}}}'",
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
            assert_eq!(request["id"], 5);
            assert_eq!(request["command"]["operationId"], 1);
        }

        #[tokio::test]
        async fn version_three_reads_accessibility_and_refuses_invocation() {
            let (directory, path) = helper_script(
                "IFS= read -r newest\n\
                 printf '%s\\n' '{\"id\":1,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' '{\"id\":2,\"reply\":{\"type\":\"error\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unsupported version\"}}}'\n\
                 IFS= read -r previous\n\
                 printf '%s\\n' '{\"id\":3,\"reply\":{\"type\":\"hello\",\"version\":3}}'\n\
                 IFS= read -r request\n\
                 printf '%s\\n' \"$request\" > request\n\
                 printf '%s\\n' '{\"id\":4,\"reply\":{\"type\":\"result\",\"result\":{\"type\":\"accessibility\",\"snapshotId\":\"scoped\",\"tree\":{\"nodes\":[],\"truncated\":false}}}}'",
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
            let (directory, path) = helper_script(
                r#"IFS= read -r newest
printf '%s\n' '{"id":1,"reply":{"type":"error","error":{"code":"invalid_request","message":"unsupported version"}}}'
IFS= read -r previous
printf '%s\n' '{"id":2,"reply":{"type":"hello","version":4}}'
IFS= read -r request
printf '%s\n' "$request" > request
printf '%s\n' '{"id":3,"reply":{"type":"result","result":{"type":"accessibility_interactive","snapshotId":"scoped","tree":{"nodes":[],"truncated":false},"invokable":[]}}}'"#,
            );
            let token = CancellationToken::new();
            let mut transport = start_fixture(&path, &token).await;
            let open = HelperCommand::OpenNative {
                desktop_session_id: "desktop".into(),
                access: vanora_protocol::computer_use::Access::Observe,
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
                    id: 3,
                    command: HelperCommand::Execute {
                        request: accessibility,
                        operation_id: None
                    },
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
