use std::{collections::HashMap, fs::File, io, time::Duration};

use crate::protocol::browser_use::{ErrorCode, Failure};
use serde_json::{Value, json};
use tokio::{
    fs::File as AsyncFile,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// A single command is in flight. Browser events on the same pipe invalidate document scopes.
pub(super) struct Cdp {
    read: BufReader<AsyncFile>,
    write: AsyncFile,
    command_id: u64,
    pending: bool,
    documents: HashMap<String, u64>,
}

impl Cdp {
    pub(super) fn new(read: File, write: File) -> Self {
        Self {
            read: BufReader::new(AsyncFile::from_std(read)),
            write: AsyncFile::from_std(write),
            command_id: 0,
            pending: false,
            documents: HashMap::new(),
        }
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
        let response = timeout(COMMAND_TIMEOUT, self.exchange(id, session, &frame))
            .await
            .map_err(|_| {
                failure(
                    ErrorCode::TimedOut,
                    "Chromium did not acknowledge the command.",
                )
            })?
            .map_err(|error| match error.kind() {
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

    async fn exchange(
        &mut self,
        id: u64,
        session: Option<&str>,
        frame: &[u8],
    ) -> io::Result<Value> {
        self.write.write_all(frame).await?;
        self.write.flush().await?;
        let mut message = Vec::new();
        loop {
            self.read_frame(&mut message).await?;
            let value: Value = serde_json::from_slice(&message)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if value.get("id").is_some() {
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

    async fn read_frame(&mut self, frame: &mut Vec<u8>) -> io::Result<()> {
        frame.clear();
        loop {
            let bytes = self.read.fill_buf().await?;
            if bytes.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let end = bytes.iter().position(|byte| *byte == 0);
            let count = end.unwrap_or(bytes.len());
            if frame.len() + count > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Oversized CDP frame",
                ));
            }
            frame.extend_from_slice(&bytes[..count]);
            self.read.consume(count + usize::from(end.is_some()));
            if end.is_some() {
                return Ok(());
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
