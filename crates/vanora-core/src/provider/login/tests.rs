use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

use crate::CancellationToken;

use super::support::CallbackServer;
use super::{
    LoginAuthType, LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, perform_login,
};

fn interaction(answers: Vec<&str>, notices: Arc<Mutex<Vec<LoginNotice>>>) -> LoginInteraction {
    let answers = Arc::new(Mutex::new(VecDeque::from(
        answers.into_iter().map(str::to_owned).collect::<Vec<_>>(),
    )));
    let prompts = answers.clone();
    LoginInteraction::new(
        CancellationToken::new(),
        move |_prompt: LoginPrompt| {
            let answer = prompts
                .lock()
                .expect("answer queue is not poisoned")
                .pop_front()
                .unwrap_or_default();
            std::future::ready(Ok(answer))
        },
        move |notice| {
            notices
                .lock()
                .expect("notice list is not poisoned")
                .push(notice);
        },
    )
}

fn quiet_interaction() -> LoginInteraction {
    interaction(Vec::new(), Arc::new(Mutex::new(Vec::new())))
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("login-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).expect("create test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_auth_path(directory: &TestDir) -> std::path::PathBuf {
    directory.path().join("auth.json")
}

#[test]
fn provider_references_match_ids_names_and_unique_prefixes() {
    assert_eq!(super::match_login_provider("openai"), vec!["openai"]);
    assert_eq!(super::match_login_provider("OpenAI"), vec!["openai"]);
    assert!(super::match_login_provider("open").contains(&"openai"));
    assert!(super::match_login_provider("open").contains(&"openrouter"));
    assert_eq!(
        super::match_login_provider("Kimi For Coding"),
        vec!["kimi-coding"]
    );
    assert!(super::match_login_provider("does-not-exist").is_empty());
}

#[tokio::test]
async fn api_key_login_writes_expected_shape_and_preserves_other_entries() {
    let directory = TestDir::new();
    let path = temp_auth_path(&directory);
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "anthropic": {"type": "oauth", "access": "old", "refresh": "old", "expires": 1}
        }))
        .expect("serialize auth file"),
    )
    .expect("write auth file");

    let outcome = perform_login(
        "openai",
        LoginAuthType::ApiKey,
        &interaction(vec!["sk-test"], Arc::new(Mutex::new(Vec::new()))),
        &LoginOptions {
            auth_path: Some(path.clone()),
            ..LoginOptions::default()
        },
    )
    .await
    .expect("API-key login succeeds");

    assert_eq!(outcome.provider_id, "openai");
    assert_eq!(outcome.auth_type, LoginAuthType::ApiKey);
    let data: Value = serde_json::from_slice(&std::fs::read(&path).expect("read auth file"))
        .expect("parse auth file");
    assert_eq!(
        data.get("openai"),
        Some(&json!({"type": "api_key", "key": "sk-test"}))
    );
    assert_eq!(
        data.get("anthropic"),
        Some(&json!({"type": "oauth", "access": "old", "refresh": "old", "expires": 1}))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("stat auth file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn empty_api_key_cancels_without_changing_the_auth_file() {
    let directory = TestDir::new();
    let path = temp_auth_path(&directory);
    let original = serde_json::to_vec_pretty(&json!({
        "openai": {"type": "api_key", "key": "existing"}
    }))
    .expect("serialize auth file");
    std::fs::write(&path, &original).expect("write auth file");

    let error = perform_login(
        "openai",
        LoginAuthType::ApiKey,
        &interaction(vec!["   "], Arc::new(Mutex::new(Vec::new()))),
        &LoginOptions {
            auth_path: Some(path.clone()),
            ..LoginOptions::default()
        },
    )
    .await
    .expect_err("empty input cancels");
    assert!(error.to_string().contains("Login cancelled"));
    assert_eq!(std::fs::read(&path).expect("read auth file"), original);
}

#[tokio::test]
async fn anthropic_exchange_uses_json_and_builds_pi_credential() {
    let (token_url, request) = one_shot_json_server(
        200,
        r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600}"#.to_owned(),
    )
    .await;
    let credential = super::anthropic::exchange_code(
        &token_url,
        "code-1",
        "state-1",
        "verifier-1",
        "http://localhost:53692/callback",
        &quiet_interaction(),
    )
    .await
    .expect("token exchange succeeds");
    let request = request.await.expect("server task completes");

    assert_eq!(credential["type"], "oauth");
    assert_eq!(credential["access"], "access-1");
    assert_eq!(credential["refresh"], "refresh-1");
    let expires = credential["expires"]
        .as_u64()
        .expect("expiry is an integer");
    let now = super::support::now_millis().expect("read clock") as u64;
    assert!(expires > now);
    let body: Value = serde_json::from_str(&request).expect("request body is JSON");
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], "code-1");
    assert_eq!(body["state"], "state-1");
    assert_eq!(body["code_verifier"], "verifier-1");
    assert_eq!(body["redirect_uri"], "http://localhost:53692/callback");
}

#[tokio::test]
async fn openai_codex_exchange_stores_the_jwt_account_id() {
    let payload = json!({
        "https://api.openai.com/auth": {"chatgpt_account_id": "acct-123"}
    });
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("serialize claims"));
    let access = format!("header.{payload}.signature");
    let (token_url, request) = one_shot_json_server(
        200,
        format!(r#"{{"access_token":"{access}","refresh_token":"refresh-2","expires_in":3600}}"#),
    )
    .await;
    let credential = super::openai_codex::exchange_code(
        &token_url,
        "code-2",
        "verifier-2",
        "https://auth.openai.com/deviceauth/callback",
        &quiet_interaction(),
    )
    .await
    .expect("token exchange succeeds");
    let request = request.await.expect("server task completes");

    assert_eq!(credential["accountId"], "acct-123");
    assert_eq!(credential["access"], access);
    assert!(request.contains("grant_type=authorization_code"));
    assert!(request.contains("code_verifier=verifier-2"));
}

#[tokio::test]
async fn openrouter_exchange_returns_a_permanent_key_and_no_refresh_token() {
    let (token_url, request) =
        one_shot_json_server(200, r#"{"key":"sk-or-permanent"}"#.to_owned()).await;
    let credential =
        super::openrouter::exchange_code(&token_url, "code-3", "verifier-3", &quiet_interaction())
            .await
            .expect("key exchange succeeds");
    let request = request.await.expect("server task completes");

    assert_eq!(credential["type"], "oauth");
    assert_eq!(credential["access"], "sk-or-permanent");
    assert_eq!(credential["refresh"], "");
    assert_eq!(credential["expires"], 9_007_199_254_740_991_u64);
    assert!(request.contains("\"code_verifier\":\"verifier-3\""));
}

#[tokio::test]
async fn token_exchange_errors_keep_the_auth_file_untouched_and_omit_tokens() {
    let directory = TestDir::new();
    let path = temp_auth_path(&directory);
    let original = serde_json::to_vec_pretty(&json!({
        "anthropic": {"type": "oauth", "access": "keep", "refresh": "keep", "expires": 1}
    }))
    .expect("serialize auth file");
    std::fs::write(&path, &original).expect("write auth file");

    let (token_url, _) = one_shot_json_server(
        400,
        r#"{"error":"invalid_grant","error_description":"authorization code rejected"}"#.to_owned(),
    )
    .await;
    let error = super::anthropic::exchange_code(
        &token_url,
        "secret-code",
        "state",
        "secret-verifier",
        "http://localhost:53692/callback",
        &quiet_interaction(),
    )
    .await
    .expect_err("400 response is an error");
    let message = error.to_string();
    assert!(message.contains("invalid_grant"));
    assert!(message.contains("authorization code rejected"));
    assert!(!message.contains("secret-code"));
    assert!(!message.contains("secret-verifier"));
    assert_eq!(std::fs::read(&path).expect("read auth file"), original);
}

#[tokio::test]
async fn callback_server_accepts_matching_state_and_rejects_mismatches() {
    let mut server = CallbackServer::start(
        "127.0.0.1",
        0,
        "/callback",
        None,
        Some("expected-state".to_owned()),
        Duration::from_secs(5),
    )
    .await
    .expect("bind callback server");
    let address = server
        .redirect_uri
        .strip_prefix("http://")
        .expect("redirect URI is http")
        .split('/')
        .next()
        .expect("redirect URI has an authority")
        .to_owned();
    let response =
        send_callback_request(&address, "/callback?code=right&state=expected-state").await;
    assert!(response.starts_with("HTTP/1.1 200 "));
    assert!(response.contains("<title>Authentication successful · Vanora</title>"));
    assert!(response.contains("data:image/webp;base64,"));
    assert!(!response.contains("expected-state"));
    let code = server.wait().await.expect("matching callback completes");
    assert_eq!(code.code, "right");

    let mut server = CallbackServer::start(
        "127.0.0.1",
        0,
        "/callback",
        None,
        Some("expected-state".to_owned()),
        Duration::from_millis(300),
    )
    .await
    .expect("bind callback server");
    let address = server
        .redirect_uri
        .strip_prefix("http://")
        .expect("redirect URI is http")
        .split('/')
        .next()
        .expect("redirect URI has an authority")
        .to_owned();
    let response = send_callback_request(&address, "/callback?code=wrong&state=other").await;
    assert!(response.starts_with("HTTP/1.1 400 "));
    assert!(response.contains("<title>Authentication failed · Vanora</title>"));
    assert!(response.contains("OAuth state mismatch."));
    let error = server.wait().await.expect_err("mismatched state times out");
    assert!(error.to_string().contains("timed out"));
}

async fn send_callback_request(address: &str, target: &str) -> String {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("connect to callback server");
    let request = format!("GET {target} HTTP/1.1\r\nhost: localhost\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write callback request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read callback response");
    String::from_utf8(response).expect("callback response is UTF-8")
}

async fn one_shot_json_server(status: u16, body: String) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake token server");
    let address = listener.local_addr().expect("read fake server address");
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept token request");
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let count = stream.read(&mut chunk).await.expect("read token request");
            if count == 0 {
                break None;
            }
            buffer.extend_from_slice(&chunk[..count]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break Some(position);
            }
        };
        let Some(header_end) = header_end else {
            return String::new();
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let count = stream.read(&mut chunk).await.expect("read token body");
            if count == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..count]);
        }
        let request_body = buffer
            .get(body_start..body_start + content_length)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let response = format!(
            "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            if (200..300).contains(&status) {
                "OK"
            } else {
                "Error"
            },
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write token response");
        stream.shutdown().await.expect("close token response");
        request_body
    });
    (format!("http://{address}/token"), task)
}
