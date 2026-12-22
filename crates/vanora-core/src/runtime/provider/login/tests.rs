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

use crate::runtime::CancellationToken;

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

#[tokio::test]
async fn an_inflight_device_poll_expires_without_waiting_for_the_server() {
    let login = quiet_interaction();
    let poll = super::support::poll_device::<(), _, _>(
        &login,
        None,
        Some(1.0),
        false,
        "login expired",
        std::future::pending,
    );
    let error = tokio::time::timeout(Duration::from_secs(5), poll)
        .await
        .expect("the device deadline stops a stalled poll")
        .unwrap_err();
    assert_eq!(error.to_string(), "login expired");
}

#[tokio::test]
async fn an_oversized_oauth_response_without_a_content_length_is_rejected_before_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        stream
            .write_all(&vec![b' '; 1024 * 1024 + 1])
            .await
            .unwrap();
        stream
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{address}/token");
    let cancel = CancellationToken::new();
    let response = super::support::get_json(&client, &url, &[], &cancel);
    let error = tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .expect("the client enforces its limit while the server is still connected")
        .unwrap_err();
    assert!(error.to_string().contains("exceeds 1 MiB"));
    drop(server.await.unwrap());
}

#[tokio::test]
async fn device_poll_rejects_unrepresentable_expiry_before_polling() {
    let result = super::support::poll_device::<(), _, _>(
        &quiet_interaction(),
        None,
        Some(f64::MAX),
        false,
        "login expired",
        std::future::pending,
    )
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("expiry is out of range")
    );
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

#[test]
fn provider_status_reports_oauth_expiry_and_unusable_stored_credentials() {
    let now = crate::runtime::provider::credentials::now_millis().expect("read clock") as u64;
    let anthropic_window =
        crate::runtime::provider::credentials::oauth_refresh_window_ms("anthropic") as u64;
    let vanora_window =
        crate::runtime::provider::credentials::oauth_refresh_window_ms("vanora") as u64;
    let fresh_expiry = now + anthropic_window + 60_000;
    let inside_expiry = now + anthropic_window / 2;
    let past_expiry = now.saturating_sub(60_000);
    let cases = [
        (
            "fresh",
            json!({"type": "oauth", "access": "token", "expires": fresh_expiry}),
            Some(false),
            Some(fresh_expiry),
        ),
        (
            "inside window",
            json!({"type": "oauth", "access": "token", "expires": inside_expiry}),
            Some(true),
            Some(inside_expiry),
        ),
        (
            "expired",
            json!({"type": "oauth", "access": "token", "expires": past_expiry}),
            Some(true),
            Some(past_expiry),
        ),
        (
            "missing access",
            json!({"type": "oauth", "expires": fresh_expiry}),
            Some(true),
            Some(fresh_expiry),
        ),
        (
            "invalid expiry",
            json!({"type": "oauth", "access": "token", "expires": "soon"}),
            Some(true),
            None,
        ),
    ];
    for (name, credential, expired, expires_at_ms) in cases {
        let status = super::provider_status("anthropic", &[], Some(&credential))
            .unwrap_or_else(|| panic!("{name}: stored OAuth credential must stay visible"));
        assert_eq!(status.auth_type, LoginAuthType::OAuth, "{name}");
        assert_eq!(status.source, "stored credential", "{name}");
        assert_eq!(status.expired, expired, "{name}");
        assert_eq!(status.expires_at_ms, expires_at_ms, "{name}");
    }

    // Vanora's shorter refresh window keeps a token that is inside
    // the common window fresh for this provider.
    assert!(vanora_window < anthropic_window);
    let vanora = super::provider_status(
        "vanora",
        &[],
        Some(&json!({"type": "oauth", "access": "token", "expires": now + vanora_window * 2})),
    )
    .expect("stored Vanora credential");
    assert_eq!(vanora.expired, Some(false));

    let api_key = super::provider_status(
        "anthropic",
        &[],
        Some(&json!({"type": "api_key", "key": "sk"})),
    )
    .expect("stored API key");
    assert_eq!(api_key.auth_type, LoginAuthType::ApiKey);
    assert_eq!(api_key.expired, None);
    assert_eq!(api_key.expires_at_ms, None);

    assert!(super::provider_status("anthropic", &[], Some(&json!({"type": "unknown"}))).is_none());
    assert!(super::provider_status("anthropic", &[], Some(&json!("not an object"))).is_none());
    assert!(super::provider_status("anthropic", &[], None).is_none());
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

// A local router permits an empty key, but a plain OpenAI model list cannot
// safely be used for router discovery and must not replace a working login.
#[tokio::test]
async fn llama_cpp_saves_a_keyless_router_only_after_validation() -> anyhow::Result<()> {
    let directory = TestDir::new();
    let path = temp_auth_path(&directory);
    let options = LoginOptions {
        auth_path: Some(path.clone()),
        ..Default::default()
    };
    let mut saved = None;
    for (payload, valid) in [
        (
            json!({"data": [{"id": "local", "status": {"value": "loaded"}}]}),
            true,
        ),
        (json!({"data": [{"id": "local"}]}), false),
    ] {
        let (root, server) = one_shot_json_server(200, payload.to_string()).await;
        let endpoint = format!("{root}/v1/");
        let result = perform_login(
            "llama.cpp",
            LoginAuthType::ApiKey,
            &interaction(vec![&endpoint, ""], Arc::new(Mutex::new(Vec::new()))),
            &options,
        )
        .await;
        assert_eq!(result.is_ok(), valid, "{result:?}");
        server.await?;
        let data: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if valid {
            saved = Some(json!({"type": "api_key", "env": {"LLAMA_BASE_URL": root}}));
        }
        assert_eq!(data.get("llama.cpp"), saved.as_ref());
    }
    Ok(())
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

const VANORA_DEVICE_AUTHORIZATION: &str = r#"{
    "device_code":"device-secret",
    "user_code":"TEST-CODE",
    "verification_uri":"https://auth.vanora.dev/realms/vanora/device",
    "expires_in":60,
    "interval":1
}"#;

#[tokio::test]
async fn vanora_device_login_polls_until_approved_and_returns_oauth_credentials() {
    let (device_url, device_request) =
        one_shot_json_server(200, VANORA_DEVICE_AUTHORIZATION.to_owned()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://{}/token", listener.local_addr().unwrap());
    let token_requests = tokio::spawn(async move {
        let pending =
            serve_json_response(&listener, 400, r#"{"error":"authorization_pending"}"#).await;
        let approved = serve_json_response(
            &listener,
            200,
            r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600}"#,
        )
        .await;
        [pending, approved]
    });
    let notices = Arc::new(Mutex::new(Vec::new()));
    let login = interaction(Vec::new(), notices.clone());
    let credential = super::vanora_api::device_code_login(&device_url, &token_url, &login)
        .await
        .expect("device login succeeds after approval");

    let device_request = device_request.await.unwrap();
    assert!(device_request.contains("client_id=vanora-agent"));
    assert!(device_request.contains("scope=openid+offline_access"));
    for token_request in token_requests.await.unwrap() {
        assert!(token_request.contains("client_id=vanora-agent"));
        assert!(
            token_request
                .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
        );
        assert!(token_request.contains("device_code=device-secret"));
    }
    assert!(matches!(
        notices.lock().unwrap().as_slice(),
        [LoginNotice::DeviceCode {
            user_code,
            verification_uri,
            expires_in_seconds: Some(60),
        }] if user_code == "TEST-CODE"
            && verification_uri == "https://auth.vanora.dev/realms/vanora/device"
    ));
    assert_eq!(credential["type"], "oauth");
    assert_eq!(credential["access"], "access-1");
    assert_eq!(credential["refresh"], "refresh-1");
    assert!(credential["expires"].as_u64().unwrap() > super::support::now_millis().unwrap() as u64);
}

#[tokio::test]
async fn vanora_device_login_stops_when_authorization_is_denied_or_expired() {
    for (error, message) in [
        (
            "access_denied",
            "Vanora API device authorization was denied",
        ),
        ("expired_token", "Vanora API device code expired"),
    ] {
        let (device_url, device_request) =
            one_shot_json_server(200, VANORA_DEVICE_AUTHORIZATION.to_owned()).await;
        let (token_url, token_request) =
            one_shot_json_server(400, json!({"error": error}).to_string()).await;
        let result =
            super::vanora_api::device_code_login(&device_url, &token_url, &quiet_interaction())
                .await;
        assert_eq!(result.unwrap_err().to_string(), message);
        device_request.await.unwrap();
        token_request.await.unwrap();
    }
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
    assert!(response.contains("OAuth state mismatch."));
    let error = server.wait().await.expect_err("mismatched state times out");
    assert!(error.to_string().contains("timed out"));
}

#[test]
fn anthropic_manual_auth_requires_non_empty_matching_state_and_independent_state_url() {
    let pkce = super::support::generate_pkce();
    let state = super::support::random_base64url(32);
    assert_ne!(state, pkce.verifier);
    let url = super::anthropic::authorization_url(
        &state,
        &pkce.challenge,
        "http://localhost:53692/callback",
    );
    assert!(url.contains(&format!("state={state}")));
    assert!(!url.contains(&pkce.verifier));

    let (code, returned_state) =
        super::anthropic::parse_manual_authorization(&format!("auth-code#{state}"), &state)
            .expect("matching code#state succeeds");
    assert_eq!(code, "auth-code");
    assert_eq!(returned_state, state);

    let (code, returned_state) = super::anthropic::parse_manual_authorization(
        &format!("http://localhost:53692/callback?code=url-code&state={state}"),
        &state,
    )
    .expect("matching redirect URL succeeds");
    assert_eq!(code, "url-code");
    assert_eq!(returned_state, state);

    assert!(
        super::anthropic::parse_manual_authorization("bare-code-without-state", &state).is_err()
    );
    assert!(super::anthropic::parse_manual_authorization("code#", &state).is_err());
    assert!(
        super::anthropic::parse_manual_authorization(
            "http://localhost:53692/callback?code=url-code&state=",
            &state
        )
        .is_err()
    );
    assert!(super::anthropic::parse_manual_authorization("code#wrong-state", &state).is_err());
    assert!(super::anthropic::parse_manual_authorization(&format!("#{state}"), &state).is_err());

    let state = "expected-csrf-state-token";

    // Radius
    assert_eq!(
        super::radius::parse_code(
            &format!("http://127.0.0.1:1456/oauth/callback?code=r-code&state={state}"),
            state
        )
        .expect("radius valid URL"),
        "r-code"
    );
    assert!(super::radius::parse_code("bare-code", state).is_err());
    assert!(
        super::radius::parse_code("http://127.0.0.1:1456/oauth/callback?code=r-code", state)
            .is_err()
    );
    assert!(
        super::radius::parse_code(
            "http://127.0.0.1:1456/oauth/callback?code=r-code&state=",
            state
        )
        .is_err()
    );
    assert!(
        super::radius::parse_code(
            "http://127.0.0.1:1456/oauth/callback?code=r-code&state=wrong",
            state
        )
        .is_err()
    );

    // OpenRouter
    assert_eq!(
        super::openrouter::parse_code(
            &format!("http://127.0.0.1:9999/oauth/callback/abc?code=or-code&state={state}"),
            state
        )
        .expect("openrouter valid URL"),
        "or-code"
    );
    assert!(super::openrouter::parse_code("bare-code", state).is_err());
    assert!(
        super::openrouter::parse_code(
            "http://127.0.0.1:9999/oauth/callback/abc?code=or-code",
            state
        )
        .is_err()
    );
    assert!(
        super::openrouter::parse_code(
            "http://127.0.0.1:9999/oauth/callback/abc?code=or-code&state=",
            state
        )
        .is_err()
    );
    assert!(
        super::openrouter::parse_code(
            "http://127.0.0.1:9999/oauth/callback/abc?code=or-code&state=wrong",
            state
        )
        .is_err()
    );

    // OpenAI Codex
    assert_eq!(
        super::openai_codex::parse_manual_callback(
            &format!("http://localhost:1455/auth/callback?code=cx-code&state={state}"),
            state
        )
        .expect("codex valid URL"),
        "cx-code"
    );
    assert!(super::openai_codex::parse_manual_callback("bare-code", state).is_err());
    assert!(
        super::openai_codex::parse_manual_callback(
            "http://localhost:1455/auth/callback?code=cx-code",
            state
        )
        .is_err()
    );
    assert!(
        super::openai_codex::parse_manual_callback(
            "http://localhost:1455/auth/callback?code=cx-code&state=",
            state
        )
        .is_err()
    );
    assert!(
        super::openai_codex::parse_manual_callback(
            "http://localhost:1455/auth/callback?code=cx-code&state=wrong",
            state
        )
        .is_err()
    );
}

#[tokio::test]
async fn localhost_callback_server_binds_dual_stack_and_rejects_ipv6_squatting() {
    let Ok(squatter) = TcpListener::bind(("::1", 0)).await else {
        // Host has IPv6 loopback disabled; nothing to squat.
        return;
    };
    let squatted_port = squatter.local_addr().expect("read squatter port").port();

    // Even when 127.0.0.1:<port> is free, CallbackServer::start MUST fail if
    // [::1]:<port> is already occupied so local IPv6 squatting cannot hijack callbacks.
    let error = CallbackServer::start(
        "127.0.0.1",
        squatted_port,
        "/callback",
        Some("localhost"),
        Some("expected-state".to_owned()),
        Duration::from_secs(2),
    )
    .await
    .err()
    .expect("IPv6 port squatter must prevent localhost callback bind");
    assert!(
        format!("{error:#}").contains("[::1]") || format!("{error:#}").contains("IPv6"),
        "{error:#}"
    );
    drop(squatter);

    // When both families are free, callbacks arriving over IPv6 [::1] succeed too.
    let mut server = CallbackServer::start(
        "127.0.0.1",
        0,
        "/callback",
        Some("localhost"),
        Some("dual-stack-state".to_owned()),
        Duration::from_secs(5),
    )
    .await
    .expect("bind dual-stack localhost callback server");
    let port = server
        .redirect_uri
        .strip_prefix("http://localhost:")
        .expect("localhost redirect URI")
        .split('/')
        .next()
        .expect("port")
        .to_owned();
    let response = send_callback_request(
        &format!("[::1]:{port}"),
        "/callback?code=v6-code&state=dual-stack-state",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let callback = server.wait().await.expect("IPv6 callback completes");
    assert_eq!(callback.code, "v6-code");
    assert_eq!(callback.state.as_deref(), Some("dual-stack-state"));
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
    let task = tokio::spawn(async move { serve_json_response(&listener, status, &body).await });
    (format!("http://{address}/token"), task)
}

async fn serve_json_response(listener: &TcpListener, status: u16, body: &str) -> String {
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
}
