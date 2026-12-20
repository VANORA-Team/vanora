//! A Core on this machine is reached directly, whatever proxy the environment
//! names.
//!
//! This is its own test binary because it sets proxy variables for the whole
//! process: every other client in a shared binary would pick them up too.

use std::{net::Ipv4Addr, time::Duration};

use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use vanora_core::remote::RemotePeer;
use vanora_core::runtime::{SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

// The shared fixtures expect the runtime at the crate root.
use vanora_core::runtime;
#[allow(dead_code)]
#[path = "server/common/mod.rs"]
mod common;

const OWNER_TOKEN: &str = "loopback-only-vanora-proxy-bypass-test-owner-token";

#[tokio::test(flavor = "multi_thread")]
async fn a_local_core_is_reached_without_the_environments_proxy() {
    // A proxy on another machine cannot reach this machine's loopback, and
    // the owner token must not travel to it. Nothing listens at this one.
    let unreachable = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("reserve a port for the missing proxy");
    let proxy = format!("http://{}", unreachable.local_addr().unwrap());
    drop(unreachable);
    // SAFETY: this binary holds this one test, which sets the variables
    // before it starts any thread that reads the environment.
    unsafe {
        for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            std::env::set_var(name, &proxy);
        }
        for name in ["NO_PROXY", "no_proxy"] {
            std::env::remove_var(name);
        }
    }

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let config = common::test_config(
        directory.path(),
        "test-model",
        ThinkingSelection::Unspecified,
    );
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind the Core");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let durable = DurableManager::open(directory.path().join("durable.sqlite")).expect("Durable");
    let (stop, stopping) = oneshot::channel::<()>();
    let core = tokio::spawn({
        let sessions = sessions.clone();
        let grants = directory.path().join("grants.sqlite");
        async move {
            tokio::select! {
                result = serve(listener, sessions, durable, OWNER_TOKEN.to_owned(), grants) => {
                    panic!("the Core stopped early: {result:?}")
                }
                _ = stopping => {}
            }
        }
    });

    let peer = RemotePeer::new(&url, OWNER_TOKEN).expect("a Core client");
    timeout(Duration::from_secs(10), peer.list_sessions())
        .await
        .expect("the Core answers in time")
        .expect("the Core answers directly, not through the proxy");

    let _ = stop.send(());
    let _ = core.await;
    sessions.shutdown_workers().await.expect("stop workers");
}
