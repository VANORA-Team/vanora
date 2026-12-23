use std::{collections::HashMap, fs::File, io, time::Duration};

use crate::protocol::browser_use::{ErrorCode, Failure};
use serde_json::{Value, json};
use tokio::{
    fs::File as AsyncFile,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::{Instant, timeout},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// A single command is in flight. Browser events on the same pipe invalidate document scopes.
pub(super) struct Cdp {
    read: BufReader<AsyncFile>,
    write: AsyncFile,
    command_id: u64,
    pending: bool,
    /// What has arrived of the next frame. A command can time out in the middle of one.
    frame: Vec<u8>,
    /// While a page loads, the time by which its commands need a reply.
    pub(super) deadline: Option<Instant>,
    documents: HashMap<String, u64>,
}

impl Cdp {
    pub(super) fn new(read: File, write: File) -> Self {
        Self {
            read: BufReader::new(AsyncFile::from_std(read)),
            write: AsyncFile::from_std(write),
            command_id: 0,
            pending: false,
            frame: Vec::new(),
            deadline: None,
            documents: HashMap::new(),
        }
    }

    /// Whether the pipe can carry another command.
    pub(super) fn is_usable(&self) -> bool {
        !self.pending
    }

    pub(super) fn track(&mut self, session: &str) {
        self.documents.insert(session.to_owned(), 0);
    }

    pub(super) fn generation(&self, session: &str) -> Option<u64> {
        self.documents.get(session).copied()
    }

    pub(super) async fn query(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        rejected: ErrorCode,
    ) -> Result<Value, Failure> {
        self.request(session, method, params, rejected, false).await
    }

    pub(super) async fn action(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        rejected: ErrorCode,
    ) -> Result<Value, Failure> {
        self.request(session, method, params, rejected, true).await
    }

    async fn request(
        &mut self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
        rejected: ErrorCode,
        mutates: bool,
    ) -> Result<Value, Failure> {
        if self.pending {
            return Err(Failure::new(
                ErrorCode::Disconnected,
                "Chromium did not finish the previous debugging command.",
            ));
        }
        let id = self.command_id;
        self.command_id += 1;
        let mut request = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        let mut frame = serde_json::to_vec(&request).map_err(|_| {
            Failure::new(ErrorCode::ProtocolError, "Could not encode a CDP command.")
        })?;
        frame.push(0);
        let failure = |code, message: &str| {
            if mutates {
                Failure::unknown(code, message)
            } else {
                Failure::new(code, message)
            }
        };
        // Cancellation can leave bytes or a late reply on the pipe. Keep it retired unless
        // the matching response was consumed, including when the caller drops this future.
        self.pending = true;
        if !matches!(
            timeout(COMMAND_TIMEOUT, self.send(&frame)).await,
            Ok(Ok(()))
        ) {
            return Err(failure(
                ErrorCode::Disconnected,
                "Chromium debugging pipe closed.",
            ));
        }
        let limit = self.deadline.map_or(COMMAND_TIMEOUT, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        let Ok(response) = timeout(limit, self.receive(id, session)).await else {
            // The command went out completely, and a late reply is recognized by its ID.
            self.pending = false;
            return Err(failure(
                ErrorCode::TimedOut,
                "Chromium did not acknowledge the command.",
            ));
        };
        let response = response.map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData => failure(
                ErrorCode::ProtocolError,
                "Invalid Chromium debugging response.",
            ),
            _ => failure(ErrorCode::Disconnected, "Chromium debugging pipe closed."),
        })?;
        self.pending = false;
        if response.get("error").is_some() {
            let code = if response["error"]["code"].as_i64() == Some(-32601) {
                ErrorCode::UnsupportedAction
            } else if session.is_some_and(|session| self.generation(session).is_none()) {
                ErrorCode::TargetChanged
            } else {
                rejected
            };
            return Err(failure(code, &format!("Chromium rejected {method}.")));
        }
        response.get("result").cloned().ok_or_else(|| {
            failure(
                ErrorCode::ProtocolError,
                "Chromium returned no command result.",
            )
        })
    }

    async fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.write.write_all(frame).await?;
        self.write.flush().await
    }

    async fn receive(&mut self, id: u64, session: Option<&str>) -> io::Result<Value> {
        loop {
            let message = self.read_frame().await?;
            let value: Value = serde_json::from_slice(&message)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if value.get("id").is_some() {
                if value["id"].as_u64().is_some_and(|reply| reply < id) {
                    // An earlier command timed out before this.
                    continue;
                }
                if value["id"].as_u64() != Some(id) || value["sessionId"].as_str() != session {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unexpected CDP response",
                    ));
                }
                return Ok(value);
            }
            self.event(&value);
        }
    }

    async fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let bytes = self.read.fill_buf().await?;
            if bytes.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let end = bytes.iter().position(|byte| *byte == 0);
            let count = end.unwrap_or(bytes.len());
            if self.frame.len() + count > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Oversized CDP frame",
                ));
            }
            self.frame.extend_from_slice(&bytes[..count]);
            self.read.consume(count + usize::from(end.is_some()));
            if end.is_some() {
                return Ok(std::mem::take(&mut self.frame));
            }
        }
    }

    fn event(&mut self, event: &Value) {
        let method = event["method"].as_str();
        if method == Some("Target.detachedFromTarget") {
            if let Some(session) = event["params"]["sessionId"].as_str() {
                self.documents.remove(session);
            }
            return;
        }
        let Some(session) = event["sessionId"].as_str() else {
            return;
        };
        let changed = match method {
            Some("Page.frameNavigated") => event["params"]["frame"].get("parentId").is_none(),
            Some(
                "Page.navigatedWithinDocument" | "DOM.documentUpdated" | "Inspector.targetCrashed",
            ) => true,
            _ => false,
        };
        if changed && let Some(generation) = self.documents.get_mut(session) {
            *generation += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::fd::OwnedFd as Owned;
    #[cfg(windows)]
    use std::os::windows::io::OwnedHandle as Owned;

    use super::*;

    /// A slow page delays the reply to its navigation. The pipe carries further
    /// commands, and the late reply is not taken for the reply to one of them.
    #[tokio::test]
    async fn a_command_that_times_out_leaves_the_pipe_usable() {
        let (read, mut replies) = io::pipe().unwrap();
        let (_commands, write) = io::pipe().unwrap();
        let mut cdp = Cdp::new(
            File::from(Owned::from(read)),
            File::from(Owned::from(write)),
        );
        cdp.deadline = Some(Instant::now());
        let slow = cdp
            .action(
                Some("tab"),
                "Page.navigate",
                json!({}),
                ErrorCode::NavigationFailed,
            )
            .await
            .unwrap_err();
        assert_eq!(slow.code, ErrorCode::TimedOut);
        assert!(cdp.is_usable());
        cdp.deadline = None;
        replies
            .write_all(
                b"{\"id\":0,\"sessionId\":\"tab\",\"result\":{}}\0{\"id\":1,\"result\":{\"product\":\"Test\"}}\0",
            )
            .unwrap();
        let version = cdp
            .query(
                None,
                "Browser.getVersion",
                json!({}),
                ErrorCode::LaunchFailed,
            )
            .await
            .unwrap();
        assert_eq!(version["product"], "Test");
    }
}
