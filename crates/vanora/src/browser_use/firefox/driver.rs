//! Bootstraps a locally owned Firefox BiDi session through geckodriver.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    process::Stdio,
    time::Duration,
};

use crate::protocol::browser_use::{Engine, ErrorCode, Failure, LaunchOptions};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::ChildStdout,
    task::JoinHandle,
};
use url::{Host, Url};

use crate::browser_use::profile::Profile;

use super::process::Process;

const READY_TIMEOUT: Duration = Duration::from_secs(8);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_RESPONSE: usize = 128 * 1024;

pub(super) struct Driver {
    process: Process,
    profile: Option<Profile>,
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
        let mut profile = Profile::create(Engine::Firefox)
            .map_err(|err| launch_error(format!("create Firefox profile directory: {err}")))?;
        let binary = options
            .driver_path
            .as_deref()
            .unwrap_or_else(|| Path::new("geckodriver"));
        #[cfg(unix)]
        let profile_path = profile
            .path()
            .canonicalize()
            .map_err(|err| launch_error(format!("resolve Firefox profile directory: {err}")))?;
        #[cfg(not(unix))]
        let profile_path = profile.path().to_owned();
        let downloads = profile_path.join("downloads");
        let mut command = Process::command(binary);
        command
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--websocket-port",
                "0",
                "--profile-root",
            ])
            .arg(&profile_path)
            .env_remove("MOZ_REMOTE_ALLOW_SYSTEM_ACCESS")
            .env_remove("MOZ_MARIONETTE")
            .env_remove("MOZ_HEADLESS")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = Process::spawn(command, &mut profile).map_err(|err| {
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&downloads)
                .map_err(|err| {
                    launch_error(format!("create Firefox downloads directory: {err}"))
                })?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&downloads)
            .map_err(|err| launch_error(format!("create Firefox downloads directory: {err}")))?;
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

        let settings = firefox_options(options, &downloads)?;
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
        if let Some(mut drain) = self.drain.take()
            && tokio::time::timeout(STOP_TIMEOUT, &mut drain)
                .await
                .is_err()
        {
            drain.abort();
        }
        stopped.map_err(|err| Failure::new(ErrorCode::Disconnected, err.to_string()))?;
        #[cfg(unix)]
        drop(self.profile.take());
        #[cfg(windows)]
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
        // Dropping Process also triggers cleanup if shutdown was interrupted.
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

fn firefox_options(options: &LaunchOptions, downloads: &Path) -> Result<Value, Failure> {
    let mut settings = json!({
        "args": if options.headless { vec!["-headless"] } else { vec![] },
        "prefs": {
            "browser.download.dir": downloads
                .to_str()
                .ok_or_else(|| launch_error("Firefox downloads path is not UTF-8"))?,
            "browser.download.folderList": 2,
            // Require explicit confirmation rather than silently saving downloads to disk.
            "browser.download.useDownloadDir": false,
            "browser.download.always_ask_before_handling_new_types": true,
            "browser.helperApps.neverAsk.saveToDisk": "",
            "browser.helperApps.neverAsk.openFile": "",
            "browser.download.forbid_open_with": true,
            "browser.download.manager.showWhenStarting": false,
            "browser.download.alwaysOpenPanel": false,
            "browser.download.start_downloads_in_tmp_dir": false,
            "dom.disable_open_during_load": true,
        },
    });
    if let Some(path) = &options.browser_path {
        let path = path
            .to_str()
            .ok_or_else(|| launch_error("Firefox executable path is not UTF-8"))?;
        settings["binary"] = json!(path);
    }
    Ok(settings)
}

fn launch_error(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::LaunchFailed, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn bidi_bootstrap_checks_host_and_session() {
        use std::os::unix::fs::PermissionsExt;

        const WS_ENV: &str = "VANORA_TEST_FAKE_GECKODRIVER_WS";
        const SESSION_ENV: &str = "VANORA_TEST_FAKE_GECKODRIVER_SESSION";
        // The wrapper below re-runs this test as a fake geckodriver. It prints
        // a loopback address and answers the session request with the endpoint
        // under test, so validation runs at the Driver::start boundary.
        if let Ok(ws) = std::env::var(WS_ENV) {
            use std::io::{Read as _, Write as _};
            let session = std::env::var(SESSION_ENV).unwrap();
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            println!("mock geckodriver Listening on {}", listener.local_addr().unwrap());
            std::io::stdout().flush().unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let body = json!({
                "value": {
                    "sessionId": session,
                    "capabilities": {"webSocketUrl": ws, "browserVersion": "test"}
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let wrapper = directory.path().join("fake-geckodriver");
        for (session, ws) in [
            ("abc", "ws://localhost:24000/session/abc"),
            ("abc", "ws://128.0.0.1:24000/session/abc"),
            ("abc", "ws://127.0.0.1:24000/session/another"),
            ("abc", "wss://127.0.0.1:24000/session/abc"),
            ("abc", "ws://127.0.0.1:24000/session/abc?extra=value"),
        ] {
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nexport {WS_ENV}='{ws}'\nexport {SESSION_ENV}='{session}'\nexec '{}' browser_use::firefox::driver::tests::bidi_bootstrap_checks_host_and_session --nocapture\n",
                    executable.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = match Driver::start(&LaunchOptions {
                engine: crate::protocol::browser_use::Engine::Firefox,
                headless: true,
                browser_path: None,
                driver_path: Some(wrapper.clone()),
            })
            .await
            {
                Ok(started) => {
                    let mut driver = started.driver;
                    let _ = driver.stop().await;
                    panic!("accepted {ws:?}");
                }
                Err(error) => error,
            };
            assert_eq!(error.code, ErrorCode::LaunchFailed, "{ws:?}: {error:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires native Firefox and geckodriver"]
    async fn firefox_owner_death_reclaims_driver_and_profile() {
        use std::{os::unix::process::ExitStatusExt, path::PathBuf};

        use crate::protocol::browser_use::Engine;
        use tokio::{net::TcpStream, process::Command};

        const CHILD_MODE: &str = "VANORA_TEST_FIREFOX_GUARD_OWNER";
        const READY: &str = "vanora-firefox-guard-ready ";
        if std::env::var_os(CHILD_MODE).is_some() {
            let started = Driver::start(&LaunchOptions {
                engine: Engine::Firefox,
                headless: true,
                browser_path: std::env::var_os("VANORA_FIREFOX").map(PathBuf::from),
                driver_path: std::env::var_os("VANORA_GECKODRIVER").map(PathBuf::from),
            })
            .await
            .unwrap();
            println!(
                "\n{READY}{}",
                json!({
                    "endpoint": started.driver.http.socket_addrs(|| None).unwrap()[0].to_string(),
                    "profile": started.driver.profile.as_ref().unwrap().path(),
                    "socket": started.socket.as_str(),
                    "process_group": started.driver.process.child.id().unwrap(),
                })
            );
            std::future::pending::<()>().await;
            return;
        }

        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "firefox::driver::tests::firefox_owner_death_reclaims_driver_and_profile",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_MODE, "1")
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = BufReader::new(owner.stdout.take().unwrap()).lines();
        let startup = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let line = output.next_line().await.unwrap().expect("owner exited");
                if let Some(remainder) = line.strip_prefix(READY) {
                    break serde_json::from_str::<Value>(remainder).unwrap();
                }
            }
        })
        .await
        .expect("owner started managed Firefox");
        let endpoint = startup["endpoint"]
            .as_str()
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        let profile = PathBuf::from(startup["profile"].as_str().unwrap());
        let process_group = startup["process_group"].as_u64().unwrap().to_string();
        assert!(TcpStream::connect(endpoint).await.is_ok());
        let bidi_endpoint = Url::parse(startup["socket"].as_str().unwrap())
            .unwrap()
            .socket_addrs(|| None)
            .unwrap()[0];
        owner.start_kill().unwrap();
        assert_eq!(owner.wait().await.unwrap().signal(), Some(libc::SIGKILL));

        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let processes = Command::new("ps")
                    .args(["-ax", "-o", "pgid=,stat="])
                    .output()
                    .await
                    .unwrap();
                let living_group = String::from_utf8_lossy(&processes.stdout)
                    .lines()
                    .any(|line| {
                        let mut columns = line.split_whitespace();
                        columns.next() == Some(process_group.as_str())
                            && columns.next().is_some_and(|state| !state.starts_with('Z'))
                    });
                if !living_group
                    && !profile.exists()
                    && TcpStream::connect(endpoint).await.is_err()
                    && TcpStream::connect(bidi_endpoint).await.is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the abandoned process group, listener, and private directory were reclaimed");
    }

    #[tokio::test]
    #[ignore = "requires native Firefox and geckodriver"]
    async fn firefox_reports_a_closed_idle_browser_with_a_live_driver() {
        use std::path::PathBuf;

        use crate::protocol::browser_use::Engine;

        use super::super::{Bidi, Firefox};

        let Started {
            driver,
            socket,
            version,
        } = Driver::start(&LaunchOptions {
            engine: Engine::Firefox,
            headless: true,
            browser_path: std::env::var_os("VANORA_FIREFOX").map(PathBuf::from),
            driver_path: std::env::var_os("VANORA_GECKODRIVER").map(PathBuf::from),
        })
        .await
        .unwrap();
        let mut browser = Firefox {
            bidi: Bidi::connect(&socket).await.unwrap(),
            driver,
            version,
            policy: crate::browser_use::NavigationPolicy::default(),
            observations: Default::default(),
            snapshot_id: 0,
        };
        assert!(browser.is_running());
        let session = browser
            .driver
            .http
            .join(&format!("session/{}", browser.driver.session))
            .unwrap();
        let request = browser.driver.client.delete(session).timeout(STOP_TIMEOUT);
        request.send().await.unwrap().error_for_status().unwrap();
        assert!(!browser.is_running());
        assert!(browser.driver.is_running());
        browser.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failing_geckodriver_reports_the_early_exit_path() {
        let error = match Driver::start(&LaunchOptions {
            engine: crate::protocol::browser_use::Engine::Firefox,
            headless: true,
            browser_path: None,
            driver_path: Some(Path::new("/bin/false").to_owned()),
        })
        .await
        {
            Ok(_) => panic!("expected /bin/false to fail geckodriver startup"),
            Err(error) => error,
        };
        assert_eq!(error.code, ErrorCode::LaunchFailed);
        assert!(
            error.message.contains("did not report"),
            "expected the early-exit path, got {error:?}"
        );
    }
}
