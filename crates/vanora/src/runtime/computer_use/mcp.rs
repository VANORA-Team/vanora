//! Stdio MCP transport for one configured graphical test desktop.

use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use crate::protocol::computer_use::{
    Access, ErrorCode, HelperReply, Reply, Request, SessionState, Source, framing::FramedWriter,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::{DesktopTool, TOOL_NAME, failure, split_reply};
use crate::runtime::{
    CancellationToken,
    computer_use_transport::{CloseReply, PriorityClose},
    model::PiInputContent,
};

const PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
const MAX_PENDING_MESSAGES: usize = 8;
const MAX_PENDING_RESPONSES: usize = 4;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn run(
    desktop: DesktopTool,
    maximum_access: Access,
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut environments = desktop.environments.keys();
    let environment = environments
        .next()
        .filter(|_| environments.next().is_none() && desktop.personal.is_none())
        .cloned()
        .context("MCP requires exactly one configured test desktop.")?;
    let definition = tool_definition(&desktop, maximum_access);
    let calls = Calls::default();
    let disconnected = CancellationToken::new();
    let (sender, receiver) = mpsc::channel(MAX_PENDING_MESSAGES);
    let (responses, pending_responses) = mpsc::channel(MAX_PENDING_RESPONSES);
    let read = async {
        let result = receive(&mut input, &disconnected, &calls, sender, &responses).await;
        disconnected.cancel();
        result
    };
    let serve = async {
        let result = serve(
            desktop,
            &environment,
            maximum_access,
            definition,
            &responses,
            &disconnected,
            receiver,
        )
        .await;
        disconnected.cancel();
        result
    };
    let write = async {
        let result = write_responses(&mut output, &disconnected, pending_responses).await;
        disconnected.cancel();
        result
    };
    let (received, served, written) = tokio::join!(read, serve, write);
    received.and(served).and(written)
}

fn tool_definition(desktop: &DesktopTool, maximum_access: Access) -> Value {
    let mut definition = desktop.definition(false);
    if maximum_access == Access::Observe {
        definition.description = "Observe a configured graphical test desktop. Open the desktop, select a target, then request screenshots or accessibility observations. Close the desktop when finished.".to_owned();
        if let Some(actions) = definition.input_schema["oneOf"].as_array_mut() {
            actions.retain(|action| {
                !matches!(
                    action["properties"]["action"]["const"].as_str(),
                    Some("act" | "invoke")
                )
            });
            if let Some(open) = actions
                .iter_mut()
                .find(|action| action["properties"]["action"]["const"] == "open")
            {
                open["properties"]["access"] = json!({"const":"observe"});
            }
        }
    }
    json!({
        "name": definition.name,
        "description": definition.description,
        "inputSchema": definition.input_schema,
        "annotations": {
            "readOnlyHint": maximum_access == Access::Observe,
            "destructiveHint": maximum_access == Access::Control,
            "idempotentHint": false,
            "openWorldHint": true,
        },
    })
}

#[derive(Default)]
struct Calls(Mutex<Reservations>);

#[derive(Default)]
struct Reservations {
    active: Option<Correlation>,
    close: Option<Correlation>,
    interrupt: Option<(String, oneshot::Sender<CloseReply>)>,
}

struct Correlation {
    id: Value,
    cancellation: CancellationToken,
}

impl Calls {
    fn uses_id(&self, id: &Value) -> bool {
        let pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        [&pending.active, &pending.close]
            .into_iter()
            .flatten()
            .any(|call| &call.id == id)
    }

    fn reserve(&self, id: Value, input_session: Option<&str>) -> Option<PendingCall<'_>> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.active.is_some() || pending.close.is_some() {
            return None;
        }
        let cancellation = CancellationToken::new();
        pending.active = Some(Correlation {
            id,
            cancellation: cancellation.clone(),
        });
        let close = input_session.map(|session| {
            let (sender, receiver) = oneshot::channel();
            pending.interrupt = Some((session.to_owned(), sender));
            PriorityClose {
                receiver,
                started: false,
            }
        });
        Some(PendingCall {
            calls: self,
            cancellation,
            kind: PendingKind::Call(close),
        })
    }

    fn reserve_close(&self, id: Value, session: &str) -> Option<PendingCall<'_>> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.active.is_none() {
            drop(pending);
            return self.reserve(id, None);
        }
        if pending.close.is_some() {
            return None;
        }
        let (_, interrupt) = pending.interrupt.take_if(|(active, _)| active == session)?;
        let (acknowledge, reply) = oneshot::channel();
        // If the input completed first, dispatch close through the ordinary path.
        let _ = interrupt.send(acknowledge);
        let cancellation = CancellationToken::new();
        pending.close = Some(Correlation {
            id,
            cancellation: cancellation.clone(),
        });
        Some(PendingCall {
            calls: self,
            cancellation,
            kind: PendingKind::Close(reply),
        })
    }

    fn cancel(&self, id: &Value) {
        let pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(call) = [&pending.active, &pending.close]
            .into_iter()
            .flatten()
            .find(|call| &call.id == id)
        {
            call.cancellation.cancel();
        }
    }
}

struct PendingCall<'a> {
    calls: &'a Calls,
    cancellation: CancellationToken,
    kind: PendingKind,
}

enum PendingKind {
    Call(Option<PriorityClose>),
    Close(oneshot::Receiver<std::result::Result<HelperReply, ()>>),
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        let mut pending = self.calls.0.lock().unwrap_or_else(PoisonError::into_inner);
        match self.kind {
            PendingKind::Call(_) => {
                pending.interrupt = None;
                pending.active = None;
            }
            PendingKind::Close(_) => pending.close = None,
        }
    }
}

enum Message<'a> {
    Initialized,
    Request {
        id: Value,
        method: String,
        params: Value,
        call: Option<PendingCall<'a>>,
    },
    Error(RpcError),
}

fn is_request_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64()
}

fn decode<'a>(record: &[u8], calls: &'a Calls) -> Option<Message<'a>> {
    let Ok(message) = serde_json::from_slice::<Value>(record) else {
        return Some(Message::Error(RpcError(-32700, "Invalid JSON.")));
    };
    let invalid = Some(Message::Error(RpcError(-32600, "Invalid MCP request.")));
    if message["jsonrpc"] != "2.0" {
        return invalid;
    }
    let Some(method) = message["method"]
        .as_str()
        .filter(|method| !method.is_empty())
    else {
        return invalid;
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    let Some(id) = message.get("id") else {
        if params.is_object() {
            match method {
                "notifications/initialized" => return Some(Message::Initialized),
                "notifications/cancelled" => calls.cancel(&params["requestId"]),
                _ => {}
            }
        }
        return None;
    };
    if !is_request_id(id) {
        return invalid;
    }
    if calls.uses_id(id) {
        return Some(Message::Error(RpcError(
            -32600,
            "Duplicate active MCP request ID.",
        )));
    }
    let call = if method == "tools/call" {
        match (params["name"] == TOOL_NAME)
            .then(|| serde_json::from_value::<Request>(params["arguments"].clone()).ok())
            .flatten()
        {
            Some(Request::Close { desktop_session_id }) => {
                calls.reserve_close(id.clone(), &desktop_session_id)
            }
            Some(request) if request.sends_input() => {
                calls.reserve(id.clone(), request.desktop_session_id())
            }
            _ => calls.reserve(id.clone(), None),
        }
    } else {
        None
    };
    Some(Message::Request {
        id: id.clone(),
        method: method.to_owned(),
        params,
        call,
    })
}

async fn receive<'a>(
    input: &mut (impl AsyncBufRead + Unpin),
    disconnected: &CancellationToken,
    calls: &'a Calls,
    sender: mpsc::Sender<Message<'a>>,
    responses: &mpsc::Sender<Value>,
) -> Result<()> {
    let mut record = Vec::new();
    loop {
        record.clear();
        let mut bounded = (&mut *input).take(MAX_REQUEST_BYTES + 1);
        let bytes = tokio::select! {
            biased;
            () = disconnected.cancelled() => return Ok(()),
            bytes = bounded.read_until(b'\n', &mut record) => bytes.context("read MCP input")?,
        };
        if bytes == 0 {
            return Ok(());
        }
        ensure!(
            record.pop() == Some(b'\n'),
            "Incomplete or oversized MCP message."
        );
        match decode(&record, calls) {
            // MCP pings must complete while a desktop call is in progress.
            Some(Message::Request {
                id, method, params, ..
            }) if method == "ping" => {
                let response = if params.is_object() {
                    json!({"jsonrpc":"2.0","id":id,"result":{}})
                } else {
                    INVALID_PARAMS.response(id)
                };
                enqueue_response(responses, response)?;
            }
            Some(message) => {
                if sender.try_send(message).is_err() {
                    bail!("MCP request queue is full.");
                }
            }
            None => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Uninitialized,
    AwaitingInitialized,
    Ready,
}

#[derive(Clone, Copy, Debug)]
struct RpcError(i32, &'static str);

impl RpcError {
    fn response(self, id: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "error":{"code":self.0,"message":self.1}})
    }
}

const INVALID_PARAMS: RpcError = RpcError(-32602, "Invalid MCP request parameters.");
const INTERNAL_ERROR: RpcError = RpcError(-32603, "Could not encode the desktop result.");

fn initialize(phase: &mut Phase, params: &Value) -> std::result::Result<Value, RpcError> {
    if *phase != Phase::Uninitialized {
        return Err(RpcError(
            -32600,
            "The MCP connection is already initialized.",
        ));
    }
    if !params["protocolVersion"].is_string()
        || !params["capabilities"].is_object()
        || !params["clientInfo"]["name"].is_string()
        || !params["clientInfo"]["version"].is_string()
    {
        return Err(INVALID_PARAMS);
    }
    *phase = Phase::AwaitingInitialized;
    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {"tools":{"listChanged":false}},
        "serverInfo": {"name":"vanora-computer-use","version":env!("CARGO_PKG_VERSION")},
    }))
}

async fn serve(
    mut desktop: DesktopTool,
    environment: &str,
    maximum_access: Access,
    definition: Value,
    responses: &mpsc::Sender<Value>,
    disconnected: &CancellationToken,
    mut receiver: mpsc::Receiver<Message<'_>>,
) -> Result<()> {
    let mut phase = Phase::Uninitialized;
    loop {
        let message = tokio::select! {
            biased;
            () = disconnected.cancelled() => return Ok(()),
            message = receiver.recv() => message,
        };
        let (id, method, params, mut call) = match message {
            None => return Ok(()),
            Some(Message::Initialized) => {
                if phase == Phase::AwaitingInitialized {
                    phase = Phase::Ready;
                }
                continue;
            }
            Some(Message::Error(error)) => {
                enqueue_response(responses, error.response(Value::Null))?;
                continue;
            }
            Some(Message::Request {
                id,
                method,
                params,
                call,
            }) => (id, method, params, call),
        };
        let result = if !params.is_object() {
            Err(INVALID_PARAMS)
        } else {
            match method.as_str() {
                "initialize" => initialize(&mut phase, &params),
                _ if phase != Phase::Ready => {
                    Err(RpcError(-32002, "The MCP connection is not initialized."))
                }
                "tools/list" if params.get("cursor").is_none() => Ok(json!({"tools":[definition]})),
                "tools/list" => Err(INVALID_PARAMS),
                "tools/call" => {
                    let Some(call) = call.as_mut() else {
                        enqueue_response(
                            responses,
                            RpcError(-32000, "A desktop call is already in progress.").response(id),
                        )?;
                        continue;
                    };
                    if call.cancellation.is_cancelled() {
                        continue;
                    }
                    let result = dispatch_call(
                        &mut desktop,
                        environment,
                        maximum_access,
                        &params,
                        call,
                        disconnected,
                    )
                    .await;
                    if call.cancellation.is_cancelled() || disconnected.is_cancelled() {
                        continue;
                    }
                    result
                }
                _ => Err(RpcError(-32601, "Unknown MCP method.")),
            }
        };
        // The client can send the next call as soon as it reads the response.
        drop(call);
        let response = match result {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(error) => error.response(id),
        };
        enqueue_response(responses, response)?;
    }
}

async fn dispatch_call(
    desktop: &mut DesktopTool,
    environment: &str,
    maximum_access: Access,
    params: &Value,
    call: &mut PendingCall<'_>,
    disconnected: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    let close = match &mut call.kind {
        PendingKind::Call(close) => close.as_mut(),
        PendingKind::Close(reply) => match reply.await {
            Ok(Ok(reply)) => return confirmed_close(desktop, &params["arguments"], reply),
            Ok(Err(())) => return tool_result(unconfirmed_close(), false),
            Err(_) => None,
        },
    };
    execute(
        desktop,
        environment,
        maximum_access,
        params,
        &call.cancellation,
        disconnected,
        close,
    )
    .await
}

fn confirmed_close(
    desktop: &mut DesktopTool,
    arguments: &Value,
    reply: HelperReply,
) -> std::result::Result<Value, RpcError> {
    let reply = match reply {
        HelperReply::Result {
            result: Reply::Session { session, .. },
        } if session.state == SessionState::Closed
            && arguments["desktopSessionId"] == session.desktop_session_id =>
        {
            let reply = Reply::Session {
                session,
                frame: None,
            };
            desktop.closed = Some(reply.clone());
            reply
        }
        HelperReply::Result {
            result: reply @ Reply::Error { .. },
        } => reply,
        HelperReply::Error { error } => Reply::Error { error },
        _ => unconfirmed_close(),
    };
    tool_result(reply, false)
}

fn unconfirmed_close() -> Reply {
    failure(
        ErrorCode::BackendUnavailable,
        "The desktop helper did not confirm input release.",
    )
}

fn authorized(request: &Request, environment: &str, maximum_access: Access) -> bool {
    match request {
        Request::Open {
            source: Source::TestDesktop { environment_id },
            access,
            ..
        } => {
            environment_id == environment
                && (*access == Access::Observe || maximum_access == Access::Control)
        }
        Request::Open { .. } => false,
        request => maximum_access == Access::Control || !request.sends_input(),
    }
}

async fn execute(
    desktop: &mut DesktopTool,
    environment: &str,
    maximum_access: Access,
    params: &Value,
    cancellation: &CancellationToken,
    disconnected: &CancellationToken,
    close: Option<&mut PriorityClose>,
) -> std::result::Result<Value, RpcError> {
    if params["name"] != TOOL_NAME {
        return Err(RpcError(-32602, "Unknown MCP tool."));
    }
    let arguments = &params["arguments"];
    let request =
        serde_json::from_value::<Request>(arguments.clone()).map_err(|_| INVALID_PARAMS)?;
    if !authorized(&request, environment, maximum_access) {
        return tool_result(
            failure(
                ErrorCode::PermissionDenied,
                "The requested source or access is outside this MCP connection's desktop grant.",
            ),
            false,
        );
    }
    // The transport uses cancellation to close an interrupted desktop grant.
    // Allow that cleanup to run before discarding the connection's last owner.
    let operation = desktop.execute_interruptible(arguments, cancellation, None, None, close);
    tokio::pin!(operation);
    let reply = tokio::select! {
        biased;
        () = disconnected.cancelled() => {
            cancellation.cancel();
            operation.await
        }
        reply = &mut operation => reply,
    };
    if cancellation.is_cancelled() {
        return Ok(Value::Null);
    }
    tool_result(reply, matches!(request, Request::Status { .. }))
}

fn tool_result(reply: Reply, status: bool) -> std::result::Result<Value, RpcError> {
    let (metadata, observation, is_error) =
        split_reply(reply, status).map_err(|_| INTERNAL_ERROR)?;
    let mut content = vec![json!({"type":"text","text":metadata.to_string()})];
    if let Some(observation) = observation {
        content.push(match observation {
            PiInputContent::Text(text) => json!({"type":"text","text":text.text}),
            PiInputContent::Image(image) => {
                json!({"type":"image","mimeType":image.mime_type,"data":image.data})
            }
        });
    }
    Ok(json!({"content":content,"structuredContent":metadata,"isError":is_error}))
}

fn enqueue_response(sender: &mpsc::Sender<Value>, response: Value) -> Result<()> {
    match sender.try_send(response) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => bail!("MCP response queue is full."),
    }
}

async fn write_responses(
    output: &mut (impl AsyncWrite + Unpin),
    disconnected: &CancellationToken,
    mut responses: mpsc::Receiver<Value>,
) -> Result<()> {
    loop {
        let response = tokio::select! {
            biased;
            () = disconnected.cancelled() => return Ok(()),
            response = responses.recv() => response,
        };
        let Some(response) = response else {
            return Ok(());
        };
        send(output, disconnected, response).await?;
    }
}

async fn send(
    output: &mut (impl AsyncWrite + Unpin),
    disconnected: &CancellationToken,
    response: Value,
) -> Result<()> {
    if disconnected.is_cancelled() {
        return Ok(());
    }
    let mut record = Vec::new();
    if FramedWriter::new(&mut record).write(&response).is_err() {
        record.clear();
        FramedWriter::new(&mut record)
            .write(&INTERNAL_ERROR.response(response["id"].clone()))
            .context("encode MCP protocol error")?;
    }
    tokio::select! {
        biased;
        () = disconnected.cancelled() => Ok(()),
        result = timeout(WRITE_TIMEOUT, async {
            output.write_all(&record).await?;
            output.flush().await
        }) => result.context("MCP output timed out")?.context("write MCP output"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::computer_use::{
        ActResult, ActionOutcome, Capabilities, Delivery, Failure, Frame, HelperCommand,
        HelperRequest, HelperResponse, LEGACY_PROTOCOL_VERSION, Observation, Scope, SessionInfo,
    };
    use crate::runtime::{ComputerUseControl, computer_use_transport::Transport};
    use tokio::io::{AsyncReadExt, BufReader, BufStream, duplex, split};

    fn desktop() -> DesktopTool {
        DesktopTool {
            environments: [(
                "fixture".to_owned(),
                super::super::Environment {
                    helper: Some("unused".into()),
                    args: None,
                    windows_pipe: None,
                    workspace: "unused".into(),
                    control: true,
                    clipboard_write: false,
                    launch: None,
                },
            )]
            .into(),
            personal: None,
            control: ComputerUseControl::default(),
            active: None,
            closed: None,
            owner_holds: None,
        }
    }

    fn initialize_request() -> Value {
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
        }})
    }

    async fn write_request(output: &mut (impl AsyncWrite + Unpin), request: Value) -> Result<()> {
        output.write_all(format!("{request}\n").as_bytes()).await?;
        output.flush().await?;
        Ok(())
    }

    async fn read_response(input: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
        let mut response = String::new();
        input.read_line(&mut response).await?;
        Ok(serde_json::from_str(&response)?)
    }

    #[tokio::test]
    async fn discovery_and_tool_calls_enforce_observe_only_test_desktop() -> Result<()> {
        let (server, client) = duplex(4096);
        let (input, output) = split(server);
        let client = async {
            let mut stream = BufStream::new(client);
            write_request(&mut stream, initialize_request()).await?;
            let initialized = read_response(&mut stream).await?;
            assert_eq!(initialized["id"], "init");
            assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
            let mut list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
            write_request(&mut stream, list.clone()).await?;
            assert_eq!(read_response(&mut stream).await?["error"]["code"], -32002);
            write_request(
                &mut stream,
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            )
            .await?;
            list["id"] = json!(2);
            write_request(&mut stream, list).await?;
            let tools = read_response(&mut stream).await?;
            let actions = tools["result"]["tools"][0]["inputSchema"]["oneOf"]
                .as_array()
                .context("tool action schema")?;
            assert!(actions.iter().all(|action| !matches!(
                action["properties"]["action"]["const"].as_str(),
                Some("act" | "invoke" | "export")
            )));
            assert_eq!(actions[0]["properties"]["access"]["const"], "observe");
            assert_eq!(
                actions[0]["properties"]["source"]["oneOf"][0]["properties"]["environmentId"]["enum"],
                json!(["fixture"])
            );

            for (index, arguments) in [
                json!({"action":"open","source":{"kind":"user_selected"},"access":"observe","purpose":"fixture"}),
                json!({"action":"open","source":{"kind":"test_desktop","environmentId":"fixture"},"access":"control","purpose":"fixture"}),
                json!({"action":"invoke","desktopSessionId":"session","snapshotId":"snapshot","elementId":"element"}),
            ].into_iter().enumerate() {
                write_request(&mut stream, json!({"jsonrpc":"2.0","id":index + 3,"method":"tools/call","params":{"name":TOOL_NAME,"arguments":arguments}})).await?;
                let denied = read_response(&mut stream).await?;
                assert_eq!(denied["result"]["isError"], true);
                assert_eq!(denied["result"]["structuredContent"]["error"]["code"], "permission_denied");
            }
            write_request(&mut stream, json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"foreign","arguments":{}}})).await?;
            assert_eq!(read_response(&mut stream).await?["error"]["code"], -32602);
            write_request(&mut stream, json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":TOOL_NAME,"arguments":{"action":"export","desktopSessionId":"session","frameId":"frame","path":"screenshot.png"}}})).await?;
            assert_eq!(read_response(&mut stream).await?["error"]["code"], -32602);
            stream.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(
                run(desktop(), Access::Observe, BufReader::new(input), output),
                client
            )
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn timed_desktop_actions_are_rejected_before_dispatch() {
        let reply = desktop()
            .execute(
                &json!({
                    "action":"act", "desktopSessionId":"session", "frameId":"frame",
                    "actions":[{"type":"click","x":0,"y":0},{"type":"wait","durationMs":1}]
                }),
                &CancellationToken::new(),
                None,
                None,
            )
            .await;
        assert!(matches!(reply, Reply::Error { error } if error.code == ErrorCode::InvalidRequest));
    }

    #[tokio::test]
    async fn eof_ends_the_connection_during_a_blocked_write() -> Result<()> {
        let (server, client) = duplex(64);
        let (input, output) = split(server);
        let (mut read, mut write) = split(client);
        let client = async {
            write_request(&mut write, initialize_request()).await?;
            // Larger than the pipe. Leave the rest unread when closing the request stream.
            assert_eq!(read.read_u8().await?, b'{');
            write.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(
                run(desktop(), Access::Observe, BufReader::new(input), output),
                client
            )
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn ping_bypasses_a_reserved_desktop_call() -> Result<()> {
        let calls = Calls::default();
        // The reservation guard and queue receiver must live until the connection ends, so the
        // ping is handled while a desktop call is still pending.
        let _call = calls.reserve(json!(1), None).unwrap();
        let disconnected = CancellationToken::new();
        let (server, mut client) = duplex(128);
        let mut input = BufReader::new(server);
        let (sender, _queued) = mpsc::channel(1);
        let (responses, mut pending) = mpsc::channel(1);
        let client = async {
            write_request(&mut client, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await?;
            let response = pending.recv().await.context("ping response")?;
            assert_eq!(response, json!({"jsonrpc":"2.0","id":2,"result":{}}));
            client.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(
                receive(&mut input, &disconnected, &calls, sender, &responses),
                client
            )
        })
        .await??;
        Ok(())
    }

    #[test]
    fn cancellation_matches_only_the_reserved_request() {
        let calls = Calls::default();
        let call = calls.reserve(json!("pending"), None).unwrap();
        decode(
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            &calls,
        );
        assert!(!call.cancellation.is_cancelled());
        decode(br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"pending"}}"#, &calls);
        assert!(call.cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn concurrent_close_confirms_release_without_returning_the_old_frame() -> Result<()> {
        for confirmed in [true, false] {
            timeout(Duration::from_secs(2), exercise_concurrent_close(confirmed)).await??;
        }
        Ok(())
    }

    async fn exercise_concurrent_close(confirmed: bool) -> Result<()> {
        let mut desktop = desktop();
        let lease = desktop.control.begin().context("create desktop lease")?;
        let mut session = SessionInfo {
            desktop_session_id: lease.id.clone(),
            state: SessionState::Active,
            access: Access::Control,
            scope: Scope::TestDesktop,
            target: None,
            capabilities: Capabilities::default(),
        };
        lease.publish(&Reply::Session {
            session: session.clone(),
            frame: None,
        });
        let session_id = session.desktop_session_id.clone();
        let (runtime, helper) = duplex(4096);
        let (started, pending) = oneshot::channel();
        let helper = tokio::spawn(async move {
            let mut helper = BufStream::new(helper);
            loop {
                let hello: HelperRequest =
                    serde_json::from_value(read_response(&mut helper).await?)?;
                let HelperCommand::Hello { version } = hello.command else {
                    bail!("expected helper handshake");
                };
                let reply = if version == LEGACY_PROTOCOL_VERSION {
                    HelperReply::Hello { version }
                } else {
                    HelperReply::Error {
                        error: Failure::new(
                            ErrorCode::InvalidRequest,
                            "Fixture accepts version 1.",
                        ),
                    }
                };
                write_request(
                    &mut helper,
                    serde_json::to_value(HelperResponse {
                        id: hello.id,
                        reply,
                    })?,
                )
                .await?;
                if version == LEGACY_PROTOCOL_VERSION {
                    break;
                }
            }
            let input: HelperRequest = serde_json::from_value(read_response(&mut helper).await?)?;
            assert!(matches!(
                input.command,
                HelperCommand::Execute {
                    request: Request::Act { .. },
                    operation_id: None
                }
            ));
            started.send(()).expect("MCP client is waiting");
            let close: HelperRequest = serde_json::from_value(read_response(&mut helper).await?)?;
            assert_eq!(
                close.command,
                HelperCommand::Cancel {
                    desktop_session_id: session.desktop_session_id.clone()
                }
            );
            assert!(close.id > input.id);
            // An action may already have completed when the helper receives the close.
            let reply = HelperReply::Result {
                result: Reply::Act {
                    result: ActResult {
                        outcome: ActionOutcome::Completed,
                        completed_actions: 1,
                        delivery: Delivery::Sent,
                        observation: Observation::Fresh,
                        frame: Some(Frame {
                            frame_id: "discard-this".to_owned(),
                            width: 1,
                            height: 1,
                            mime_type: "image/png".to_owned(),
                            data: "ZXhhbXBsZQ==".to_owned(),
                        }),
                        failed_action_index: None,
                        error: None,
                    },
                },
            };
            write_request(
                &mut helper,
                serde_json::to_value(HelperResponse {
                    id: input.id,
                    reply,
                })?,
            )
            .await?;
            let reply = if confirmed {
                session.state = SessionState::Closed;
                HelperReply::Result {
                    result: Reply::Session {
                        session,
                        frame: None,
                    },
                }
            } else {
                HelperReply::Error {
                    error: Failure::new(
                        ErrorCode::BackendUnavailable,
                        "Fixture cannot release input.",
                    ),
                }
            };
            write_request(
                &mut helper,
                serde_json::to_value(HelperResponse {
                    id: close.id,
                    reply,
                })?,
            )
            .await?;
            assert!(helper.fill_buf().await?.is_empty());
            Ok::<(), anyhow::Error>(())
        });
        let transport = Transport::from_test_stream(runtime, &lease.cancellation).await?;
        desktop.active = Some(super::super::ActiveDesktop::new(
            transport,
            lease,
            None,
            false,
            desktop.control.clone(),
        ));
        let (server, client) = duplex(4096);
        let (input, output) = split(server);
        let client = async {
            let mut stream = BufStream::new(client);
            write_request(&mut stream, initialize_request()).await?;
            assert_eq!(read_response(&mut stream).await?["id"], "init");
            write_request(
                &mut stream,
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            )
            .await?;
            let call = |id, arguments| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":TOOL_NAME,"arguments":arguments}});
            write_request(
                &mut stream,
                call(
                    2,
                    json!({
                        "action":"act","desktopSessionId":session_id,"frameId":"frame",
                        "actions":[{"type":"click","x":0,"y":0}]
                    }),
                ),
            )
            .await?;
            pending.await?;
            write_request(
                &mut stream,
                call(3, json!({"action":"close","desktopSessionId":"other"})),
            )
            .await?;
            let close = json!({"action":"close","desktopSessionId":session_id});
            write_request(&mut stream, call(4, close.clone())).await?;
            let input = read_response(&mut stream).await?;
            assert_eq!(input["id"], 2);
            assert_eq!(
                input["result"]["structuredContent"]["result"]["delivery"],
                "sent"
            );
            assert_eq!(
                input["result"]["structuredContent"]["result"]["observation"],
                "skipped"
            );
            assert_eq!(input["result"]["content"].as_array().unwrap().len(), 1);
            let stale = read_response(&mut stream).await?;
            assert_eq!(stale["id"], 3);
            assert_eq!(stale["error"]["code"], -32000);
            let closed = read_response(&mut stream).await?;
            assert_eq!(closed["id"], 4);
            if confirmed {
                assert_eq!(
                    closed["result"]["structuredContent"]["session"]["state"],
                    "closed"
                );
                write_request(&mut stream, call(5, close)).await?;
                let repeated = read_response(&mut stream).await?;
                assert_eq!(repeated["id"], 5);
                assert_eq!(repeated["result"], closed["result"]);
            } else {
                assert_eq!(
                    closed["result"]["structuredContent"]["error"]["code"],
                    "backend_unavailable"
                );
            }
            stream.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };
        tokio::try_join!(
            run(desktop, Access::Control, BufReader::new(input), output),
            client
        )?;
        helper.await??;
        Ok(())
    }

    #[test]
    fn screenshot_uses_a_standard_mcp_image_block() {
        let report = tool_result(
            Reply::Observation {
                frame: Frame {
                    frame_id: "fixture-frame".into(),
                    width: 1,
                    height: 1,
                    mime_type: "image/png".into(),
                    data: "ZXhhbXBsZQ==".into(),
                },
            },
            false,
        )
        .expect("encode observation");
        assert_eq!(
            report["content"][1],
            json!({"type":"image","mimeType":"image/png","data":"ZXhhbXBsZQ=="})
        );
        assert!(report["structuredContent"]["frame"].get("data").is_none());
        assert_eq!(
            report["structuredContent"]["frame"]["frameId"],
            "fixture-frame"
        );
        assert_eq!(report["isError"], false);
    }

    #[tokio::test]
    async fn status_reports_the_runtime_execution_host() -> Result<()> {
        let mut desktop = desktop();
        let session = SessionInfo {
            desktop_session_id: "fixture-session".to_owned(),
            state: SessionState::Closed,
            access: Access::Observe,
            scope: Scope::TestDesktop,
            target: None,
            capabilities: Capabilities::default(),
        };
        desktop.closed = Some(Reply::Session {
            session: session.clone(),
            frame: None,
        });
        let cancellation = CancellationToken::new();
        for (action, id, reports_host) in [
            ("status", "fixture-session", true),
            ("close", "fixture-session", false),
            ("status", "unrelated-session", false),
        ] {
            let report = execute(
                &mut desktop,
                "fixture",
                Access::Observe,
                &json!({"name": TOOL_NAME, "arguments": {"action": action, "desktopSessionId": id}}),
                &cancellation,
                &cancellation,
                None,
            )
            .await
            .expect("call desktop MCP tool");
            let metadata = &report["structuredContent"];
            if reports_host {
                assert_eq!(
                    metadata["executionHost"],
                    gethostname::gethostname().to_string_lossy().as_ref()
                );
                assert_eq!(
                    serde_json::from_value::<SessionInfo>(metadata["session"].clone())?,
                    session
                );
                let text: Value = serde_json::from_str(
                    report["content"][0]["text"]
                        .as_str()
                        .context("missing text metadata")?,
                )?;
                assert_eq!(text, *metadata);
            } else {
                assert!(metadata.get("executionHost").is_none());
            }
        }
        Ok(())
    }
}
