//! A scripted Bot API server for unit tests.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use vanora_plugin_sdk::channel::{AttachmentKind, OutboundAttachment};

/// A file in the temporary directory, removed on drop.
pub struct TempFile(pub PathBuf);

impl TempFile {
    pub fn new(name: &str, bytes: &[u8]) -> Self {
        let path =
            std::env::temp_dir().join(format!("vanora-telegram-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("write temporary file");
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// An outbound image backed by `file`.
pub fn image(file: &TempFile, name: &str) -> OutboundAttachment {
    OutboundAttachment {
        kind: AttachmentKind::Image,
        path: file.0.clone(),
        name: name.into(),
        mime: Some("image/png".into()),
    }
}

/// One request the mock received.
#[derive(Clone, Debug)]
pub struct Call {
    pub path: String,
    pub method: String,
    /// The JSON body, or `Value::Null` for a multipart upload.
    pub body: Value,
    pub raw: Vec<u8>,
}

#[derive(Clone)]
struct Scripted {
    status: StatusCode,
    body: Value,
    delay: Duration,
}

#[derive(Default)]
struct Script {
    methods: HashMap<String, Scripted>,
    files: HashMap<String, Vec<u8>>,
}

#[derive(Clone)]
struct MockState {
    calls: Arc<Mutex<Vec<Call>>>,
    script: Arc<Mutex<Script>>,
    fallback: Scripted,
    calls_changed: Arc<tokio::sync::Notify>,
}

/// A Bot API stand-in on a loopback port.
pub struct MockTelegram {
    pub base: String,
    state: MockState,
}

impl MockTelegram {
    /// Answer every method with `status` and `body` unless scripted otherwise.
    pub async fn start(status: StatusCode, body: Value) -> Self {
        let state = MockState {
            calls: Arc::default(),
            script: Arc::default(),
            fallback: Scripted {
                status,
                body,
                delay: Duration::ZERO,
            },
            calls_changed: Arc::default(),
        };
        let app = Router::new()
            .route("/bot{token}/{method}", post(api))
            .route("/file/bot{token}/{*path}", get(file))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve mock server");
        });
        Self {
            base: format!("http://{address}"),
            state,
        }
    }

    /// Answer every method with a plain success.
    pub async fn ok() -> Self {
        Self::start(StatusCode::OK, json!({ "ok": true, "result": true })).await
    }

    /// Answer `method` with `status` and `body`.
    pub fn on(&self, method: &str, status: StatusCode, body: Value) {
        self.script().methods.insert(
            method.to_owned(),
            Scripted {
                status,
                body,
                delay: Duration::ZERO,
            },
        );
    }

    /// Hold the answer to `method` for `delay`.
    pub fn delay(&self, method: &str, delay: Duration) {
        let mut script = self.script();
        let fallback = self.state.fallback.clone();
        script
            .methods
            .entry(method.to_owned())
            .or_insert(fallback)
            .delay = delay;
    }

    /// Serve `bytes` as the Bot API file at `path`.
    pub fn file(&self, path: &str, bytes: &[u8]) {
        self.script().files.insert(path.to_owned(), bytes.to_vec());
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state.calls.lock().expect("call log").clone()
    }

    pub fn calls_to(&self, method: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method)
            .collect()
    }

    /// Wait until a call to `method` matching `matches` has arrived.
    pub async fn wait_for_call(
        &self,
        method: &str,
        matches: impl Fn(&Call) -> bool,
    ) -> Call {
        loop {
            let notified = self.state.calls_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(call) = self
                .calls()
                .into_iter()
                .find(|call| call.method == method && matches(call))
            {
                return call;
            }
            notified.await;
        }
    }

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.state.script.lock().expect("script")
    }
}

async fn api(State(state): State<MockState>, uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    let method = path.rsplit('/').next().unwrap_or_default().to_owned();
    let reply = state
        .script
        .lock()
        .expect("script")
        .methods
        .get(&method)
        .cloned()
        .unwrap_or_else(|| state.fallback.clone());
    state.calls.lock().expect("call log").push(Call {
        path,
        method,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        raw: body.to_vec(),
    });
    state.calls_changed.notify_waiters();
    tokio::time::sleep(reply.delay).await;
    (reply.status, Json(reply.body)).into_response()
}

async fn file(State(state): State<MockState>, uri: Uri) -> Response {
    // The path is `/file/bot<token>/<file path>`.
    let relative = uri.path().splitn(4, '/').nth(3).unwrap_or_default();
    let bytes = state
        .script
        .lock()
        .expect("script")
        .files
        .get(relative)
        .cloned();
    match bytes {
        Some(bytes) => (StatusCode::OK, bytes).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error_code": 404, "description": "Not Found" })),
        )
            .into_response(),
    }
}
