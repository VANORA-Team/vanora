//! End-to-end HTTP coverage for the local identity probe, IM configuration
//! routes, and plugin package route error handling on a real Core server.

use std::{
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::timeout,
};
use vanora_core::protocol::PROTOCOL_VERSION;
use vanora_core::runtime;
use vanora_core::runtime::{
    SessionStore, ThinkingSelection, set_agent_dir_override,
    workspace_resources::WorkspaceResourceOptions,
};
use vanora_core::server::{ServeOptions, SessionManager, serve_inner};

use common::test_config;

// The shared fixtures expect the runtime at the crate root.
#[allow(dead_code)]
#[path = "server/common/mod.rs"]
mod common;

const OWNER_TOKEN: &str = "loopback-only-vanora-http-e2e-owner-token";
const MODEL: &str = "gpt-fixture";
const WAIT: Duration = Duration::from_secs(15);
const REDACTED: &str = "<redacted>";
const VALID_TELEGRAM_TOKEN: &str = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
const SAVED_TELEGRAM_TOKEN: &str = "987654321:BBHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";

/// Serialize tests in this binary because the agent-directory override is
/// process-wide and the Core IPC handoff state is shared.
static TEST_LOCK: Mutex<()> = Mutex::const_new(());

struct TestCore {
    url: String,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl TestCore {
    async fn stop(self) {
        let _ = self.stop.send(());
        let result = timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server task");
        result.expect("server returned an error");
    }
}

async fn start_core(
    sessions: SessionManager,
    grants_path: PathBuf,
    owner_token: &str,
    manage_im: bool,
) -> TestCore {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback listener");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let (stop, stop_rx) = oneshot::channel::<()>();
    let token = owner_token.to_owned();
    let task = tokio::spawn(async move {
        serve_inner(
            listener,
            sessions,
            None,
            token,
            grants_path,
            ServeOptions {
                manage_im,
                shutdown: Some(Box::pin(async move {
                    let _ = stop_rx.await;
                })),
                ..ServeOptions::default()
            },
        )
        .await
    });
    TestCore { url, stop, task }
}

async fn wait_for_health(client: &Client, base: &str) {
    timeout(WAIT, async {
        loop {
            if let Ok(response) = client.get(format!("{base}/v2/health")).send().await
                && response.status() == StatusCode::OK
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Core did not become healthy in time");
}

async fn assert_http_error(response: reqwest::Response, status: StatusCode, code: &str) -> Value {
    let actual_status = response.status();
    let header_code = response
        .headers()
        .get("x-vanora-error-code")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body: Value = response.json().await.expect("JSON error body");
    assert_eq!(actual_status, status, "unexpected status for body {body}");
    assert_eq!(
        header_code.as_deref(),
        Some(code),
        "unexpected error header for body {body}"
    );
    assert_eq!(body["error"]["code"], code);
    assert_eq!(body["error"]["retryable"], false);
    body
}

fn assert_no_store(response: &reqwest::Response) {
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
}

#[cfg(unix)]
async fn unix_http(path: &Path, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::UnixStream::connect(path)
        .await
        .expect("connect local IPC endpoint");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write HTTP request");
    let mut response = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut response))
        .await
        .expect("HTTP response timeout")
        .expect("read HTTP response");
    String::from_utf8_lossy(&response).into_owned()
}

#[cfg(unix)]
fn parse_http_json(raw: &str) -> (u16, Value) {
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("response has no header separator: {raw:?}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("response has no status line: {raw:?}"));
    let value: Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("response body is not JSON ({error}): {body:?}"));
    (status, value)
}

fn sample_im_config() -> Value {
    json!({
        "server": {
            "url": "https://vanora.example:7717",
            "token": "server-secret-token"
        },
        "owners": ["telegram:42"],
        "channels": [{
            "name": "telegram",
            "adapter": "telegram",
            "managed": false,
            "enabled": true,
            "env": {
                "TELEGRAM_BOT_TOKEN": "123456789:old-telegram-secret-token",
                "TELEGRAM_API_BASE": "http://127.0.0.1:1"
            }
        }]
    })
}

fn write_test_plugin(dir: &Path, id: &str, version: &str, permissions: Value) {
    fs::create_dir_all(dir).expect("create plugin dir");
    let manifest = json!({
        "apiVersion": 2,
        "id": id,
        "name": id,
        "version": version,
        "permissions": permissions,
    });
    fs::write(
        dir.join("plugin.json"),
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write plugin.json");
}

async fn mock_telegram_api() -> axum::Json<Value> {
    axum::Json(json!({
        "ok": true,
        "result": {
            "username": "mock_bot",
            "first_name": "Mock",
            "can_read_all_group_messages": true
        }
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_identity_probe_requires_trusted_local_transport_on_real_core() {
    let _lock = TEST_LOCK.lock().await;
    let directory = tempfile::tempdir().expect("tempdir");
    let workspace = directory.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");
    let config = test_config(&workspace, MODEL, ThinkingSelection::Unspecified);
    let sessions = SessionManager::new(SessionStore::project(&workspace), config);
    let core = start_core(
        sessions,
        directory.path().join("grants.sqlite"),
        OWNER_TOKEN,
        false,
    )
    .await;
    let client = Client::builder().no_proxy().build().expect("HTTP client");
    wait_for_health(&client, &core.url).await;

    // Plain loopback HTTP has no trusted local-channel marker, even with the
    // owner bearer token or a client-supplied marker header.
    let response = client
        .get(format!("{}/v2/local/identity", core.url))
        .send()
        .await
        .expect("unauthenticated identity over TCP");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = client
        .get(format!("{}/v2/local/identity", core.url))
        .bearer_auth(OWNER_TOKEN)
        .header("x-vanora-local-channel", "unix")
        .send()
        .await
        .expect("forged identity over TCP");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = client
        .get(format!("{}/v2/capabilities", core.url))
        .send()
        .await
        .expect("capabilities without auth");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let capabilities: Value = client
        .get(format!("{}/v2/capabilities", core.url))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("capabilities with owner auth")
        .error_for_status()
        .expect("capabilities 200")
        .json()
        .await
        .expect("capabilities JSON");
    assert_eq!(capabilities["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(capabilities["coreVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        capabilities["coreIdentity"],
        runtime::daemon::core_identity()
    );
    assert_eq!(capabilities["principal"], "owner");
    assert_eq!(capabilities["features"]["im"], false);

    #[cfg(unix)]
    {
        use vanora_core::runtime::daemon::default_daemon_path;
        use vanora_core::server::ipc::local_endpoint_path_for_daemon_file;

        let endpoint = local_endpoint_path_for_daemon_file(&default_daemon_path(directory.path()))
            .expect("local IPC endpoint path");
        let deadline = tokio::time::Instant::now() + WAIT;
        while !endpoint.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "local IPC endpoint was not created at {}",
                endpoint.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let identity_raw = unix_http(
            &endpoint,
            "GET /v2/local/identity HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        let (status, identity) = parse_http_json(&identity_raw);
        assert_eq!(status, 200, "{identity_raw}");
        assert_eq!(identity["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(identity["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(identity["coreIdentity"], runtime::daemon::core_identity());

        let unauthorized_caps = unix_http(
            &endpoint,
            "GET /v2/capabilities HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            unauthorized_caps.starts_with("HTTP/1.1 401"),
            "{unauthorized_caps}"
        );

        let authorized_caps = unix_http(
            &endpoint,
            &format!(
                "GET /v2/capabilities HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {OWNER_TOKEN}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let (status, caps) = parse_http_json(&authorized_caps);
        assert_eq!(status, 200, "{authorized_caps}");
        assert_eq!(caps["principal"], "owner");
        assert_eq!(caps["coreIdentity"], runtime::daemon::core_identity());
    }

    core.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn im_config_routes_redact_restore_and_verify_through_real_core() {
    let _lock = TEST_LOCK.lock().await;
    let directory = tempfile::tempdir().expect("tempdir");
    let workspace = directory.path().join("workspace");
    let user_dir = directory.path().join("user");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&user_dir).expect("create user dir");

    struct AgentDirReset;
    impl Drop for AgentDirReset {
        fn drop(&mut self) {
            set_agent_dir_override(None);
        }
    }
    set_agent_dir_override(Some(user_dir.clone()));
    let _reset = AgentDirReset;

    let mut config = test_config(&workspace, MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = user_dir.join("agents");
    let sessions = SessionManager::new(SessionStore::project(&workspace), config)
        .with_workspace_resource_options(WorkspaceResourceOptions::new(user_dir.clone()));
    let core = start_core(
        sessions,
        directory.path().join("grants.sqlite"),
        OWNER_TOKEN,
        true,
    )
    .await;
    let client = Client::builder().no_proxy().build().expect("HTTP client");
    wait_for_health(&client, &core.url).await;

    let base = core.url.clone();
    let config_path = user_dir.join("im.json");
    let backup_path = user_dir.join("im.json.bak");

    // All IM configuration routes require the owner bearer token and reject
    // browser-origin requests.
    for (method, path, body) in [
        (Method::GET, "/v2/im/config", None),
        (Method::PUT, "/v2/im/config", Some(sample_im_config())),
        (
            Method::POST,
            "/v2/im/config/save",
            Some(json!({
                "platform": "telegram",
                "values": {"TELEGRAM_BOT_TOKEN": "short-secret-value"}
            })),
        ),
        (
            Method::POST,
            "/v2/im/config/verify",
            Some(json!({
                "platform": "telegram",
                "values": {"TELEGRAM_BOT_TOKEN": "short-secret-value"}
            })),
        ),
    ] {
        let mut request = client.request(method.clone(), format!("{base}{path}"));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request.send().await.expect("unauthenticated IM request");
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let mut request = client.request(method.clone(), format!("{base}{path}"));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .bearer_auth("wrong-owner-token")
            .send()
            .await
            .expect("wrong owner IM request");
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let mut request = client.request(method.clone(), format!("{base}{path}"));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .bearer_auth(OWNER_TOKEN)
            .header(reqwest::header::ORIGIN, "https://example.test")
            .send()
            .await
            .expect("browser-origin IM request");
        let body = assert_http_error(response, StatusCode::FORBIDDEN, "origin_forbidden").await;
        assert_eq!(
            body["error"]["message"],
            "Browser-origin requests are not permitted"
        );
    }

    // Missing configuration is reported without creating a file.
    let response = client
        .get(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("GET missing IM config");
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_store(&response);
    let missing: Value = response.json().await.expect("missing config JSON");
    assert_eq!(missing["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(missing["path"], config_path.display().to_string());
    assert_eq!(missing["exists"], false);
    assert_eq!(missing["config"], Value::Null);
    assert_eq!(missing["redacted"], true);
    assert_eq!(missing["managed"], true);
    assert!(!config_path.exists());

    // A redacted placeholder cannot be saved without an existing credential.
    let mut unresolved = sample_im_config();
    unresolved["server"]["token"] = json!(REDACTED);
    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .json(&unresolved)
        .send()
        .await
        .expect("PUT unresolved redacted config");
    let body = assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_config_invalid",
    )
    .await;
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("server.token")
    );
    assert!(!config_path.exists());

    // Create the configuration; secrets are written to disk but redacted in
    // the response.
    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"config": sample_im_config()}))
        .send()
        .await
        .expect("PUT create IM config");
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_store(&response);
    let created: Value = response.json().await.expect("create JSON");
    assert_eq!(created["saved"], true);
    assert_eq!(created["created"], true);
    assert_eq!(created["backup"], Value::Null);
    assert_eq!(created["reloaded"], true);
    assert_eq!(created["redacted"], true);
    assert_eq!(created["config"]["server"]["token"], REDACTED);
    assert_eq!(
        created["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        REDACTED
    );
    assert_eq!(
        created["config"]["channels"][0]["env"]["TELEGRAM_API_BASE"],
        REDACTED
    );
    let encoded = created.to_string();
    assert!(!encoded.contains("server-secret-token"));
    assert!(!encoded.contains("old-telegram-secret-token"));
    let on_disk: Value = serde_json::from_slice(&fs::read(&config_path).expect("read im.json"))
        .expect("decode im.json");
    assert_eq!(on_disk["server"]["token"], "server-secret-token");
    assert_eq!(
        on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        "123456789:old-telegram-secret-token"
    );
    assert_eq!(
        on_disk["channels"][0]["env"]["TELEGRAM_API_BASE"],
        "http://127.0.0.1:1"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&config_path)
            .expect("im.json metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "saved IM config must remain private");
    }

    // Reading after create redacts secrets.
    let response = client
        .get(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("GET redacted IM config");
    assert_eq!(response.status(), StatusCode::OK);
    let read: Value = response.json().await.expect("redacted config JSON");
    assert_eq!(read["exists"], true);
    assert_eq!(read["config"]["server"]["token"], REDACTED);
    assert_eq!(
        read["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        REDACTED
    );
    let encoded = read.to_string();
    assert!(!encoded.contains("server-secret-token"));
    assert!(!encoded.contains("old-telegram-secret-token"));

    // Sending the redacted document back restores existing credentials and
    // keeps a private backup.
    let mut update = read["config"].clone();
    update["owners"]
        .as_array_mut()
        .expect("owners array")
        .push(json!("telegram:43"));
    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .json(&update)
        .send()
        .await
        .expect("PUT redacted update");
    assert_eq!(response.status(), StatusCode::OK);
    let saved: Value = response.json().await.expect("update JSON");
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["created"], false);
    assert_eq!(saved["reloaded"], true);
    assert_eq!(saved["backup"], backup_path.display().to_string());
    assert_eq!(saved["config"]["server"]["token"], REDACTED);
    let encoded = saved.to_string();
    assert!(!encoded.contains("server-secret-token"));
    assert!(!encoded.contains("old-telegram-secret-token"));
    let backup: Value =
        serde_json::from_slice(&fs::read(&backup_path).expect("read backup")).expect("backup JSON");
    assert_eq!(backup["owners"], json!(["telegram:42"]));
    assert_eq!(backup["server"]["token"], "server-secret-token");
    let on_disk: Value = serde_json::from_slice(&fs::read(&config_path).expect("read im.json"))
        .expect("decode im.json");
    assert_eq!(on_disk["owners"], json!(["telegram:42", "telegram:43"]));
    assert_eq!(on_disk["server"]["token"], "server-secret-token");
    assert_eq!(
        on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        "123456789:old-telegram-secret-token"
    );

    // A newly supplied credential replaces the saved one without being echoed.
    let mut with_new_secret = saved["config"].clone();
    with_new_secret["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] = json!(VALID_TELEGRAM_TOKEN);
    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .json(&with_new_secret)
        .send()
        .await
        .expect("PUT new secret");
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Value = response.json().await.expect("new secret JSON");
    assert_eq!(
        updated["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        REDACTED
    );
    assert!(!updated.to_string().contains(VALID_TELEGRAM_TOKEN));
    let on_disk: Value = serde_json::from_slice(&fs::read(&config_path).expect("read im.json"))
        .expect("decode im.json");
    assert_eq!(
        on_disk["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        VALID_TELEGRAM_TOKEN
    );

    // Invalid updates return structured errors without echoing secrets or
    // changing the file.
    let original_bytes = fs::read(&config_path).expect("read original im.json");
    let mut invalid = sample_im_config();
    invalid["owners"] = json!([]);
    invalid["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"] = json!("leaked-secret-value");
    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .json(&invalid)
        .send()
        .await
        .expect("PUT invalid config");
    let body = assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_config_invalid",
    )
    .await;
    let encoded = body.to_string();
    assert!(!encoded.contains("leaked-secret-value"));
    assert!(!encoded.contains("server-secret-token"));
    assert!(!encoded.contains(VALID_TELEGRAM_TOKEN));
    assert_eq!(
        fs::read(&config_path).expect("read unchanged im.json"),
        original_bytes
    );

    let response = client
        .put(format!("{base}/v2/im/config"))
        .bearer_auth(OWNER_TOKEN)
        .body("{not json")
        .send()
        .await
        .expect("PUT malformed JSON");
    assert_http_error(response, StatusCode::BAD_REQUEST, "request_invalid").await;

    // Save route validation errors do not write the file or echo credentials.
    let response = client
        .post(format!("{base}/v2/im/config/save"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"values": {"TELEGRAM_BOT_TOKEN": "short-secret-value"}}))
        .send()
        .await
        .expect("save without platform");
    let body =
        assert_http_error(response, StatusCode::BAD_REQUEST, "im_platform_unsupported").await;
    assert!(!body.to_string().contains("short-secret-value"));

    let response = client
        .post(format!("{base}/v2/im/config/save"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "unknown",
            "values": {"SECRET": "unknown-platform-secret"}
        }))
        .send()
        .await
        .expect("save unsupported platform");
    let body =
        assert_http_error(response, StatusCode::BAD_REQUEST, "im_platform_unsupported").await;
    assert!(!body.to_string().contains("unknown-platform-secret"));

    let response = client
        .post(format!("{base}/v2/im/config/save"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {"TELEGRAM_BOT_TOKEN": "short-secret-value"}
        }))
        .send()
        .await
        .expect("save invalid credentials");
    let body = assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_credentials_invalid",
    )
    .await;
    assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
    assert_eq!(body["error"]["platform"], "telegram");
    assert!(!body.to_string().contains("short-secret-value"));
    assert_eq!(
        fs::read(&config_path).expect("read unchanged im.json"),
        original_bytes
    );

    // Saving a channel writes managed env values and redacts the response.
    let response = client
        .post(format!("{base}/v2/im/config/save"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {"TELEGRAM_BOT_TOKEN": SAVED_TELEGRAM_TOKEN},
            "owners": ["telegram:44"]
        }))
        .send()
        .await
        .expect("save telegram channel");
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_store(&response);
    let saved: Value = response.json().await.expect("save JSON");
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["created"], false);
    assert_eq!(saved["reloaded"], true);
    assert_eq!(
        saved["config"]["channels"][0]["env"]["TELEGRAM_BOT_TOKEN"],
        REDACTED
    );
    assert!(!saved.to_string().contains(SAVED_TELEGRAM_TOKEN));
    let on_disk: Value = serde_json::from_slice(&fs::read(&config_path).expect("read im.json"))
        .expect("decode im.json");
    let channel = &on_disk["channels"][0];
    assert_eq!(channel["name"], "telegram");
    assert_eq!(channel["adapter"], "telegram");
    assert_eq!(channel["managed"], true);
    assert_eq!(channel["enabled"], true);
    assert_eq!(channel["env"]["TELEGRAM_BOT_TOKEN"], SAVED_TELEGRAM_TOKEN);
    assert_eq!(channel["env"]["TELEGRAM_API_BASE"], "http://127.0.0.1:1");
    assert_eq!(
        on_disk["owners"],
        json!(["telegram:42", "telegram:43", "telegram:44"])
    );

    // Verify route validation errors do not echo supplied credentials.
    let supplied_secret = "short-secret-value";
    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {"TELEGRAM_BOT_TOKEN": supplied_secret}
        }))
        .send()
        .await
        .expect("verify invalid token shape");
    let body = assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_credentials_invalid",
    )
    .await;
    assert_eq!(body["error"]["focus"], "TELEGRAM_BOT_TOKEN");
    assert_eq!(body["error"]["platform"], "telegram");
    assert!(!body.to_string().contains(supplied_secret));

    let unknown_secret = "unknown-platform-secret";
    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "unknown",
            "values": {"SECRET": unknown_secret}
        }))
        .send()
        .await
        .expect("verify unsupported platform");
    let body =
        assert_http_error(response, StatusCode::BAD_REQUEST, "im_platform_unsupported").await;
    assert!(!body.to_string().contains(unknown_secret));

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": "not-an-object"
        }))
        .send()
        .await
        .expect("verify invalid values shape");
    assert_http_error(
        response,
        StatusCode::BAD_REQUEST,
        "im_verify_request_invalid",
    )
    .await;

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"channel": "missing"}))
        .send()
        .await
        .expect("verify missing channel");
    assert_http_error(response, StatusCode::NOT_FOUND, "im_channel_not_found").await;

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {"TELEGRAM_BOT_TOKEN": REDACTED}
        }))
        .send()
        .await
        .expect("verify unresolved redacted token");
    assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_credentials_invalid",
    )
    .await;

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .body("{not json")
        .send()
        .await
        .expect("verify malformed JSON");
    assert_http_error(response, StatusCode::BAD_REQUEST, "request_invalid").await;

    // A loopback mock Telegram API verifies supplied credentials and saved
    // channels whose redacted placeholders are restored by the Core.
    let mock_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind mock Telegram API");
    let mock_url = format!(
        "http://{}",
        mock_listener.local_addr().expect("mock address")
    );
    let mock_app = axum::Router::new().fallback(mock_telegram_api);
    let mock_task = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {
                "TELEGRAM_BOT_TOKEN": VALID_TELEGRAM_TOKEN,
                "TELEGRAM_API_BASE": mock_url
            }
        }))
        .send()
        .await
        .expect("verify supplied credentials");
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_store(&response);
    let verified: Value = response.json().await.expect("verify JSON");
    assert_eq!(verified["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["platform"], "telegram");
    assert_eq!(verified["botName"], "@mock_bot");
    assert_eq!(verified["identity"], "@mock_bot");
    assert_eq!(verified["telegramUsername"], "mock_bot");
    assert_eq!(verified["summary"], "Verified @mock_bot");
    assert_eq!(verified["learned"], json!({}));
    assert!(!verified.to_string().contains(VALID_TELEGRAM_TOKEN));

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "channel": "telegram",
            "values": {
                "TELEGRAM_BOT_TOKEN": REDACTED,
                "TELEGRAM_API_BASE": mock_url
            }
        }))
        .send()
        .await
        .expect("verify saved channel");
    assert_eq!(response.status(), StatusCode::OK);
    let verified: Value = response.json().await.expect("saved verify JSON");
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["identity"], "@mock_bot");
    assert!(!verified.to_string().contains(SAVED_TELEGRAM_TOKEN));

    let response = client
        .post(format!("{base}/v2/im/config/verify"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "platform": "telegram",
            "values": {
                "TELEGRAM_BOT_TOKEN": VALID_TELEGRAM_TOKEN,
                "TELEGRAM_API_BASE": "http://127.0.0.1:1"
            }
        }))
        .send()
        .await
        .expect("verify unreachable API");
    let body = assert_http_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "im_verify_failed",
    )
    .await;
    assert_eq!(body["error"]["platform"], "telegram");
    assert!(!body.to_string().contains(VALID_TELEGRAM_TOKEN));

    mock_task.abort();
    let _ = mock_task.await;
    core.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_package_routes_map_errors_and_enforce_owner_auth_on_real_core() {
    let _lock = TEST_LOCK.lock().await;
    let directory = tempfile::tempdir().expect("tempdir");
    let workspace = directory.path().join("workspace");
    let user_dir = directory.path().join("user");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&user_dir).expect("create user dir");
    let mut config = test_config(&workspace, MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = user_dir.join("agents");
    let sessions = SessionManager::new(SessionStore::project(&workspace), config)
        .with_workspace_resource_options(WorkspaceResourceOptions::new(user_dir.clone()));
    let core = start_core(
        sessions,
        directory.path().join("grants.sqlite"),
        OWNER_TOKEN,
        false,
    )
    .await;
    let client = Client::builder().no_proxy().build().expect("HTTP client");
    wait_for_health(&client, &core.url).await;
    let base = core.url.clone();

    let source = workspace.join("source-errors");
    write_test_plugin(
        &source,
        "http-error-demo",
        "0.1.0",
        json!({"tools": [], "session": "none"}),
    );
    let source_text = source.to_string_lossy().into_owned();

    // Package management routes require the owner bearer token.
    for (method, path, body) in [
        (
            Method::POST,
            "/v2/plugins/install",
            Some(json!({"source": source_text})),
        ),
        (
            Method::POST,
            "/v2/plugins/add",
            Some(json!({"source": source_text})),
        ),
        (
            Method::POST,
            "/v2/plugins/update",
            Some(json!({"id": "http-error-demo"})),
        ),
        (Method::POST, "/v2/plugins/http-error-demo/remove", None),
        (Method::POST, "/v2/plugins/http-error-demo/trust", None),
    ] {
        let mut request = client.request(method.clone(), format!("{base}{path}"));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .expect("unauthenticated package request");
        let error_body =
            assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
        assert_eq!(
            error_body["error"]["message"],
            "A valid owner bearer token is required"
        );

        let mut request = client.request(method.clone(), format!("{base}{path}"));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request
            .bearer_auth("wrong-owner-token")
            .send()
            .await
            .expect("wrong owner package request");
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    }

    // Malformed and unsupported package requests map to structured HTTP errors.
    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .body("{not json")
        .send()
        .await
        .expect("invalid JSON install");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("empty install");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": "relative/source"}))
        .send()
        .await
        .expect("relative source install");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

    let missing = workspace.join("missing-source");
    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": missing.to_string_lossy()}))
        .send()
        .await
        .expect("missing source install");
    assert_http_error(response, StatusCode::NOT_FOUND, "plugin_source_not_found").await;

    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": "http://example.com/plugin.vpkg"}))
        .send()
        .await
        .expect("unsupported source install");
    assert_http_error(
        response,
        StatusCode::BAD_REQUEST,
        "plugin_source_unsupported",
    )
    .await;

    let bad_manifest = workspace.join("bad-manifest");
    fs::create_dir_all(&bad_manifest).expect("create bad manifest dir");
    fs::write(bad_manifest.join("plugin.json"), "{not json").expect("write bad manifest");
    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": bad_manifest.to_string_lossy()}))
        .send()
        .await
        .expect("bad manifest install");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_manifest_invalid").await;

    let no_manifest = workspace.join("no-manifest");
    fs::create_dir_all(&no_manifest).expect("create manifestless dir");
    fs::write(no_manifest.join("README.md"), "# no manifest").expect("write readme");
    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": no_manifest.to_string_lossy()}))
        .send()
        .await
        .expect("manifestless install");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_package_invalid").await;

    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "source": source_text,
            "scope": "project",
            "workspace": "relative/workspace"
        }))
        .send()
        .await
        .expect("relative workspace install");
    assert_http_error(
        response,
        StatusCode::BAD_REQUEST,
        "plugin_workspace_invalid",
    )
    .await;

    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "source": source_text,
            "scope": "project",
            "workspace": ""
        }))
        .send()
        .await
        .expect("empty workspace install");
    assert_http_error(
        response,
        StatusCode::BAD_REQUEST,
        "plugin_workspace_invalid",
    )
    .await;

    let response = client
        .post(format!("{base}/v2/plugins/bad.id/remove"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("invalid plugin id remove");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_id_invalid").await;

    let response = client
        .post(format!("{base}/v2/plugins/missing-plugin/remove"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("missing plugin remove");
    assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

    let response = client
        .post(format!("{base}/v2/plugins/missing-plugin/trust"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("missing plugin trust");
    assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

    let response = client
        .post(format!("{base}/v2/plugins/update"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"id": "missing-plugin"}))
        .send()
        .await
        .expect("missing plugin update");
    assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

    let response = client
        .post(format!("{base}/v2/plugins/update"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"id": "bad.id"}))
        .send()
        .await
        .expect("invalid plugin id update");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_id_invalid").await;

    let response = client
        .post(format!("{base}/v2/plugins/update"))
        .bearer_auth(OWNER_TOKEN)
        .body("{not json")
        .send()
        .await
        .expect("invalid JSON update");
    assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

    // Permission-changing updates require explicit approval and leave the
    // installed package unchanged when rejected.
    let response = client
        .post(format!("{base}/v2/plugins/install"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"source": source_text}))
        .send()
        .await
        .expect("valid install");
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_store(&response);
    let installed: Value = response.json().await.expect("install JSON");
    assert_eq!(installed["id"], "http-error-demo");
    assert_eq!(installed["version"], "0.1.0");
    assert_eq!(installed["scope"], "global");
    assert!(
        user_dir
            .join("plugins/http-error-demo/plugin.json")
            .is_file()
    );

    write_test_plugin(
        &source,
        "http-error-demo",
        "0.2.0",
        json!({"tools": [], "session": "none", "exec": true}),
    );
    let response = client
        .post(format!("{base}/v2/plugins/update"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({"id": "http-error-demo"}))
        .send()
        .await
        .expect("permission changing update");
    let body = assert_http_error(
        response,
        StatusCode::CONFLICT,
        "plugin_permission_approval_required",
    )
    .await;
    assert_eq!(body["error"]["details"]["id"], "http-error-demo");
    assert_eq!(body["error"]["details"]["permissions"]["exec"], true);
    let installed_manifest: Value = serde_json::from_slice(
        &fs::read(user_dir.join("plugins/http-error-demo/plugin.json"))
            .expect("read installed manifest"),
    )
    .expect("decode installed manifest");
    assert_eq!(installed_manifest["version"], "0.1.0");

    let response = client
        .post(format!("{base}/v2/plugins/update"))
        .bearer_auth(OWNER_TOKEN)
        .json(&json!({
            "id": "http-error-demo",
            "approvePermissions": true
        }))
        .send()
        .await
        .expect("approved update");
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Value = response.json().await.expect("update JSON");
    assert_eq!(updated["updated"][0]["id"], "http-error-demo");
    assert_eq!(updated["updated"][0]["version"], "0.2.0");

    let response = client
        .post(format!("{base}/v2/plugins/http-error-demo/remove"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("remove plugin");
    assert_eq!(response.status(), StatusCode::OK);
    let removed: Value = response.json().await.expect("remove JSON");
    assert_eq!(removed["id"], "http-error-demo");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["scope"], "global");
    assert!(!user_dir.join("plugins/http-error-demo").exists());

    let response = client
        .post(format!("{base}/v2/plugins/http-error-demo/remove"))
        .bearer_auth(OWNER_TOKEN)
        .send()
        .await
        .expect("remove missing plugin again");
    assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

    core.stop().await;
}
