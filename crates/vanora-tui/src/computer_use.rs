//! Live desktop controls and a preview kept outside the transcript.

use std::{cell::RefCell, time::Duration};

use anyhow::{Context, Result, bail};
use ratatui::{Frame, text::Line, widgets::Paragraph};
use serde_json::Value;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use vanora_client::RemoteServerClient;
use vanora_core::ComputerUseControl;
use vanora_protocol::{
    COMMAND_COMPUTER_USE_STATUS, ComputerUseControlRequest, EVENT_COMPUTER_USE_PREVIEW,
    RpcOutputRecord,
    computer_use::{Access, Preview, SessionInfo, SessionState},
};

use crate::{
    App, RunState, UiEvent, clear_submitted_command, sanitize_single_line,
    transcript::render_image_preview_with_bounds,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_REQUEST_ID: &str = "computer-use-control";
const PREVIEW_STATUS_ID: &str = "computer-use-preview-status";
const LOCAL_DESKTOP_LABEL: &str = "Local desktop";

#[derive(Clone)]
enum Endpoint {
    Local(ComputerUseControl),
    Remote {
        client: RemoteServerClient,
        session_id: String,
        host: String,
    },
}

#[derive(Default)]
pub(crate) struct ComputerUseUi {
    endpoint: Option<Endpoint>,
    preview: Option<PreviewView>,
}

struct PreviewView {
    latest: watch::Receiver<Option<Preview>>,
    status: Option<watch::Receiver<PreviewStatus>>,
    task: JoinHandle<()>,
    thumbnail: RefCell<Option<Thumbnail>>,
}

#[derive(Clone)]
enum PreviewStatus {
    Pending,
    Confirmed(Option<SessionInfo>),
    Disconnected,
}

impl PreviewStatus {
    fn session(&self) -> Option<&SessionInfo> {
        match self {
            Self::Confirmed(session) => session.as_ref(),
            Self::Pending | Self::Disconnected => None,
        }
    }

    fn empty_message(&self) -> &'static str {
        match self {
            Self::Pending => "Checking Computer Use status…",
            Self::Disconnected => "Live desktop preview closed. Press Esc to return.",
            Self::Confirmed(
                None
                | Some(SessionInfo {
                    state: SessionState::Closed,
                    ..
                }),
            ) => "No active Computer Use session.",
            Self::Confirmed(Some(SessionInfo {
                state: SessionState::Paused,
                ..
            })) => "Desktop paused. Waiting for the session to resume…",
            Self::Confirmed(Some(_)) => "Waiting for a live desktop frame…",
        }
    }
}

struct Thumbnail {
    session_id: String,
    frame_id: String,
    width: u16,
    height: u16,
    rows: Vec<Line<'static>>,
}

impl Drop for PreviewView {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ComputerUseUi {
    pub(crate) fn local(control: ComputerUseControl) -> Self {
        Self {
            endpoint: Some(Endpoint::Local(control)),
            preview: None,
        }
    }

    pub(crate) fn remote(
        client: RemoteServerClient,
        session_id: String,
        host: Option<&str>,
    ) -> Self {
        let host = sanitize_single_line(host.unwrap_or_else(|| client.server_authority()));
        Self {
            endpoint: Some(Endpoint::Remote {
                client,
                session_id,
                host,
            }),
            preview: None,
        }
    }

    pub(crate) fn close_preview(&mut self) {
        self.preview = None;
    }

    fn open_preview(&mut self, endpoint: Endpoint, tab_id: usize, events: EventSink) {
        match endpoint {
            Endpoint::Local(control) => {
                let latest = control.subscribe();
                let mut changes = latest.clone();
                let task = tokio::spawn(async move {
                    while changes.changed().await.is_ok() {
                        if events
                            .send((tab_id, UiEvent::ComputerUsePreviewChanged))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                self.preview = Some(PreviewView {
                    latest,
                    status: None,
                    task,
                    thumbnail: RefCell::default(),
                });
            }
            Endpoint::Remote {
                client, session_id, ..
            } => {
                let (publish, latest) = watch::channel(None);
                let (publish_status, status) = watch::channel(PreviewStatus::Pending);
                let task = tokio::spawn(async move {
                    let result = receive_preview(
                        &client,
                        &session_id,
                        &publish,
                        &publish_status,
                        tab_id,
                        &events,
                    )
                    .await;
                    publish_status.send_replace(PreviewStatus::Disconnected);
                    publish.send_replace(None);
                    let _ = events.send((tab_id, UiEvent::ComputerUsePreviewChanged));
                    if let Err(error) = result {
                        let _ = events.send((
                            tab_id,
                            UiEvent::SessionRuntimeError(format!(
                                "Computer Use preview: {error:#}"
                            )),
                        ));
                    }
                });
                self.preview = Some(PreviewView {
                    latest,
                    status: Some(status),
                    task,
                    thumbnail: RefCell::default(),
                });
            }
        }
    }
}

type EventSink = mpsc::UnboundedSender<(usize, UiEvent)>;

pub(crate) fn command(
    app: &mut App,
    tab_id: usize,
    events: &EventSink,
    prompt: &str,
    arguments: &str,
) -> bool {
    clear_submitted_command(app, prompt);
    let Some(endpoint) = app.computer_use.endpoint.clone() else {
        app.status =
            "Computer Use controls require a local session or a server owner connection".to_owned();
        return true;
    };
    let id = CONTROL_REQUEST_ID.to_owned();
    let request = match arguments.trim() {
        "" | "status" => ComputerUseControlRequest::Status { id },
        "pause" => ComputerUseControlRequest::Pause { id },
        "resume" => ComputerUseControlRequest::Resume { id },
        "stop" => ComputerUseControlRequest::Stop { id },
        "preview" => {
            app.computer_use
                .open_preview(endpoint, tab_id, events.clone());
            return true;
        }
        _ => {
            app.status = "Usage /computer [status|preview|pause|resume|stop]".to_owned();
            return true;
        }
    };
    let host = match &endpoint {
        Endpoint::Local(control) => {
            match request {
                ComputerUseControlRequest::Status { .. } => {
                    app.status = status_message(LOCAL_DESKTOP_LABEL, control.snapshot());
                    return true;
                }
                ComputerUseControlRequest::Stop { .. } => {
                    app.status = stop_message(control.stop());
                    return true;
                }
                _ => {}
            }
            LOCAL_DESKTOP_LABEL
        }
        Endpoint::Remote { host, .. } => host.as_str(),
    };
    app.status = match request {
        ComputerUseControlRequest::Status { .. } => {
            format!("Checking Computer Use status on {host}…")
        }
        ComputerUseControlRequest::Pause { .. } => format!("Pausing Computer Use on {host}…"),
        ComputerUseControlRequest::Resume { .. } => format!("Resuming Computer Use on {host}…"),
        ComputerUseControlRequest::Stop { .. } => "Stopping Computer Use…".to_owned(),
    };
    let events = events.clone();
    tokio::spawn(async move {
        let status = match timeout(CONTROL_TIMEOUT, execute_control(endpoint, request)).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => format!("Computer Use · {error:#}"),
            Err(_) => "Computer Use request timed out".to_owned(),
        };
        let _ = events.send((tab_id, UiEvent::SessionRuntimeError(status)));
    });
    true
}

async fn execute_control(endpoint: Endpoint, request: ComputerUseControlRequest) -> Result<String> {
    match endpoint {
        Endpoint::Local(control) => {
            let session = match request {
                ComputerUseControlRequest::Pause { .. } => control.pause().await?,
                ComputerUseControlRequest::Resume { .. } => control.resume().await?,
                _ => unreachable!("local status and stop complete synchronously"),
            };
            Ok(status_message(LOCAL_DESKTOP_LABEL, Some(session)))
        }
        Endpoint::Remote {
            client,
            session_id,
            host,
        } => remote_control(&client, &session_id, &host, request).await,
    }
}

fn status_message(host: &str, session: Option<SessionInfo>) -> String {
    let Some(session) = session else {
        return format!("No active Computer Use session · {host}");
    };
    let state = match session.state {
        SessionState::Authorizing => "Awaiting authorization",
        SessionState::Active => "Active",
        SessionState::Paused => "Paused",
        SessionState::Closed => "Closed",
    };
    let access = match session.access {
        Access::Observe => "viewing",
        Access::Control => "control",
    };
    let target = session
        .target
        .map(|target| sanitize_single_line(&target.title))
        .unwrap_or_else(|| "No target selected".to_owned());
    format!("Computer Use · {host} · {state} · {access} · {target}")
}

fn stop_message(stopped: bool) -> String {
    if stopped {
        "Computer Use stop requested"
    } else {
        "No active Computer Use session"
    }
    .to_owned()
}

async fn remote_control(
    client: &RemoteServerClient,
    session_id: &str,
    host: &str,
    request: ComputerUseControlRequest,
) -> Result<String> {
    let (mut writer, mut reader) = client
        .connect_computer_use(session_id, false)
        .await?
        .into_parts();
    let stop = matches!(request, ComputerUseControlRequest::Stop { .. });
    let command = request.command_name();
    writer.send_computer_use(request).await?;
    while let Some(record) = reader.receive_record().await? {
        if let RpcOutputRecord::Response(reply) = record
            && reply.id.as_deref() == Some(CONTROL_REQUEST_ID)
            && reply.command == command
        {
            if !reply.success {
                bail!(
                    "{}",
                    reply
                        .error
                        .as_deref()
                        .unwrap_or("server rejected the request")
                );
            }
            let mut data = reply
                .data
                .context("server returned an empty Computer Use reply")?;
            return if stop {
                Ok(stop_message(
                    data["stopped"]
                        .as_bool()
                        .context("invalid Computer Use stop reply")?,
                ))
            } else if data["restrictedBySharing"].as_bool() == Some(true) {
                Ok(format!(
                    "Computer Use is disabled in this shared session · {host}"
                ))
            } else {
                Ok(status_message(host, read_status(&mut data)?))
            };
        }
    }
    bail!("owner connection closed before acknowledging the request")
}

fn read_status(data: &mut Value) -> Result<Option<SessionInfo>> {
    let session = data
        .get_mut("session")
        .context("missing Computer Use session state")?
        .take();
    serde_json::from_value(session).context("invalid Computer Use status reply")
}

async fn receive_preview(
    client: &RemoteServerClient,
    session_id: &str,
    publish: &watch::Sender<Option<Preview>>,
    publish_status: &watch::Sender<PreviewStatus>,
    tab_id: usize,
    events: &EventSink,
) -> Result<()> {
    let (mut writer, mut reader) = timeout(
        CONTROL_TIMEOUT,
        client.connect_computer_use(session_id, true),
    )
    .await
    .context("timed out opening the live desktop connection")??
    .into_parts();
    let ready_deadline = Instant::now() + CONTROL_TIMEOUT;
    let mut ready = false;
    let mut source = None;
    let mut requested_source = None;
    let mut status_pending = false;
    loop {
        let next = if ready {
            reader.receive_record().await?
        } else {
            timeout_at(ready_deadline, reader.receive_record())
                .await
                .context("server did not enable live Computer Use previews")??
        };
        let Some(record) = next else { break };
        match record {
            RpcOutputRecord::Event(Value::Object(mut event))
                if event.get("type").and_then(Value::as_str)
                    == Some(EVENT_COMPUTER_USE_PREVIEW)
                    && event.get("sessionId").and_then(Value::as_str) == Some(session_id) =>
            {
                ready = true;
                let preview: Option<Preview> = serde_json::from_value(
                    event
                        .remove("preview")
                        .context("missing Computer Use preview field")?,
                )?;
                let next_source = preview.as_ref().map(|preview| {
                    (
                        preview.desktop_session_id.clone(),
                        preview.target_id.clone(),
                    )
                });
                // An empty preview can mark the start or the confirmation of a pause, or a stop.
                if next_source.is_none() || source != next_source {
                    requested_source = None;
                    publish_status.send_replace(PreviewStatus::Pending);
                }
                source = next_source;
                publish.send_replace(preview);
            }
            RpcOutputRecord::Response(mut reply)
                if reply.id.as_deref() == Some(PREVIEW_STATUS_ID)
                    && reply.command == COMMAND_COMPUTER_USE_STATUS =>
            {
                status_pending = false;
                if requested_source.as_ref() == Some(&source) {
                    let status = reply
                        .data
                        .as_mut()
                        .filter(|data| {
                            reply.success && data["restrictedBySharing"].as_bool() != Some(true)
                        })
                        .and_then(|data| read_status(data).ok())
                        .map_or(PreviewStatus::Pending, PreviewStatus::Confirmed);
                    publish_status.send_replace(status);
                }
            }
            _ => continue,
        }
        if events
            .send((tab_id, UiEvent::ComputerUsePreviewChanged))
            .is_err()
        {
            return Ok(());
        }
        if !status_pending && requested_source.as_ref() != Some(&source) {
            requested_source = Some(source.clone());
            status_pending = writer
                .send_computer_use(ComputerUseControlRequest::Status {
                    id: PREVIEW_STATUS_ID.to_owned(),
                })
                .await
                .is_ok();
        }
    }
    Ok(())
}

fn preview_source_title(session: Option<&SessionInfo>, preview: &Preview) -> Option<String> {
    let session = session.filter(|session| {
        session.state == SessionState::Active
            && session.desktop_session_id == preview.desktop_session_id
    })?;
    let target = session
        .target
        .as_ref()
        .filter(|target| Some(target.id.as_str()) == preview.target_id.as_deref())?;
    let title = sanitize_single_line(&target.title);
    (!title.trim().is_empty()).then_some(title)
}

pub(crate) fn preview_visible(app: &App) -> bool {
    app.computer_use.preview.is_some()
        && app.state != RunState::AwaitingInteraction
        && app.local_workspace_trust.is_none()
        && !matches!(
            &app.host_picker,
            Some(crate::hosts::HostPicker::WorkspaceTrust { .. })
        )
        && app.search.is_none()
}

pub(crate) fn draw(app: &App, frame: &mut Frame) -> bool {
    let Some(view) = app
        .computer_use
        .preview
        .as_ref()
        .filter(|_| preview_visible(app))
    else {
        return false;
    };
    let area = frame.area();
    let width = area.width.clamp(1, 160);
    let height = area.height.saturating_sub(3).clamp(1, 80);
    let mut thumbnail = view.thumbnail.borrow_mut();
    let (host, preview_status) = match app.computer_use.endpoint.as_ref() {
        Some(Endpoint::Local(control)) => (
            LOCAL_DESKTOP_LABEL,
            PreviewStatus::Confirmed(control.snapshot()),
        ),
        Some(Endpoint::Remote { host, .. }) => (
            host.as_str(),
            view.status
                .as_ref()
                .map_or(PreviewStatus::Pending, |status| status.borrow().clone()),
        ),
        None => ("Desktop", PreviewStatus::Pending),
    };
    let session = preview_status.session();
    let show_frame = matches!(preview_status, PreviewStatus::Pending)
        || session.is_some_and(|session| session.state == SessionState::Active);
    let source_title = {
        let latest = view.latest.borrow();
        let preview = latest.as_ref().filter(|_| show_frame);
        let source_title = preview.and_then(|preview| preview_source_title(session, preview));
        match preview {
            Some(preview)
                if !thumbnail.as_ref().is_some_and(|cached| {
                    cached.width == width
                        && cached.height == height
                        && cached.frame_id == preview.frame.frame_id
                        && cached.session_id == preview.desktop_session_id
                }) =>
            {
                let preview = preview.clone();
                drop(latest);
                let rows = render_image_preview_with_bounds(
                    &serde_json::to_value(&preview.frame).unwrap_or(Value::Null),
                    u32::from(width),
                    u32::from(height) * 2,
                );
                *thumbnail = Some(Thumbnail {
                    session_id: preview.desktop_session_id,
                    frame_id: preview.frame.frame_id,
                    width,
                    height,
                    rows,
                });
            }
            None => *thumbnail = None,
            _ => {}
        }
        source_title
    };
    let heading = format!("Computer Use · {host} · P pause · R resume · S stop · Esc close");
    let status = match source_title {
        Some(source) if !app.status.is_empty() => format!("{source} · {}", app.status),
        Some(source) => source,
        None => app.status.clone(),
    };
    let mut lines = vec![Line::from(heading), Line::from(status)];
    if let Some(preview) = thumbnail.as_ref() {
        lines.extend_from_slice(&preview.rows);
    } else {
        lines.push(Line::from(preview_status.empty_message()));
    }
    frame.render_widget(Paragraph::new(lines), area);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_protocol::computer_use::{
        Capabilities, Frame as DesktopFrame, Scope, Target, TargetKind,
    };

    #[test]
    fn remote_desktop_label_uses_the_profile_name_or_only_the_server_authority() {
        let client =
            RemoteServerClient::new("https://[2001:db8::1]:8420/private-prefix", "token").unwrap();
        for (profile, expected) in [
            (Some("Build\nworkstation"), "Build workstation"),
            (None, "[2001:db8::1]:8420"),
        ] {
            let ui = ComputerUseUi::remote(client.clone(), "session".to_owned(), profile);
            let Some(Endpoint::Remote { host, .. }) = ui.endpoint else {
                panic!("expected a remote desktop endpoint");
            };
            assert_eq!(host, expected);
            assert_eq!(
                status_message(&host, None),
                format!("No active Computer Use session · {expected}")
            );
        }
    }

    #[test]
    fn preview_source_title_requires_the_same_live_desktop_and_target() {
        let mut session = SessionInfo {
            desktop_session_id: "desktop".to_owned(),
            state: SessionState::Active,
            access: Access::Control,
            scope: Scope::TestDesktop,
            target: Some(Target {
                id: "editor".to_owned(),
                title: "Editor\nBuild".to_owned(),
                kind: TargetKind::Window,
            }),
            capabilities: Capabilities::default(),
        };
        let mut preview = Preview {
            desktop_session_id: session.desktop_session_id.clone(),
            target_id: Some("editor".to_owned()),
            frame: DesktopFrame {
                frame_id: "frame".to_owned(),
                width: 1,
                height: 1,
                mime_type: "image/png".to_owned(),
                data: String::new(),
            },
        };
        assert_eq!(
            preview_source_title(Some(&session), &preview).as_deref(),
            Some("Editor Build")
        );
        preview.target_id = Some("terminal".to_owned());
        assert_eq!(preview_source_title(Some(&session), &preview), None);
        preview.target_id = Some("editor".to_owned());
        session.desktop_session_id = "other-desktop".to_owned();
        assert_eq!(preview_source_title(Some(&session), &preview), None);
        session.desktop_session_id = preview.desktop_session_id.clone();
        session.state = SessionState::Closed;
        assert_eq!(preview_source_title(Some(&session), &preview), None);
    }

    #[tokio::test]
    async fn repeated_empty_previews_refresh_the_desktop_status() -> Result<()> {
        use axum::{
            Json, Router,
            extract::ws::{Message, WebSocketUpgrade},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify};
        use vanora_protocol::RpcResponse;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client =
            RemoteServerClient::new(&format!("http://{}", listener.local_addr()?), "token")?;
        let advance = std::sync::Arc::new(Notify::new());
        let acknowledged = advance.clone();
        let app = Router::new().route("/v2/health", get(|| async {
            Json(serde_json::json!({"status": "ok", "protocolVersion": vanora_protocol::PROTOCOL_VERSION}))
        })).route(
            "/v2/sessions/session/ws",
            get(move |upgrade: WebSocketUpgrade| async move {
                upgrade
                    .protocols(["vanora.v4"])
                    .on_upgrade(move |mut socket| async move {
                        let empty_preview = Message::Text(serde_json::json!({
                    "type": EVENT_COMPUTER_USE_PREVIEW, "sessionId": "session", "preview": null,
                }).to_string().into());
                        let status = |state: Option<SessionState>| {
                            let session = state.map(|state| SessionInfo {
                                desktop_session_id: "desktop".to_owned(),
                                state,
                                access: Access::Control,
                                scope: Scope::TestDesktop,
                                target: None,
                                capabilities: Capabilities::default(),
                            });
                            let reply = RpcResponse::success(
                                Some(PREVIEW_STATUS_ID.to_owned()),
                                COMMAND_COMPUTER_USE_STATUS,
                                Some(serde_json::json!({"session": session})),
                            );
                            Message::Text(serde_json::to_string(&reply).unwrap().into())
                        };
                        for state in [
                            Some(SessionState::Active),
                            Some(SessionState::Paused),
                            Some(SessionState::Closed),
                            None,
                        ] {
                            socket.send(empty_preview.clone()).await.unwrap();
                            let request = socket.recv().await.unwrap().unwrap();
                            let request: ComputerUseControlRequest =
                                serde_json::from_str(request.to_text().unwrap()).unwrap();
                            assert_eq!(request.command_name(), COMMAND_COMPUTER_USE_STATUS);
                            socket.send(status(state)).await.unwrap();
                            acknowledged.notified().await;
                        }
                    })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (events, _receiver) = mpsc::unbounded_channel();
        let mut desktop = ComputerUseUi::remote(client, "session".to_owned(), None);
        desktop.open_preview(desktop.endpoint.clone().unwrap(), 0, events);
        let mut status = desktop.preview.as_ref().unwrap().status.clone().unwrap();
        assert_eq!(
            status.borrow().empty_message(),
            "Checking Computer Use status…"
        );
        let result = timeout(Duration::from_secs(3), async {
            for (state, message) in [
                (
                    Some(SessionState::Active),
                    "Waiting for a live desktop frame…",
                ),
                (
                    Some(SessionState::Paused),
                    "Desktop paused. Waiting for the session to resume…",
                ),
                (
                    Some(SessionState::Closed),
                    "No active Computer Use session.",
                ),
                (None, "No active Computer Use session."),
            ] {
                let reply = status
                    .wait_for(|status| {
                        matches!(status, PreviewStatus::Confirmed(session)
                            if session.as_ref().map(|session| session.state) == state)
                    })
                    .await?;
                assert_eq!(reply.empty_message(), message);
                advance.notify_one();
            }
            let disconnected = status
                .wait_for(|status| matches!(status, PreviewStatus::Disconnected))
                .await?;
            assert_eq!(
                disconnected.empty_message(),
                "Live desktop preview closed. Press Esc to return."
            );
            Ok::<_, watch::error::RecvError>(())
        })
        .await;
        server.abort();
        result??;
        Ok(())
    }

    #[tokio::test]
    async fn preview_routes_takeover_keys_and_yields_to_the_user_interaction() {
        use crate::{Action, input::handle_key};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = App::new("openai", None, "model", String::new(), None);
        app.computer_use = ComputerUseUi::local(ComputerUseControl::default());
        let (events, _receiver) = mpsc::unbounded_channel();

        assert!(command(
            &mut app,
            1,
            &events,
            "/computer preview",
            "preview"
        ));
        assert!(preview_visible(&app));
        app.state = RunState::AwaitingInteraction;
        assert!(!preview_visible(&app));
        app.state = RunState::Running;
        assert!(preview_visible(&app));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 5)).unwrap();
        terminal.draw(|frame| assert!(draw(&app, frame))).unwrap();
        let status: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 2)].symbol())
            .collect();
        assert!(status.starts_with("No active Computer Use session."));

        for (key, command) in [
            ('p', "/computer pause"),
            ('r', "/computer resume"),
            ('s', "/computer stop"),
        ] {
            let event = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
            assert!(
                matches!(handle_key(&mut app, event, 80), Action::RunCommand(actual) if actual == command)
            );
        }
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(!preview_visible(&app));
    }
}
