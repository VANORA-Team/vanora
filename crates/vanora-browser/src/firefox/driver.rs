//! Bootstraps a locally owned Firefox BiDi session through geckodriver.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    process::Stdio,
    time::Duration,
};

use reqwest::{Client, Method};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{ChildStdout, Command},
    task::JoinHandle,
};
use url::{Host, Url};
use vanora_protocol::browser::{ErrorCode, Failure, LaunchOptions};

use super::process::Process;

const READY_TIMEOUT: Duration = Duration::from_secs(8);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_RESPONSE: usize = 128 * 1024;

pub(super) struct Driver {
    process: Process,
    profile: Option<TempDir>,
    drain: Option<JoinHandle<()>>,
    client: Client,
    http: Url,
    session: String,
}

pub(super) struct Started {
    pub(super) driver: Driver,
    pub(super) socket: Url,
    pub(super) version: String,
}

impl Driver {
    pub(super) async fn start(options: &LaunchOptions) -> Result<Started, Failure> {
        let profile = tempfile::Builder::new()
            .prefix("vanora-firefox-")
            .tempdir()
            .map_err(|err| launch_error(format!("create Firefox profile directory: {err}")))?;
        let binary = options
            .driver_path
            .as_deref()
            .unwrap_or_else(|| Path::new("geckodriver"));
        let mut process = Process::spawn(
            Command::new(binary)
                .args([
                    "--host",
                    "127.0.0.1",
                    "--port",
                    "0",
                    "--websocket-port",
                    "0",
                    "--profile-root",
                ])
                .arg(profile.path())
                .env_remove("MOZ_REMOTE_ALLOW_SYSTEM_ACCESS")
                .env_remove("MOZ_MARIONETTE")
                .env_remove("MOZ_HEADLESS")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .map_err(|err| {
            launch_error(format!(
                "start geckodriver (install it or configure its executable): {err}"
            ))
        })?;
        let stdout = process
            .child
            .stdout
            .take()
            .ok_or_else(|| launch_error("geckodriver startup stream is missing"))?;
        let mut reader = BufReader::new(stdout);
        let address = tokio::time::timeout(READY_TIMEOUT, ready_address(&mut reader))
            .await
            .map_err(|_| launch_error("timed out waiting for geckodriver to listen"))?
            .map_err(|err| launch_error(format!("read geckodriver startup: {err}")))?;
        let drain = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
        });
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| launch_error(format!("create WebDriver HTTP client: {err}")))?;
        let http = Url::parse(&format!("http://{address}/"))
            .map_err(|err| launch_error(format!("invalid geckodriver endpoint: {err}")))?;
        let mut driver = Self {
            process,
            profile: Some(profile),
            drain: Some(drain),
            client,
            http,
            session: String::new(),
        };

        let mut settings = json!({
            "args": if options.headless { vec!["-headless"] } else { vec![] },
        });
        if let Some(path) = &options.browser_path {
            let path = path
                .to_str()
                .ok_or_else(|| launch_error("Firefox executable path is not UTF-8"))?;
            settings["binary"] = json!(path);
        }
        let reply = driver
            .http_request(
                Method::POST,
                "session",
                Some(json!({
                    "capabilities": {
                        "alwaysMatch": {
                            "browserName": "firefox",
                            "webSocketUrl": true,
                            "moz:firefoxOptions": settings,
                        },
                    },
                })),
                START_TIMEOUT,
            )
            .await
            .map_err(launch_error)?;
        let session = reply
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| is_session_id(id))
            .ok_or_else(|| launch_error("geckodriver returned no usable session ID"))?;
        driver.session = session.to_owned();
        let capabilities = &reply["capabilities"];
        let raw_socket = capabilities["webSocketUrl"].as_str().ok_or_else(|| {
            launch_error("this Firefox and geckodriver did not offer WebDriver BiDi")
        })?;
        let socket = bidi_url(raw_socket, session)?;
        let version = capabilities["browserVersion"]
            .as_str()
            .filter(|version| !version.is_empty())
            .unwrap_or("unknown")
            .to_owned();
        Ok(Started {
            driver,
            socket,
            version,
        })
    }

    pub(super) fn is_running(&mut self) -> bool {
        matches!(self.process.child.try_wait(), Ok(None))
    }

    pub(super) async fn stop(&mut self) -> Result<(), Failure> {
        if !self.session.is_empty() {
            let _ = self
                .http_request(
                    Method::DELETE,
                    &format!("session/{}", self.session),
                    None,
                    STOP_TIMEOUT,
                )
                .await;
            self.session.clear();
        }
        let stopped = self.process.stop().await;
        if let Some(drain) = self.drain.take() {
            drain.abort();
        }
        stopped.map_err(|err| Failure::new(ErrorCode::Disconnected, err.to_string()))?;
        if let Some(profile) = self.profile.take() {
            profile.close().map_err(|err| {
                Failure::new(
                    ErrorCode::Disconnected,
                    format!("remove managed Firefox profile: {err}"),
                )
            })?;
        }
        Ok(())
    }

    async fn http_request(
        &self,
        method: Method,
        path: &str,
        payload: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let endpoint = self.http.join(path).map_err(|err| err.to_string())?;
        let mut request = self.client.request(method, endpoint).timeout(timeout);
        if let Some(payload) = payload {
            request = request.json(&payload);
        }
        let mut response = request.send().await.map_err(|err| err.to_string())?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
            if body.len() + chunk.len() > MAX_HTTP_RESPONSE {
                return Err("geckodriver response exceeded the size limit".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&body).map_err(|err| err.to_string())?;
        if !status.is_success() || value["value"]["error"].is_string() {
            let message: String = value["value"]["message"]
                .as_str()
                .unwrap_or("geckodriver returned an error")
                .chars()
                .take(512)
                .collect();
            return Err(message);
        }
        Ok(value["value"].clone())
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(drain) = self.drain.take() {
            drain.abort();
        }
        // Process drops before the profile so the owned browser cannot outlive the session.
    }
}

async fn ready_address(reader: &mut BufReader<ChildStdout>) -> std::io::Result<SocketAddr> {
    for _ in 0..64 {
        let mut line = Vec::new();
        let length = reader.take(8192).read_until(b'\n', &mut line).await?;
        if length == 0 || !line.ends_with(b"\n") {
            break;
        }
        if let Ok(line) = std::str::from_utf8(&line)
            && let Some((prefix, endpoint)) = line.trim_end().split_once("Listening on ")
            && prefix
                .split_ascii_whitespace()
                .any(|token| token == "geckodriver")
            && let Ok(address) = endpoint.parse::<SocketAddr>()
            && address.ip() == Ipv4Addr::LOCALHOST
            && address.port() != 0
        {
            return Ok(address);
        }
    }
    Err(std::io::Error::other(
        "geckodriver exited or did not report a loopback address",
    ))
}

fn is_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn bidi_url(value: &str, session: &str) -> Result<Url, Failure> {
    let url = Url::parse(value).map_err(|err| launch_error(format!("invalid BiDi URL: {err}")))?;
    if url.scheme() != "ws"
        || url.host() != Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
        || url.port().is_none_or(|port| port == 0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
        || url.path() != format!("/session/{session}")
    {
        return Err(launch_error(
            "geckodriver returned a BiDi endpoint outside the owned loopback session",
        ));
    }
    Ok(url)
}

fn launch_error(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::LaunchFailed, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bidi_bootstrap_checks_host_and_session() {
        assert!(bidi_url("ws://127.0.0.1:24000/session/abc", "abc").is_ok());
        for url in [
            "ws://localhost:24000/session/abc",
            "ws://128.0.0.1:24000/session/abc",
            "ws://127.0.0.1:24000/session/another",
            "ws://user@127.0.0.1:24000/session/abc",
            "ws://127.0.0.1:24000/session/abc?extra=value",
        ] {
            assert!(bidi_url(url, "abc").is_err());
        }
    }
}
