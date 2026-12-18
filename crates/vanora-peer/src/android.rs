//! JNI calls run on Expo's worker pool. No Java references leave a call.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use jni::{
    EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    objects::{JObject, JString},
};
use tokio::{
    runtime::{Builder, Runtime},
    task::AbortHandle,
};

use super::*;

#[derive(Debug, thiserror::Error)]
enum PeerError {
    #[error("peer JNI failure")]
    Jni(#[from] jni::errors::Error),
    #[error("peer path unavailable")]
    Transport(#[from] anyhow::Error),
}

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("peer runtime")
});
static PEERS: LazyLock<Mutex<HashMap<i64, Peer>>> = LazyLock::new(Mutex::default);

enum Peer {
    Offered(Prepared),
    Connecting,
    Active(AbortHandle),
}

fn prepare(id: i64) -> Result<String> {
    let prepared = RUNTIME.block_on(Prepared::discover())?;
    let offer = serde_json::to_string(&prepared.description())?;
    let mut peers = PEERS.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(
        peers.len() < 32 && !peers.contains_key(&id),
        "peer capacity"
    );
    peers.insert(id, Peer::Offered(prepared));
    Ok(offer)
}

fn connect(id: i64, answer: &str) -> Result<i32> {
    ensure!(answer.len() <= 4096, "invalid peer answer");
    let answer = serde_json::from_str(answer)?;
    let prepared = {
        let mut peers = PEERS.lock().unwrap_or_else(|e| e.into_inner());
        let state = peers.get_mut(&id).context("peer closed")?;
        ensure!(matches!(state, Peer::Offered(_)), "peer already connected");
        let Peer::Offered(prepared) = std::mem::replace(state, Peer::Connecting) else {
            unreachable!()
        };
        prepared
    };
    RUNTIME.block_on(async move {
        let connection = prepared.connect(answer).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut peers = PEERS.lock().unwrap_or_else(|e| e.into_inner());
        let state = peers.get_mut(&id).context("peer closed")?;
        let task = tokio::spawn(async move {
            let _ = forward(connection, listener).await;
            PEERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        });
        *state = Peer::Active(task.abort_handle());
        Ok(i32::from(port))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_vanora_mobile_lan_PeerQuic_prepare<'a>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    id: i64,
) -> JString<'a> {
    env.with_env(|env| -> Result<_, PeerError> { Ok(JString::from_str(env, prepare(id)?)?) })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_vanora_mobile_lan_PeerQuic_connect<'a>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    id: i64,
    answer: JString<'a>,
) -> i32 {
    env.with_env(|_| connect(id, &answer.to_string()).map_err(PeerError::from))
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_vanora_mobile_lan_PeerQuic_close<'a>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    id: i64,
) {
    env.with_env(|_| -> Result<(), jni::errors::Error> {
        if let Some(Peer::Active(task)) =
            PEERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&id)
        {
            task.abort();
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}
