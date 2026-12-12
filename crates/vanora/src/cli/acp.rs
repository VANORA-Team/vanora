//! Agent Client Protocol over the editor-owned stdio connection.

use std::{collections::HashMap, path::PathBuf, process::ExitCode, sync::Arc};

use crate::runtime::SessionId;
use agent_client_protocol::{Agent, Client, Error, Stdio, UntypedMessage, v1};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinSet};

use crate::cli::{Args, load_workspace_settings, user_config_dir};

mod auth;
mod events;
mod live;
mod sessions;

use live::LiveSession;
use sessions::SessionFactory;

const MAX_PENDING_OPERATIONS: usize = 128;

type Connection = v1::ConnectionTo<Client>;
type Responder = v1::Responder<Value>;
type RpcResult<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub(super) struct ProviderSignInRequired;

impl std::fmt::Display for ProviderSignInRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sign in to Vanora to start a session")
    }
}

impl std::error::Error for ProviderSignInRequired {}

pub(super) async fn run(args: Args) -> Result<ExitCode> {
    ensure!(
        args.runtime.session.is_none()
            && !args.continue_recent
            && args.name.is_none()
            && args.images.is_empty()
            && args.prompt.is_empty()
            && !args.print,
        "ACP clients send session and prompt requests over stdin"
    );
    if args.acp_login {
        auth::login(args.runtime.provider.as_deref()).await?;
        return Ok(ExitCode::SUCCESS);
    }
    let user_dir = user_config_dir()?;
    let (settings, _) = load_workspace_settings(&args.runtime.tool_dir(), &user_dir)?;
    let factory = Arc::new(SessionFactory::new(args.runtime, settings.session_store()?));
    let (sender, receiver) = mpsc::channel(MAX_PENDING_OPERATIONS);
    let notifications = sender.clone();
    Agent
        .v1()
        .name("vanora")
        .on_receive_request(
            async move |request: UntypedMessage, responder, _connection| match sender.try_reserve()
            {
                Ok(permit) => {
                    permit.send(Incoming::Request(request, Box::new(responder)));
                    Ok(())
                }
                Err(_) => {
                    responder.respond_with_error(Error::new(-32001, "ACP connection is busy"))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: UntypedMessage, _connection| {
                // Cancel is a notification. Queue it behind the prompt it refers to,
                // even when the connection is rejecting new requests under load.
                let _ = notifications
                    .send(Incoming::Notification(notification))
                    .await;
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(Stdio::new(), async move |connection| {
            serve(connection, receiver, factory).await;
            Ok(())
        })
        .await
        .context("serve Agent Client Protocol")?;
    Ok(ExitCode::SUCCESS)
}

enum Incoming {
    Request(UntypedMessage, Box<Responder>),
    Notification(UntypedMessage),
}

#[derive(Clone, Copy)]
struct ClientFeatures {
    events: events::ClientFeatures,
    read_text_file: bool,
    sandbox_review: bool,
}

struct Opened {
    id: SessionId,
    session: Arc<LiveSession>,
    config: Value,
    history: Vec<Value>,
    commands: Value,
}

enum Finished {
    Other,
    Open {
        previous_id: Option<SessionId>,
        response: Box<(Responder, RpcResult<Opened>)>,
    },
    Close(SessionId, Box<Responder>),
}

async fn serve(
    connection: Connection,
    mut receiver: mpsc::Receiver<Incoming>,
    factory: Arc<SessionFactory>,
) {
    let mut client = None;
    let mut active = HashMap::<SessionId, Arc<LiveSession>>::new();
    let mut opening = std::collections::HashSet::new();
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(finished) = jobs.join_next(), if !jobs.is_empty() => {
                match finished {
                    Ok(Finished::Open { previous_id, response }) => {
                        if let Some(id) = previous_id { opening.remove(&id); }
                        let (responder, result) = *response;
                        match result {
                            Ok(opened) => finish_open(&connection, &mut active, &mut jobs, responder, previous_id, opened),
                            Err(error) => respond(responder, Err(error)),
                        }
                    }
                    Ok(Finished::Close(id, responder)) => {
                        active.remove(&id);
                        respond(*responder, Ok(json!({})));
                    }
                    Ok(Finished::Other) => {}
                    Err(error) if error.is_panic() => {
                        eprintln!("vanora: ACP operation panicked: {error}");
                        break;
                    }
                    Err(_) => {}
                }
            }
            incoming = receiver.recv() => {
                let Some(incoming) = incoming else { break };
                let (message, responder) = match incoming {
                    Incoming::Request(message, responder) => (message, *responder),
                    Incoming::Notification(notification) => {
                        if notification.method() == "session/cancel"
                            && let Ok(params) = decode::<SessionParams>(notification.params().clone())
                            && let Ok(id) = params.session_id.parse()
                            && let Some(session) = active.get(&id)
                        {
                            session.cancel_prompt();
                        }
                        continue;
                    }
                };
                if message.method() == "initialize" {
                    let result = initialize(&mut client, message.params);
                    respond(responder, result);
                    continue;
                }
                let Some(client) = client else {
                    respond(responder, Err(Error::new(-32600, "initialize the ACP connection first")));
                    continue;
                };
                if jobs.len() >= MAX_PENDING_OPERATIONS {
                    respond(responder, Err(Error::new(-32001, "ACP connection is busy")));
                    continue;
                }
                dispatch(&connection, &factory, client, &active, &mut opening, &mut jobs, message, responder);
            }
            _ = connection.incoming_closed() => break,
        }
    }
    for session in active.values() {
        session.begin_close();
    }
    while let Some(finished) = jobs.join_next().await {
        if let Ok(Finished::Open { response, .. }) = finished
            && let (_, Ok(opened)) = *response
        {
            opened.session.close().await;
        }
    }
    let mut closing = JoinSet::new();
    for session in active.into_values() {
        closing.spawn(async move { session.close().await });
    }
    while closing.join_next().await.is_some() {}
}

fn initialize(client: &mut Option<ClientFeatures>, params: Value) -> RpcResult<Value> {
    if client.is_some() {
        return Err(Error::new(-32600, "ACP connection is already initialized"));
    }
    let request: v1::schema::InitializeRequest = decode(params.clone())?;
    let offered = &params["clientCapabilities"];
    let features = ClientFeatures {
        read_text_file: request.client_capabilities.fs.read_text_file,
        // An ACP client can select any allow_once option without showing its resource details.
        sandbox_review: offered["_meta"]["com.vanora/additionalSandboxPermissions"] == true,
        events: events::ClientFeatures {
            notices: capability(offered, "/session/notices"),
            compaction: capability(offered, "/session/compaction"),
            elicitation_form: capability(offered, "/elicitation/form"),
        },
    };
    let auth_methods = if capability(offered, "/auth/terminal") {
        json!([{
            "id": "vanora-terminal-login",
            "name": "Sign in to Vanora",
            "type": "terminal",
            "args": ["--acp-login"]
        }])
    } else {
        json!([])
    };
    *client = Some(features);
    Ok(json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "vanora", "title": "Vanora", "version": env!("CARGO_PKG_VERSION")},
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "embeddedContext": true},
            "mcpCapabilities": {"http": true},
            "sessionCapabilities": {
                "list": {}, "resume": {}, "close": {}, "delete": {}, "additionalDirectories": {}
            }
        },
        "authMethods": auth_methods
    }))
}

fn capability(capabilities: &Value, path: &str) -> bool {
    capabilities
        .pointer(path)
        .is_some_and(|value| value.is_object() || value.as_bool() == Some(true))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupParams {
    session_id: Option<String>,
    cwd: PathBuf,
    #[serde(default)]
    additional_directories: Vec<PathBuf>,
    mcp_servers: Vec<sessions::ForwardedMcpServer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionParams {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptParams {
    session_id: String,
    prompt: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigParams {
    session_id: String,
    config_id: String,
    value: Value,
}

#[derive(Deserialize)]
struct ListParams {
    cwd: Option<PathBuf>,
    cursor: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    connection: &Connection,
    factory: &Arc<SessionFactory>,
    client: ClientFeatures,
    active: &HashMap<SessionId, Arc<LiveSession>>,
    opening: &mut std::collections::HashSet<SessionId>,
    jobs: &mut JoinSet<Finished>,
    message: UntypedMessage,
    responder: Responder,
) {
    let (method, params) = message.into_parts();
    macro_rules! reject {
        ($error:expr) => {{
            respond(responder, Err($error));
            return;
        }};
    }
    macro_rules! check {
        ($result:expr) => {
            match $result {
                Ok(value) => value,
                Err(error) => reject!(error),
            }
        };
    }
    match method.as_str() {
        "session/new" | "session/load" | "session/resume" => {
            if params
                .get("systemPrompt")
                .is_some_and(|value| !value.is_null())
            {
                reject!(Error::new(
                    -32602,
                    "client system prompts are not supported"
                ));
            }
            let params: SetupParams = check!(decode(params));
            if (method == "session/new") == params.session_id.is_some() {
                reject!(Error::invalid_params());
            }
            let id = check!(params.session_id.as_deref().map(parse_id).transpose());
            if let Some(id) = id
                && let Some(session) = active.get(&id)
            {
                check!(session.begin_config());
                let session = Arc::clone(session);
                jobs.spawn(async move {
                    session
                        .reattach(params, method == "session/load", responder)
                        .await;
                    Finished::Other
                });
                return;
            }
            if let Some(id) = id
                && !opening.insert(id)
            {
                reject!(Error::new(-32001, "session setup is already in progress"));
            }
            let factory = Arc::clone(factory);
            let connection = connection.clone();
            jobs.spawn(async move {
                let result = open(
                    &factory,
                    &connection,
                    client,
                    params,
                    id,
                    method == "session/load",
                )
                .await;
                Finished::Open {
                    previous_id: id,
                    response: Box::new((responder, result)),
                }
            });
        }
        "session/list" => {
            let params: ListParams =
                check!(decode(if params.is_null() { json!({}) } else { params }));
            let factory = Arc::clone(factory);
            jobs.spawn(async move {
                let result = tokio::task::spawn_blocking(move || list(&factory, params)).await;
                respond(
                    responder,
                    result.map_err(|err| internal(err.into())).flatten(),
                );
                Finished::Other
            });
        }
        "session/prompt" => {
            let params: PromptParams = check!(decode(params));
            let session = Arc::clone(check!(find_session(active, &params.session_id)));
            let input = check!(events::parse_prompt(params.prompt).map_err(invalid));
            let token = check!(session.begin_prompt());
            jobs.spawn(async move {
                session.prompt(input, token, responder).await;
                Finished::Other
            });
        }
        "session/set_config_option" => {
            let params: ConfigParams = check!(decode(params));
            let session = Arc::clone(check!(find_session(active, &params.session_id)));
            check!(session.begin_config());
            jobs.spawn(async move {
                let result = session.configure(&params.config_id, params.value).await;
                respond(responder, result);
                Finished::Other
            });
        }
        "session/close" => {
            let params: SessionParams = check!(decode(params));
            let Some((id, session)) = params
                .session_id
                .parse()
                .ok()
                .and_then(|id| active.get(&id).map(|session| (id, Arc::clone(session))))
            else {
                respond(responder, Ok(json!({})));
                return;
            };
            if !session.begin_close() {
                reject!(Error::new(-32001, "session is closing"));
            }
            jobs.spawn(async move {
                session.close().await;
                Finished::Close(id, Box::new(responder))
            });
        }
        "session/delete" => {
            let params: SessionParams = check!(decode(params));
            let Ok(id) = params.session_id.parse() else {
                respond(responder, Ok(json!({})));
                return;
            };
            if active.contains_key(&id) || opening.contains(&id) {
                reject!(Error::new(-32001, "close the session before deleting it"));
            }
            let factory = Arc::clone(factory);
            jobs.spawn(async move {
                let result = tokio::task::spawn_blocking(move || factory.delete(id)).await;
                let result = result
                    .map_err(|err| internal(err.into()))
                    .and_then(|result| result.map_err(open_error));
                respond(responder, result.map(|()| json!({})));
                Finished::Other
            });
        }
        _ => respond(responder, Err(Error::method_not_found())),
    }
}

async fn open(
    factory: &SessionFactory,
    connection: &Connection,
    client: ClientFeatures,
    params: SetupParams,
    previous_id: Option<SessionId>,
    replay: bool,
) -> RpcResult<Opened> {
    let (interaction, receiver) = crate::runtime::InteractionClient::channel();
    let mcp_servers = params.mcp_servers.clone();
    let sessions::OpenedSession {
        agent,
        cwd,
        additional_directories,
    } = factory
        .open(
            params.cwd,
            params.additional_directories,
            params.mcp_servers,
            previous_id,
            interaction.with_sandbox_review(client.sandbox_review),
        )
        .await
        .map_err(open_error)?;
    let mut setup = live::WorkspaceSetup {
        cwd,
        additional_directories,
        mcp_servers,
    };
    let id = agent.session_id().unwrap_or_default();
    if let Some(reader) = agent.session_read_handle() {
        setup.cwd = reader.working_directory().to_path_buf();
    }
    let config = encode(sessions::config(&agent).await.map_err(internal)?)?;
    let history = if replay {
        events::replay(
            &factory.snapshot(id).map_err(open_error)?,
            &setup.cwd,
            client.events,
        )
        .map_err(internal)?
    } else {
        Vec::new()
    };
    let commands = agent.queue_handle().prompt_command_metadata(false);
    let session = LiveSession::new(id, setup, agent, receiver, connection.clone(), client);
    Ok(Opened {
        id,
        session: Arc::new(session),
        config,
        history,
        commands,
    })
}

fn finish_open(
    connection: &Connection,
    active: &mut HashMap<SessionId, Arc<LiveSession>>,
    jobs: &mut JoinSet<Finished>,
    responder: Responder,
    previous_id: Option<SessionId>,
    opened: Opened,
) {
    if responder.cancellation().is_cancelled() {
        jobs.spawn(async move {
            opened.session.close().await;
            Finished::Other
        });
        respond(responder, Err(Error::request_cancelled()));
        return;
    }
    for update in opened.history {
        if let Err(error) = notify(connection, opened.id, update) {
            jobs.spawn(async move {
                opened.session.close().await;
                Finished::Other
            });
            respond(responder, Err(error));
            return;
        }
    }
    let mut result = json!({"configOptions": opened.config});
    if previous_id.is_none() {
        result["sessionId"] = json!(opened.id);
    }
    active.insert(opened.id, Arc::clone(&opened.session));
    respond(responder, Ok(result));
    opened.session.start_interactions();
    opened.session.publish_commands(opened.commands);
}

fn list(factory: &SessionFactory, params: ListParams) -> RpcResult<Value> {
    let page = factory
        .list(params.cwd.as_deref(), params.cursor.as_deref())
        .map_err(open_error)?;
    let rows = page
        .rows
        .into_iter()
        .map(|row| {
            use time::{OffsetDateTime, format_description::well_known::Rfc3339};
            let updated_at = OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(row.updated_at_ms) * 1_000_000,
            )
            .ok()
            .and_then(|timestamp| timestamp.format(&Rfc3339).ok());
            json!({"sessionId": row.id, "cwd": row.cwd, "title": row.title, "updatedAt": updated_at,
               "additionalDirectories": row.additional_directories})
        })
        .collect::<Vec<_>>();
    let mut result = json!({"sessions": rows});
    if let Some(cursor) = page.next_cursor {
        result["nextCursor"] = json!(cursor);
    }
    Ok(result)
}

fn find_session<'a>(
    active: &'a HashMap<SessionId, Arc<LiveSession>>,
    id: &str,
) -> RpcResult<&'a Arc<LiveSession>> {
    active
        .get(&parse_id(id)?)
        .ok_or_else(|| session_not_found(id))
}

fn parse_id(id: &str) -> RpcResult<SessionId> {
    id.parse().map_err(|_| session_not_found(id))
}

fn session_not_found(id: &str) -> Error {
    Error::new(-32002, "session does not exist or is not active").data(json!({"sessionId": id}))
}

fn notify(connection: &Connection, session_id: SessionId, update: Value) -> RpcResult<()> {
    connection.send_notification(UntypedMessage::new(
        "session/update",
        json!({
            "sessionId": session_id, "update": update
        }),
    )?)
}

fn decode<T: DeserializeOwned>(value: Value) -> RpcResult<T> {
    serde_json::from_value(value).map_err(|_| Error::invalid_params())
}

fn encode(value: impl Serialize) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(Into::into)
}

fn respond(responder: Responder, result: RpcResult<Value>) {
    if let Err(error) = responder.respond_with_result(result) {
        eprintln!("vanora: ACP connection closed while responding: {error}");
    }
}

fn invalid(error: anyhow::Error) -> Error {
    Error::new(-32602, error.to_string())
}

fn internal(error: anyhow::Error) -> Error {
    Error::new(-32603, error.to_string())
}

fn open_error(error: anyhow::Error) -> Error {
    if error.is::<ProviderSignInRequired>() {
        return Error::new(-32000, error.to_string());
    }
    match error.downcast_ref::<sessions::OpenError>() {
        Some(sessions::OpenError::InvalidParams(_)) => invalid(error),
        None => match error.downcast_ref() {
            Some(crate::runtime::SessionError::SessionNotFound(id)) => {
                session_not_found(&id.to_string())
            }
            Some(crate::runtime::SessionError::WriterBusy(_)) => {
                Error::new(-32001, error.to_string())
            }
            _ => internal(error),
        },
    }
}
