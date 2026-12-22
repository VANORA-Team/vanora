//! `SharedConnection`: how a client with several sessions uses its sockets.
//!
//! The client reaches a real Core through a proxy that notes every WebSocket
//! it opens, because the number of sockets is the point and neither end
//! reports it. `multiplexed_connection` covers the frames themselves.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};
use vanora_core::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SessionEventEnvelope,
    connection::SUBSCRIPTION_WINDOW_BYTES,
};
use vanora_core::remote::{
    RemotePeer, RemoteServerHttpError, RemoteServerHttpErrorCode, RemoteSessionReader,
    RemoteSessionWriter, SharedConnection,
};
use vanora_core::runtime::SessionId;

use crate::multiplexed_connection::{OWNER_TOKEN, TestServer};

const WAIT: Duration = Duration::from_secs(20);
const SHARED: &str = "/v2/connection";

/// Forwards to a Core and notes the path of every WebSocket opened there.
struct Proxy {
    url: String,
    opened: Arc<Mutex<Vec<String>>>,
    open: watch::Receiver<usize>,
    cut: watch::Sender<()>,
    task: JoinHandle<()>,
}

impl Proxy {
    /// With `older_core`, the shared connection does not exist, as on a Core
    /// from before it.
    async fn start(server: &TestServer, older_core: bool) -> Self {
        let core = server
            .url
            .strip_prefix("http://")
            .and_then(|address| address.parse::<SocketAddr>().ok())
            .expect("server address");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind proxy");
        let url = format!("http://{}", listener.local_addr().expect("proxy address"));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let (count, open) = watch::channel(0);
        let (cut, cuts) = watch::channel(());
        let paths = Arc::clone(&opened);
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (paths, count, mut cuts) = (Arc::clone(&paths), count.clone(), cuts.clone());
                cuts.mark_unchanged();
                tokio::spawn(async move {
                    let _ = forward(client, core, older_core, &paths, &count, cuts).await;
                });
            }
        });
        Self {
            url,
            opened,
            open,
            cut,
            task,
        }
    }

    fn peer(&self) -> RemotePeer {
        RemotePeer::new(&self.url, OWNER_TOKEN)
            .expect("build remote peer")
            .with_shared_connection(SharedConnection::default())
    }

    fn opened(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }

    /// Break every WebSocket, as a restarted Core or a lost network does.
    fn cut(&self) {
        self.cut.send_replace(());
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn forward(
    mut client: TcpStream,
    core: SocketAddr,
    older_core: bool,
    paths: &Mutex<Vec<String>>,
    count: &watch::Sender<usize>,
    mut cuts: watch::Receiver<()>,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(client.read_u8().await?);
    }
    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let websocket = text.contains("upgrade: websocket");
    let path = text.split([' ', '?']).nth(1).unwrap_or_default().to_owned();
    if websocket {
        paths.lock().unwrap().push(path.clone());
        if older_core && path == SHARED {
            let refusal =
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            client.write_all(refusal.as_bytes()).await?;
            return client.shutdown().await;
        }
    }
    let mut upstream = TcpStream::connect(core).await?;
    upstream.write_all(&head).await?;
    if !websocket {
        copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }
    count.send_modify(|open| *open += 1);
    tokio::select! {
        _ = copy_bidirectional(&mut client, &mut upstream) => {}
        _ = cuts.changed() => {}
    }
    count.send_modify(|open| *open -= 1);
    Ok(())
}

/// One session as a tab holds it.
struct Tab {
    session: String,
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
}

impl Tab {
    async fn open(peer: &RemotePeer, session: &str, after: Option<u64>) -> Self {
        let (writer, reader) = peer
            .connect_session_after(session, after)
            .await
            .expect("attach the session")
            .into_parts();
        Self {
            session: session.to_owned(),
            writer,
            reader,
        }
    }

    /// Rename the session and see the change arrive on this tab.
    async fn rename(&mut self, name: &str) {
        self.writer
            .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
                id: Some("rename".to_owned()),
                name: name.to_owned(),
            }))
            .await
            .expect("send the command");
        let event = self.renamed().await;
        assert_eq!(event.session_id, self.session);
        assert_eq!(event.event["name"], name);
    }

    async fn renamed(&mut self) -> SessionEventEnvelope {
        timeout(WAIT, async {
            loop {
                match self.reader.receive_record().await.expect("read a record") {
                    Some(RpcOutputRecord::SessionEvent(event))
                        if event.event["type"] == "session_info_changed" =>
                    {
                        return event;
                    }
                    Some(_) => {}
                    None => panic!("the session ended"),
                }
            }
        })
        .await
        .expect("timed out waiting for the rename")
    }

    /// Wait for the lost connection to show, and return the cursor to go on
    /// from.
    async fn lost(mut self) -> (String, Option<u64>) {
        timeout(WAIT, async {
            while let Ok(Some(_)) = self.reader.receive_record().await {}
        })
        .await
        .expect("timed out waiting for the connection to end");
        (self.session, self.reader.last_event_cursor())
    }
}

#[tokio::test]
async fn tabs_share_one_socket_and_resume_together_on_the_next() {
    let server = TestServer::start().await;
    let owner = server.owner();
    let proxy = Proxy::start(&server, false).await;
    let peer = proxy.peer();
    let mut tabs = Vec::new();
    for _ in 0..3 {
        let session = owner.create_session().await.expect("create session");
        tabs.push(Tab::open(&peer.clone(), &session, None).await);
    }
    for (index, tab) in tabs.iter_mut().enumerate() {
        tab.rename(&format!("tab {index}")).await;
    }
    assert_eq!(proxy.opened(), [SHARED]);

    // Closing a tab detaches its session and nothing else.
    drop(tabs.remove(0));
    for tab in &mut tabs {
        tab.rename("still here").await;
    }

    proxy.cut();
    let (first, second) = (tabs.remove(0), tabs.remove(0));
    let ((first, first_cursor), (second, second_cursor)) =
        tokio::join!(first.lost(), second.lost());
    for session in [&first, &second] {
        owner
            .rename_saved_session(session, "while away")
            .await
            .expect("rename");
    }
    // Both reconnect at once, each after its own cursor, on one new socket.
    let (mut first, mut second) = tokio::join!(
        Tab::open(&peer, &first, first_cursor),
        Tab::open(&peer, &second, second_cursor)
    );
    for tab in [&mut first, &mut second] {
        let missed = tab.renamed().await;
        assert!(missed.replayed);
        assert_eq!(missed.session_id, tab.session);
        assert_eq!(missed.event["name"], "while away");
        tab.rename("back").await;
    }
    assert_eq!(proxy.opened(), [SHARED, SHARED]);

    // The connection ends with its last tab.
    drop((first, second));
    let mut open = proxy.open.clone();
    timeout(WAIT, open.wait_for(|open| *open == 0))
        .await
        .expect("timed out waiting for the socket to close")
        .expect("proxy");
    server.stop().await;
}

#[tokio::test]
async fn a_refused_session_reads_like_a_refused_socket_and_spares_the_others() {
    let server = TestServer::start().await;
    let session = server.owner().create_session().await.expect("session");
    let proxy = Proxy::start(&server, false).await;
    let peer = proxy.peer();
    let mut tab = Tab::open(&peer, &session, None).await;

    let Err(error) = peer.connect_session(&SessionId::new().to_string()).await else {
        panic!("a missing session cannot be attached");
    };
    let refusal = error
        .downcast_ref::<RemoteServerHttpError>()
        .expect("the Core's answer");
    assert_eq!(refusal.status(), 404);
    assert_eq!(
        refusal.code(),
        Some(RemoteServerHttpErrorCode::SessionNotFound)
    );
    tab.rename("unaffected").await;
    assert_eq!(proxy.opened(), [SHARED]);
    server.stop().await;
}

#[tokio::test]
async fn an_older_core_gets_a_socket_for_each_session() {
    let server = TestServer::start().await;
    let owner = server.owner();
    let proxy = Proxy::start(&server, true).await;
    let peer = proxy.peer();
    let mut expected = vec![SHARED.to_owned()];
    let mut tabs = Vec::new();
    for _ in 0..2 {
        let session = owner.create_session().await.expect("create session");
        tabs.push(Tab::open(&peer, &session, None).await);
        expected.push(format!("/v2/sessions/{session}/ws"));
    }
    for tab in &mut tabs {
        tab.rename("works").await;
    }
    // The Core is asked once, not for every session.
    assert_eq!(proxy.opened(), expected);
    server.stop().await;
}

#[tokio::test]
async fn a_tab_that_reads_keeps_receiving_past_the_window() {
    const NAME_BYTES: usize = 200 * 1024;

    let server = TestServer::start().await;
    let session = server.owner().create_session().await.expect("session");
    let peer = server
        .owner()
        .with_shared_connection(SharedConnection::default());
    let mut tab = Tab::open(&peer, &session, None).await;
    let name = "x".repeat(NAME_BYTES);
    for index in 0..2 * SUBSCRIPTION_WINDOW_BYTES / NAME_BYTES {
        tab.rename(&format!("{index}{name}")).await;
    }
    server.stop().await;
}
