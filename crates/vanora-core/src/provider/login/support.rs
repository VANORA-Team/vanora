//! Shared primitives for interactive provider logins: PKCE, loopback OAuth
//! callbacks, device-code polling, and JSON over HTTP.

use std::{
    future::Future,
    process::Stdio,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use reqwest::{Client, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::CancellationToken;

use super::{LoginInteraction, LoginNotice, LoginPrompt, LoginPromptOption};

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const BROWSER_LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(super) const DEVICE_LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const DEFAULT_POLL_INTERVAL_SECONDS: f64 = 5.0;
const MINIMUM_POLL_INTERVAL_MILLIS: u64 = 1000;
const SLOW_DOWN_INCREMENT_MILLIS: u64 = 5000;

pub(super) fn http_client() -> Result<Client> {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for provider login")
}

pub(super) struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

/// 32 random bytes encoded as base64url, hashed with SHA-256 for the challenge.
pub(super) fn generate_pkce() -> Pkce {
    let verifier = random_base64url(32);
    let digest = Sha256::digest(verifier.as_bytes());
    Pkce {
        verifier,
        challenge: URL_SAFE_NO_PAD.encode(digest),
    }
}

pub(super) fn random_base64url(bytes: usize) -> String {
    let mut value = Vec::with_capacity(bytes);
    while value.len() < bytes {
        value.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    value.truncate(bytes);
    URL_SAFE_NO_PAD.encode(value)
}

pub(super) fn random_hex(bytes: usize) -> String {
    let mut value = Vec::with_capacity(bytes);
    while value.len() < bytes {
        value.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    value.truncate(bytes);
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn now_millis() -> Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("read system clock for provider login")?
        .as_millis())
}

pub(super) fn expiry_millis(expires_in: f64, skew_ms: u128) -> Result<u64> {
    if !expires_in.is_finite() || expires_in <= 0.0 {
        bail!("OAuth token response has invalid expires_in");
    }
    now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .saturating_sub(skew_ms)
        .try_into()
        .context("OAuth token expiry is out of range")
}

pub(super) fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("OAuth token response has no {field}"))
}

pub(super) fn oauth_error_detail(payload: &Value) -> String {
    let mut parts = Vec::new();
    for field in ["error", "error_description", "detail", "message"] {
        if let Some(value) = payload
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            parts.push(value.trim().to_owned());
        }
    }
    let detail = parts.join(": ");
    if detail.chars().count() > 300 {
        format!("{}…", detail.chars().take(300).collect::<String>())
    } else {
        detail
    }
}

pub(super) fn trusted_http_url(value: Option<&str>) -> Option<String> {
    let value = value?;
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.to_string())
}

pub(super) fn require_trusted_http_url(payload: &Value, field: &str) -> Result<String> {
    let raw = require_string(payload, field)?;
    trusted_http_url(Some(&raw)).with_context(|| format!("untrusted {field} in OAuth response"))
}

pub(super) fn jwt_claim_string<const N: usize>(token: &str, path: [&str; N]) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| URL_SAFE.decode(payload))
        .or_else(|_| STANDARD_NO_PAD.decode(payload))
        .or_else(|_| STANDARD.decode(payload))
        .ok()?;
    let mut value: Value = serde_json::from_slice(&decoded).ok()?;
    for key in path {
        value = value.get(key)?.clone();
    }
    value.as_str().map(str::to_owned)
}

pub(super) fn callback_host(options: Option<&str>) -> String {
    options
        .map(str::to_owned)
        .or_else(|| std::env::var("PI_OAUTH_CALLBACK_HOST").ok())
        .map(|host| host.trim().to_owned())
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

pub(super) fn open_browser(url: &str) {
    let Some(url) = trusted_http_url(Some(url)) else {
        return;
    };
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url.as_str()]);
        command
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let mut command = {
        let mut command = std::process::Command::new("true");
        command.arg(url);
        command
    };
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

async fn cancellable_sleep(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Login cancelled"),
        _ = sleep(duration) => Ok(()),
    }
}

async fn send(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(u16, Value)> {
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Login cancelled"),
        response = request.send() => response.context("send OAuth request")?,
    };
    let status = response.status().as_u16();
    let text = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Login cancelled"),
        text = response.text() => text.context("read OAuth response")?,
    };
    if text.len() > MAX_HTTP_BODY_BYTES {
        bail!("OAuth response body exceeds 1 MiB");
    }
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

pub(super) async fn post_form(
    client: &Client,
    url: &str,
    fields: &[(&str, String)],
    headers: &[(&str, String)],
    cancel: &CancellationToken,
) -> Result<(u16, Value)> {
    let mut request = client.post(url).form(fields);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    send(request, cancel).await
}

pub(super) async fn post_json(
    client: &Client,
    url: &str,
    body: &Value,
    headers: &[(&str, String)],
    cancel: &CancellationToken,
) -> Result<(u16, Value)> {
    let mut request = client.post(url).json(body);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    send(request, cancel).await
}

pub(super) async fn get_json(
    client: &Client,
    url: &str,
    headers: &[(&str, String)],
    cancel: &CancellationToken,
) -> Result<(u16, Value)> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    send(request, cancel).await
}

#[derive(Debug)]
pub(super) struct CallbackCode {
    pub code: String,
    pub client_id: Option<String>,
}

pub(super) struct CallbackServer {
    pub redirect_uri: String,
    receiver: oneshot::Receiver<Result<CallbackCode>>,
    task: tokio::task::JoinHandle<()>,
    timeout: Duration,
}

impl CallbackServer {
    pub(super) async fn start(
        host: &str,
        port: u16,
        path: &str,
        redirect_host: Option<&str>,
        expected_state: Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let listener = TcpListener::bind((host, port))
            .await
            .with_context(|| format!("bind OAuth callback server on {host}:{port}"))?;
        let local_port = listener
            .local_addr()
            .context("read OAuth callback server address")?
            .port();
        let host = redirect_host.unwrap_or(host);
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let redirect_uri = format!("http://{host}:{local_port}{path}");
        let (sender, receiver) = oneshot::channel();
        let task = tokio::spawn(run_callback_server(
            listener,
            path.to_owned(),
            expected_state,
            sender,
        ));
        Ok(Self {
            redirect_uri,
            receiver,
            task,
            timeout,
        })
    }

    pub(super) async fn wait(&mut self) -> Result<CallbackCode> {
        match timeout(self.timeout, &mut self.receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("OAuth callback server closed before receiving a callback"),
            Err(_) => bail!("OAuth sign-in timed out waiting for the browser callback"),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.task.abort();
    }
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run_callback_server(
    listener: TcpListener,
    path: String,
    expected_state: Option<String>,
    sender: oneshot::Sender<Result<CallbackCode>>,
) {
    let mut sender = Some(sender);
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        let read = timeout(Duration::from_secs(5), async {
            loop {
                let count = stream.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n")
                    || request.len() >= MAX_CALLBACK_REQUEST_BYTES
                {
                    return Ok(());
                }
            }
        })
        .await;
        if !matches!(read, Ok(Ok(()))) {
            continue;
        }
        let request_text = String::from_utf8_lossy(&request);
        let Some(request_line) = request_text.lines().next() else {
            continue;
        };
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or("/");
        if method != "GET" {
            let _ = write_callback_page(&mut stream, 405, "Method not allowed.").await;
            continue;
        }
        let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
            let _ = write_callback_page(&mut stream, 400, "Invalid callback request.").await;
            continue;
        };
        if url.path() != path {
            let _ = write_callback_page(&mut stream, 404, "Callback route not found.").await;
            continue;
        }
        if let Some(expected) = expected_state.as_deref()
            && url
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value)
                != Some(expected.into())
        {
            let _ = write_callback_page(&mut stream, 400, "OAuth state mismatch.").await;
            continue;
        }
        if let Some(error) = url
            .query_pairs()
            .find(|(key, _)| key == "error")
            .map(|(_, value)| value.to_string())
        {
            let _ = write_callback_page(&mut stream, 400, "Sign-in failed.").await;
            if let Some(sender) = sender.take() {
                let _ = sender.send(Err(anyhow::anyhow!("OAuth authorization failed: {error}")));
            }
            return;
        }
        let Some(code) = url
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.to_string())
        else {
            let _ = write_callback_page(&mut stream, 400, "Missing authorization code.").await;
            continue;
        };
        let client_id = url
            .query_pairs()
            .find(|(key, _)| key == "client_id")
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let _ = write_callback_page(
            &mut stream,
            200,
            "Vanora received the authorization from your browser.",
        )
        .await;
        if let Some(sender) = sender.take() {
            let _ = sender.send(Ok(CallbackCode { code, client_id }));
        }
        return;
    }
}

async fn write_callback_page(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    message: &str,
) -> std::io::Result<()> {
    let (state, heading, hint) = if status == 200 {
        (
            "success",
            "Authentication successful",
            "You can close this tab and return to your terminal.",
        )
    } else {
        (
            "error",
            "Authentication failed",
            "Return to your terminal and try signing in again.",
        )
    };
    let logo = STANDARD.encode(include_bytes!("oauth-logo.webp"));
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let body = include_str!("oauth-callback.html")
        .replace("{{logo}}", &logo)
        .replace("{{state}}", state)
        .replace("{{heading}}", heading)
        .replace("{{hint}}", hint)
        .replace("{{message}}", &message);
    let response = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: text/html; charset=utf-8\r\n\
         cache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Error" },
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

pub(super) enum CallbackWait {
    Callback(CallbackCode),
    Manual(String),
}

pub(super) async fn wait_callback_or_manual(
    interaction: &LoginInteraction,
    mut callback: Option<CallbackServer>,
    message: &str,
    placeholder: Option<&str>,
) -> Result<CallbackWait> {
    let manual = interaction.prompt(LoginPrompt::ManualCode {
        message: message.to_owned(),
        placeholder: placeholder.map(str::to_owned),
    });
    tokio::pin!(manual);
    let Some(mut server) = callback.take() else {
        return Ok(CallbackWait::Manual(manual.await?));
    };
    tokio::select! {
        biased;
        _ = interaction.cancellation().cancelled() => {
            server.cancel();
            bail!("Login cancelled")
        }
        result = server.wait() => {
            interaction.notify(LoginNotice::ClearPrompt);
            Ok(CallbackWait::Callback(result?))
        }
        input = &mut manual => {
            server.cancel();
            Ok(CallbackWait::Manual(input?))
        }
    }
}

pub(super) enum DevicePoll<T> {
    Pending,
    SlowDown(Option<f64>),
    Complete(T),
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn poll_device<T, F, Fut>(
    interaction: &LoginInteraction,
    interval_seconds: Option<f64>,
    expires_in_seconds: Option<f64>,
    wait_before_first_poll: bool,
    timeout_message: &str,
    mut poll: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<DevicePoll<T>>>,
{
    let deadline =
        Instant::now() + Duration::from_secs_f64(expires_in_seconds.unwrap_or(900.0).max(1.0));
    let mut interval = Duration::from_millis(
        interval_seconds
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| (value * 1000.0).round() as u64)
            .unwrap_or((DEFAULT_POLL_INTERVAL_SECONDS * 1000.0) as u64)
            .max(MINIMUM_POLL_INTERVAL_MILLIS),
    );
    let mut slow_downs = 0_u32;
    if wait_before_first_poll {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining > Duration::ZERO {
            cancellable_sleep(interval.min(remaining), interaction.cancellation()).await?;
        }
    }
    loop {
        if interaction.cancellation().is_cancelled() {
            bail!("Login cancelled");
        }
        if Instant::now() >= deadline {
            bail!("{timeout_message}");
        }
        match poll().await? {
            DevicePoll::Complete(value) => return Ok(value),
            DevicePoll::Failed(message) => bail!("{message}"),
            DevicePoll::Pending => {}
            DevicePoll::SlowDown(server_interval) => {
                slow_downs = slow_downs.saturating_add(1);
                interval = server_interval
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .map(|value| Duration::from_millis((value * 1000.0).round() as u64))
                    .unwrap_or(interval + Duration::from_millis(SLOW_DOWN_INCREMENT_MILLIS))
                    .max(Duration::from_millis(MINIMUM_POLL_INTERVAL_MILLIS));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= Duration::ZERO {
            break;
        }
        cancellable_sleep(interval.min(remaining), interaction.cancellation()).await?;
    }
    if slow_downs > 0 {
        bail!("{timeout_message} after one or more slow_down responses");
    }
    bail!("{timeout_message}")
}

pub(super) fn select_prompt(message: &str, options: &[(&str, &str)]) -> LoginPrompt {
    LoginPrompt::Select {
        message: message.to_owned(),
        options: options
            .iter()
            .map(|(id, label)| LoginPromptOption {
                id: (*id).to_owned(),
                label: (*label).to_owned(),
                description: None,
            })
            .collect(),
    }
}
