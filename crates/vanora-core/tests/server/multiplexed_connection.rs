//! `GET /v2/connection`: several sessions on one socket. The records inside
//! the frames are covered by the single-session socket tests; these cover
//! what sharing a socket adds.

use crate::common;

use std::{net::Ipv4Addr, time::Duration};

use common::test_config;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};
use vanora_core::protocol::connection::{
    ClientFrame, SUBSCRIPTION_WINDOW_BYTES, ServerFrame, SubscriptionError, SubscriptionOptions,
    is_flow_controlled,
};
use vanora_core::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse};
use vanora_core::remote::{RemoteGrantPermission, RemotePeer};
use vanora_core::runtime::{SessionId, SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

pub(crate) const OWNER_TOKEN: &str = "loopback-only-vanora-connection-test-token";
const WAIT: Duration = Duration::from_secs(20);

pub(crate) struct TestServer {
    pub(crate) url: String,
    sessions: SessionManager,
    task: JoinHandle<anyhow::Result<()>>,
    _directory: tempfile::TempDir,
}

impl TestServer {
    pub(crate) async fn start() -> Self {
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
        let sessions = SessionManager::new(
            SessionStore::project(directory.path()),
            test_config(
                directory.path(),
                "chat-latest",
                ThinkingSelection::Unspecified,
            ),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind server");
        let address = listener.local_addr().expect("local address");
        let task = tokio::spawn(serve(
            listener,
            sessions.clone(),
            DurableManager::open(directory.path().join("durable.sqlite"))
                .expect("open Durable database"),
            OWNER_TOKEN.to_owned(),
            directory.path().join("grants.sqlite"),
        ));
        Self {
            url: format!("http://{address}"),
            sessions,
            task,
            _directory: directory,
        }
    }

    pub(crate) fn owner(&self) -> RemotePeer {
        RemotePeer::new(&self.url, OWNER_TOKEN).expect("build remote peer")
    }

    async fn connect(&self, token: &str) -> Connection {
        let mut request = format!("{}/v2/connection", self.url.replacen("http", "ws", 1))
            .into_client_request()
            .expect("connection request");
        let headers = request.headers_mut();
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {token}")).expect("token header"),
        );
        headers.insert(
            "sec-websocket-protocol",
            HeaderValue::from_static("vanora.v4"),
        );
        let (socket, response) = connect_async(request).await.expect("open connection");
        assert_eq!(response.headers()["sec-websocket-protocol"], "vanora.v4");
        Connection(socket)
    }

    pub(crate) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        self.sessions
            .shutdown_workers()
            .await
            .expect("stop workers");
    }
}

/// A frame the Core sent, with its record decoded.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum Received {
    Subscribed(String, String),
    Record(String, RpcOutputRecord, usize),
    Unsubscribed(String, Option<SubscriptionError>),
    Error(String),
    Closed,
}

struct Connection(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Connection {
    async fn send(&mut self, frame: ClientFrame<'_>) {
        self.0
            .send(Message::Text(frame.to_json().into()))
            .await
            .expect("send frame");
    }

    async fn subscribe(&mut self, subscription: &str, session: &str, after: Option<u64>) {
        self.send(ClientFrame::Subscribe {
            subscription: subscription.into(),
            session_id: session.into(),
            options: SubscriptionOptions {
                after,
                ..Default::default()
            },
        })
        .await;
    }

    async fn command(&mut self, subscription: &str, command: RpcCommand) {
        let record = serde_json::to_string(&RpcInputRecord::Command(command)).expect("record");
        self.send(ClientFrame::Record {
            subscription: subscription.into(),
            record: &record,
        })
        .await;
    }

    async fn rename(&mut self, subscription: &str, id: &str, name: &str) {
        self.command(
            subscription,
            RpcCommand::SetSessionName {
                id: Some(id.to_owned()),
                name: name.to_owned(),
            },
        )
        .await;
    }

    async fn next(&mut self) -> Received {
        loop {
            let message = timeout(WAIT, self.0.next())
                .await
                .expect("timed out waiting for a frame");
            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                None | Some(Ok(Message::Close(_))) | Some(Err(_)) => return Received::Closed,
                Some(Ok(other)) => panic!("unexpected message {other:?}"),
            };
            return match ServerFrame::parse(&text).expect("server frame") {
                ServerFrame::Subscribed {
                    subscription,
                    session_id,
                } => Received::Subscribed(subscription.into_owned(), session_id.into_owned()),
                ServerFrame::Record {
                    subscription,
                    record,
                } => Received::Record(
                    subscription.into_owned(),
                    serde_json::from_str(record).expect("output record"),
                    record.len(),
                ),
                ServerFrame::Unsubscribed {
                    subscription,
                    error,
                } => Received::Unsubscribed(subscription.into_owned(), error),
                ServerFrame::Error { message } => Received::Error(message.into_owned()),
                ServerFrame::Unknown => panic!("unknown frame {text}"),
            };
        }
    }

    /// The next reply, and the subscription it arrived on.
    async fn reply(&mut self) -> (String, RpcResponse) {
        loop {
            match self.next().await {
                Received::Record(subscription, RpcOutputRecord::Response(reply), _) => {
                    return (subscription, reply);
                }
                Received::Record(..) | Received::Subscribed(..) => {}
                other => panic!("expected a reply, got {other:?}"),
            }
        }
    }

    /// The next rename: subscription, session, cursor, name, replayed.
    async fn renamed(&mut self) -> (String, String, u64, String, bool) {
        loop {
            match self.next().await {
                Received::Record(subscription, RpcOutputRecord::SessionEvent(event), _) => {
                    if event.event["type"] == "session_info_changed" {
                        let name = event.event["name"].as_str().expect("name").to_owned();
                        return (
                            subscription,
                            event.session_id,
                            event.cursor,
                            name,
                            event.replayed,
                        );
                    }
                }
                Received::Record(..) | Received::Subscribed(..) => {}
                other => panic!("expected a rename, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn subscriptions_share_a_socket_and_end_independently() {
    let server = TestServer::start().await;
    let owner = server.owner();
    let first = owner.create_session().await.expect("create session");
    let second = owner.create_session().await.expect("create session");
    let mut connection = server.connect(OWNER_TOKEN).await;

    connection.subscribe("a", &first, None).await;
    connection.subscribe("b", &second, None).await;
    // Both use the same command ID; the subscription tells the replies apart.
    connection.rename("a", "same", "first").await;
    connection.rename("b", "same", "second").await;
    let (mut seen, mut replied) = (Vec::new(), Vec::new());
    while seen.len() < 2 || replied.len() < 2 {
        match connection.next().await {
            Received::Record(subscription, RpcOutputRecord::Response(reply), _) => {
                assert!(reply.success, "{reply:?}");
                assert_eq!(reply.id.as_deref(), Some("same"));
                replied.push(subscription);
            }
            Received::Record(subscription, RpcOutputRecord::SessionEvent(event), _)
                if event.event["type"] == "session_info_changed" =>
            {
                seen.push((
                    subscription,
                    event.session_id,
                    event.event["name"].as_str().unwrap().to_owned(),
                    event.cursor,
                ));
            }
            Received::Record(..) | Received::Subscribed(..) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    seen.sort();
    replied.sort();
    assert_eq!(replied, ["a", "b"]);
    let cursor = seen[0].3;
    assert_eq!(
        seen.iter()
            .map(|(subscription, session, name, _)| (
                subscription.as_str(),
                session.as_str(),
                name.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            ("a", first.as_str(), "first"),
            ("b", second.as_str(), "second")
        ]
    );

    connection
        .send(ClientFrame::Unsubscribe {
            subscription: "a".into(),
        })
        .await;
    // Frames that cross the end of their subscription are not errors.
    connection.rename("a", "late", "ignored").await;
    connection
        .send(ClientFrame::Credit {
            subscription: "a".into(),
            bytes: 1,
        })
        .await;
    loop {
        match connection.next().await {
            Received::Unsubscribed(subscription, error) => {
                assert_eq!((subscription.as_str(), error), ("a", None));
                break;
            }
            Received::Record(..) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    // The first session goes on without this client, and only the second
    // still reaches it.
    owner
        .rename_saved_session(&first, "renamed elsewhere")
        .await
        .expect("rename the detached session");
    connection.rename("b", "still-open", "second again").await;
    let (subscription, session, _, name, _) = connection.renamed().await;
    assert_eq!(
        (subscription.as_str(), session.as_str(), name.as_str()),
        ("b", second.as_str(), "second again")
    );

    // The same name may be used again, and resumes at the session's cursor.
    connection.subscribe("a", &first, Some(cursor)).await;
    let missed = connection.renamed().await;
    assert_eq!(
        (missed.0.as_str(), missed.3.as_str(), missed.4),
        ("a", "renamed elsewhere", true)
    );
    assert!(missed.2 > cursor);

    // A Core that stops its workers does not leave the socket open.
    server
        .sessions
        .shutdown_workers()
        .await
        .expect("stop workers");
    while !matches!(connection.next().await, Received::Closed) {}
    server.stop().await;
}

#[tokio::test]
async fn a_refused_subscription_or_frame_leaves_the_others_open() {
    let server = TestServer::start().await;
    let session = server
        .owner()
        .create_session()
        .await
        .expect("create session");
    let mut connection = server.connect(OWNER_TOKEN).await;
    connection.subscribe("open", &session, None).await;
    assert!(matches!(
        connection.next().await,
        Received::Subscribed(subscription, attached)
            if subscription == "open" && attached == session
    ));

    connection
        .subscribe("missing", &SessionId::new().to_string(), None)
        .await;
    loop {
        match connection.next().await {
            Received::Unsubscribed(subscription, Some(error)) => {
                assert_eq!(subscription, "missing");
                assert_eq!(error.status, 404);
                assert_eq!(error.code.as_deref(), Some("session_not_found"));
                break;
            }
            Received::Record(..) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    connection.subscribe("open", &session, None).await;
    connection
        .0
        .send(Message::Text(r#"{"type":"record","record":{}}"#.into()))
        .await
        .expect("send a frame without a subscription");
    let mut errors = 0;
    while errors < 2 {
        match connection.next().await {
            Received::Error(message) => {
                assert!(!message.is_empty());
                errors += 1;
            }
            Received::Record(..) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }

    connection
        .command(
            "open",
            RpcCommand::GetState {
                id: Some("state".to_owned()),
            },
        )
        .await;
    let (subscription, reply) = connection.reply().await;
    assert_eq!(subscription, "open");
    assert_eq!(reply.data.expect("state")["sessionId"], session);
    server.stop().await;
}

#[tokio::test]
async fn a_subscription_without_credit_keeps_its_order_and_holds_back_only_itself() {
    // The large renames close the window and fill the queue behind it. The
    // small ones then overrun the live channel, so the subscription lags.
    const NAME_BYTES: usize = 200 * 1024;
    const LARGE_RENAMES: usize = 100;
    const RENAMES: usize = LARGE_RENAMES + 300;

    let server = TestServer::start().await;
    let owner = server.owner();
    let slow = owner.create_session().await.expect("create session");
    let other = owner.create_session().await.expect("create session");
    let mut connection = server.connect(OWNER_TOKEN).await;
    connection.subscribe("slow", &slow, None).await;
    connection.subscribe("other", &other, None).await;

    let name = |index: usize| {
        let filler = if index < LARGE_RENAMES { NAME_BYTES } else { 0 };
        format!("{index:03}{}", "x".repeat(filler))
    };
    // Every reply arrives although the events of the same session stop.
    let (mut names, mut unconfirmed, mut replies) = (Vec::new(), 0, 0);
    for index in 0..RENAMES {
        connection.rename("slow", "rename", &name(index)).await;
        while replies <= index {
            let Received::Record(subscription, record, bytes) = connection.next().await else {
                continue;
            };
            if subscription == "slow" && is_flow_controlled(&record) {
                unconfirmed += bytes;
            }
            match record {
                RpcOutputRecord::Response(reply) => {
                    assert!(reply.success, "{reply:?}");
                    replies += 1;
                }
                RpcOutputRecord::SessionEvent(event)
                    if event.event["type"] == "session_info_changed" =>
                {
                    names.push(event.event["name"].as_str().unwrap()[..3].to_owned());
                }
                _ => {}
            }
        }
    }
    // The record that crosses the window is still sent whole.
    assert!(
        (SUBSCRIPTION_WINDOW_BYTES..SUBSCRIPTION_WINDOW_BYTES + 2 * NAME_BYTES)
            .contains(&unconfirmed),
        "{unconfirmed}"
    );

    connection.rename("other", "other", "independent").await;
    let independent = connection.renamed().await;
    assert_eq!(independent.0, "other");

    // Confirming each record as it is read lets the waiting output through,
    // in order, up to where the subscription fell too far behind.
    let mut credit = unconfirmed;
    loop {
        connection
            .send(ClientFrame::Credit {
                subscription: "slow".into(),
                bytes: credit as u64,
            })
            .await;
        let Received::Record(subscription, record, bytes) = connection.next().await else {
            panic!("expected a record");
        };
        credit = if subscription == "slow" && is_flow_controlled(&record) {
            bytes
        } else {
            0
        };
        let RpcOutputRecord::SessionEvent(event) = record else {
            continue;
        };
        if event.event["type"] == "server_resync_required" {
            break;
        }
        if subscription == "slow" && event.event["type"] == "session_info_changed" {
            names.push(event.event["name"].as_str().unwrap()[..3].to_owned());
        }
    }
    let expected = (0..names.len())
        .map(|index| format!("{index:03}"))
        .collect::<Vec<_>>();
    assert_eq!(names, expected);
    assert!((LARGE_RENAMES / 2..RENAMES).contains(&names.len()));

    // From there it follows the session live again.
    connection.rename("slow", "rename", "live").await;
    let live = connection.renamed().await;
    assert_eq!((live.0.as_str(), live.3.as_str()), ("slow", "live"));
    server.stop().await;
}

#[tokio::test]
async fn an_abort_is_answered_while_a_command_of_the_same_subscription_runs() {
    let server = TestServer::start().await;
    let session = server
        .owner()
        .create_session()
        .await
        .expect("create session");
    let mut connection = server.connect(OWNER_TOKEN).await;
    connection.subscribe("only", &session, None).await;
    connection
        .command(
            "only",
            RpcCommand::Bash {
                id: Some("long".to_owned()),
                command: "echo started; sleep 60".to_owned(),
                exclude_from_context: false,
            },
        )
        .await;
    loop {
        match connection.next().await {
            Received::Record(_, RpcOutputRecord::SessionEvent(event), _)
                if event.event["type"] == "bash_execution_update" =>
            {
                break;
            }
            Received::Record(_, RpcOutputRecord::Response(reply), _) => {
                panic!("the command ended early: {reply:?}")
            }
            _ => {}
        }
    }
    connection
        .command(
            "only",
            RpcCommand::AbortBash {
                id: Some("abort".to_owned()),
            },
        )
        .await;
    let mut replies = Vec::new();
    while replies.len() < 2 {
        let (_, reply) = connection.reply().await;
        assert!(reply.success, "{reply:?}");
        replies.push((reply.id.expect("reply ID"), reply.data));
    }
    let bash = replies
        .iter()
        .find(|(id, _)| id == "long")
        .and_then(|(_, data)| data.as_ref())
        .expect("bash result");
    assert_eq!(bash["cancelled"], Value::Bool(true));
    assert!(replies.iter().any(|(id, _)| id == "abort"));
    server.stop().await;
}

#[tokio::test]
async fn a_grant_reaches_only_its_session_and_its_revocation_ends_the_subscription() {
    let server = TestServer::start().await;
    let owner = server.owner();
    let shared = owner.create_session().await.expect("create session");
    let private = owner.create_session().await.expect("create session");
    let grant = owner
        .create_session_grant(&shared, RemoteGrantPermission::View)
        .await
        .expect("share the session");
    let mut connection = server.connect(&grant.bearer_token).await;
    connection.subscribe("private", &private, None).await;
    assert!(matches!(
        connection.next().await,
        Received::Unsubscribed(subscription, Some(error))
            if subscription == "private" && matches!(error.status, 401 | 403 | 404)
    ));
    connection.subscribe("shared", &shared, None).await;
    assert!(matches!(
        connection.next().await,
        Received::Subscribed(subscription, _) if subscription == "shared"
    ));
    owner
        .revoke_session_grant(&grant.grant.grant_id)
        .await
        .expect("revoke the grant");
    loop {
        match connection.next().await {
            Received::Unsubscribed(subscription, Some(error)) => {
                assert_eq!((subscription.as_str(), error.status), ("shared", 401));
                break;
            }
            Received::Record(..) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    server.stop().await;
}
