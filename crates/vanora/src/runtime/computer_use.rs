//! Foreground agent access to explicitly configured graphical test desktops.

mod export;
mod mcp;

pub(crate) use export::ExportContext;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    future::Future,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, Notify},
    time::{sleep, timeout},
};
use vanora_protocol::computer_use::{
    Access, AccessibilityTree, ErrorCode, Failure, Grant, HelperCommand, HelperReply,
    InvokableElement, Observation, Reply, Request, Scope, SessionInfo, SessionState, Source,
    TargetKind, valid_windows_desktop_sid, windows_desktop_pipe_path,
};

use crate::runtime::{
    CancellationToken, ComputerUseControl, DesktopLaunch, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision,
    computer_use_control::{ComputerUseLease, ObservationPermit, TakeoverRoute},
    computer_use_transport::{PriorityClose, Transport},
    model::{
        PiAssistantContent, PiImageContent, PiInputContent, PiTextContent, ToolCall, ToolSpec,
    },
};

pub(crate) const TOOL_NAME: &str = "computer_use";
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const CONFIG_FILENAME: &str = "computer-use.json";
const CONFIG_PATH_ENV: &str = "VANORA_COMPUTER_USE_CONFIG";
const GRANT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const GRANT_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Expose one configured test desktop to a local MCP client over private stdio.
pub async fn serve_computer_use_mcp(
    workspace: &Path,
    environment: &str,
    allow_control: bool,
    input: impl tokio::io::AsyncBufRead + Unpin,
    output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<()> {
    serve_computer_use_mcp_with_clipboard(
        workspace,
        environment,
        allow_control,
        false,
        input,
        output,
    )
    .await
}

/// Expose a configured test desktop with optional clipboard write access.
pub async fn serve_computer_use_mcp_with_clipboard(
    workspace: &Path,
    environment: &str,
    allow_control: bool,
    allow_clipboard_write: bool,
    input: impl tokio::io::AsyncBufRead + Unpin,
    output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<()> {
    let mut desktop = DesktopTool::for_workspace(workspace, ComputerUseControl::default())?
        .context("No test desktop is configured for this workspace.")?;
    let mut selected = desktop
        .environments
        .remove(environment)
        .context("The requested test desktop is not configured for this workspace.")?;
    ensure!(
        !allow_control || selected.control,
        "The selected test desktop only allows observation."
    );
    ensure!(
        !allow_clipboard_write || (allow_control && selected.clipboard_write),
        "MCP clipboard writes require control and clipboard write access for the test desktop."
    );
    selected.clipboard_write = allow_clipboard_write;
    desktop.environments = BTreeMap::from([(environment.to_owned(), selected)]);
    let maximum_access = if allow_control {
        Access::Control
    } else {
        Access::Observe
    };
    mcp::run(desktop, maximum_access, input, output).await
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    #[serde(default)]
    test_desktops: BTreeMap<String, Environment>,
    personal_desktop: Option<Environment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Environment {
    helper: Option<PathBuf>,
    args: Option<Vec<String>>,
    windows_pipe: Option<WindowsPipe>,
    workspace: PathBuf,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    clipboard_write: bool,
    launch: Option<DesktopLaunch>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WindowsPipe {
    name: String,
    helper_sid: String,
    session_id: u32,
}

enum HelperEndpoint<'a> {
    Process(&'a Path),
    WindowsPipe(&'a WindowsPipe),
}

impl Environment {
    fn endpoint(&self) -> Option<HelperEndpoint<'_>> {
        match (self.helper.as_deref(), self.windows_pipe.as_ref()) {
            (Some(path), None) if path.is_absolute() => Some(HelperEndpoint::Process(path)),
            (None, Some(pipe))
                if self.args.is_none()
                    && self.launch.is_none()
                    && pipe.session_id != 0
                    && windows_desktop_pipe_path(&pipe.name).is_some()
                    && valid_windows_desktop_sid(&pipe.helper_sid) =>
            {
                Some(HelperEndpoint::WindowsPipe(pipe))
            }
            _ => None,
        }
    }
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        };
        let mut contents = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut contents)?;
        ensure!(
            contents.len() as u64 <= MAX_CONFIG_BYTES,
            "desktop configuration is too large"
        );
        serde_json::from_slice(&contents).with_context(|| format!("parse {}", path.display()))
    }
}

fn desktop_config_path(override_path: Option<OsString>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute(),
            "{CONFIG_PATH_ENV} must be an absolute path"
        );
        return Ok(path);
    }
    Ok(crate::runtime::settings::user_settings_path()?.with_file_name(CONFIG_FILENAME))
}

/// Owns the helper connection for a foreground pass. Dropping the connection
/// revokes the lease, including on model changes, cancellation, and unwinding.
pub(crate) struct DesktopTool {
    environments: BTreeMap<String, Environment>,
    personal: Option<Environment>,
    control: ComputerUseControl,
    active: Option<ActiveDesktop>,
    closed: Option<Reply>,
    owner_holds: Option<Arc<AtomicBool>>,
}

struct ActiveDesktop {
    lease: ComputerUseLease,
    transport: Arc<Mutex<Option<Transport>>>,
    control_environment: Option<String>,
    clipboard_write: bool,
}

pub(crate) struct DesktopProcessGrant<'a> {
    pub(crate) id: &'a str,
    pub(crate) launch: Result<&'a DesktopLaunch, Failure>,
    pub(crate) lifetime: &'a CancellationToken,
    pub(crate) launch_cancellation: CancellationToken,
}

impl ActiveDesktop {
    fn new(
        mut transport: Transport,
        lease: ComputerUseLease,
        test_desktop: Option<(&str, Access)>,
        clipboard_write: bool,
        control: ComputerUseControl,
    ) -> Self {
        let wake = Arc::new(Notify::new());
        let pause = transport.enable_pause(lease.id.clone());
        let transport = Arc::new(Mutex::new(Some(transport)));
        let close = Arc::downgrade(&transport);
        lease.bind_takeover(pause.map(|pause| TakeoverRoute {
            pause,
            wake: Arc::clone(&wake),
            transport: close.clone(),
        }));
        let cancellation = lease.cancellation.clone();
        let session_id = lease.id.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    () = wake.notified() => {}
                    () = sleep(GRANT_CHECK_INTERVAL) => {}
                }
                let Some(slot) = close.upgrade() else { return };
                // Foreground requests already check the grant. Poll only an idle helper.
                let Ok(mut slot) = slot.try_lock() else {
                    continue;
                };
                let Some(transport) = slot.as_mut() else {
                    return;
                };
                if transport.flush_pause(&cancellation).await.is_err() {
                    control.stop_lease(&session_id);
                    slot.take();
                    return;
                }
                let status = timeout(
                    GRANT_CHECK_TIMEOUT,
                    transport.execute(
                        Request::Status {
                            desktop_session_id: session_id.clone(),
                        },
                        &cancellation,
                    ),
                )
                .await;
                if !matches!(status, Ok(Ok(HelperReply::Result {
                    result: Reply::Session { session, .. },
                })) if session.desktop_session_id == session_id && session.state != SessionState::Closed)
                {
                    control.stop_lease(&session_id);
                    slot.take();
                    return;
                }
            }
            if let Some(transport) = close.upgrade() {
                transport.lock().await.take();
            }
        });
        Self {
            lease,
            transport,
            control_environment: test_desktop
                .filter(|(_, access)| *access == Access::Control)
                .map(|(environment_id, _)| environment_id.to_owned()),
            clipboard_write,
        }
    }

    async fn request(
        &self,
        request: Request,
        cancellation: &CancellationToken,
    ) -> Result<HelperReply> {
        self.request_observed(request, cancellation, None, None)
            .await
    }

    async fn request_observed(
        &self,
        request: Request,
        cancellation: &CancellationToken,
        observation: Option<&ObservationPermit>,
        close: Option<&mut PriorityClose>,
    ) -> Result<HelperReply> {
        let lease_cancel = &self.lease.cancellation;
        with_cancellation(cancellation, lease_cancel, async {
            let mut transport = self.transport.lock().await;
            if observation.is_some_and(|permit| permit.cancellation.is_cancelled()) {
                return Ok(HelperReply::Error {
                    error: user_paused(),
                });
            }
            let transport = transport
                .as_mut()
                .context("The desktop session is closed.")?;
            transport
                .execute_interruptible(request, lease_cancel, close)
                .await
        })
        .await
    }
}

impl DesktopTool {
    pub(crate) fn for_workspace(root: &Path, control: ComputerUseControl) -> Result<Option<Self>> {
        Self::load_for_workspace(root, control, false)
    }

    pub(crate) fn for_host_task(
        workspace: &Path,
        control: ComputerUseControl,
    ) -> Result<Option<Self>> {
        Self::load_for_workspace(workspace, control, true)
    }

    fn load_for_workspace(
        workspace: &Path,
        control: ComputerUseControl,
        test_only: bool,
    ) -> Result<Option<Self>> {
        if !control.is_available() {
            return Ok(None);
        }
        #[cfg(test)]
        let override_path = control.test_config().map(PathBuf::into_os_string);
        #[cfg(not(test))]
        let override_path = None;
        let path =
            desktop_config_path(override_path.or_else(|| std::env::var_os(CONFIG_PATH_ENV)))?;
        let mut config = Config::load(&path)?;
        if config.test_desktops.is_empty() && config.personal_desktop.is_none() {
            return Ok(None);
        }
        let root = dunce::canonicalize(workspace)?;
        if test_only && root != workspace {
            return Ok(None);
        }
        config.test_desktops.retain(|name, environment| {
            !name.trim().is_empty() && matches_workspace(environment, &root, true)
        });
        let personal = config.personal_desktop.filter(|environment| {
            !test_only
                && control.local_target_selection_enabled()
                && matches_workspace(environment, &root, false)
        });
        Ok(
            (!config.test_desktops.is_empty() || personal.is_some()).then_some(Self {
                environments: config.test_desktops,
                personal,
                control,
                active: None,
                closed: None,
                owner_holds: None,
            }),
        )
    }

    pub(crate) fn definition(&self, export: bool) -> ToolSpec {
        definition(
            self.environments.keys().map(String::as_str).collect(),
            self.personal.is_some(),
            export,
            self.environments
                .values()
                .chain(self.personal.iter())
                .any(|environment| environment.control && environment.clipboard_write),
        )
    }

    pub(crate) async fn process_launch(
        &self,
        desktop_session_id: &str,
        cancellation: &CancellationToken,
    ) -> Option<DesktopProcessGrant<'_>> {
        let active = self.active.as_ref().filter(|active| {
            active.lease.id == desktop_session_id && !active.lease.cancellation.is_cancelled()
        })?;
        let observation = active.lease.observation()?;
        let session = active.lease.id.as_str();
        let environment = self
            .environments
            .get(active.control_environment.as_deref()?)?;
        if !environment.control {
            return None;
        }
        let launch = match (environment.launch.as_ref(), environment.endpoint()) {
            (_, Some(HelperEndpoint::WindowsPipe(_))) => Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "The registered Windows desktop has no verified process launcher in its graphical login.",
            )),
            (Some(launch @ DesktopLaunch::CurrentSession {}), Some(HelperEndpoint::Process(_)))
                if !cfg!(target_os = "linux") =>
            {
                Ok(launch)
            }
            (
                Some(
                    launch @ DesktopLaunch::X11 {
                        display,
                        xauthority,
                        ..
                    },
                ),
                Some(HelperEndpoint::Process(_)),
            ) if cfg!(target_os = "linux")
                && display
                    .strip_prefix(':')
                    .is_some_and(|number| number.parse::<u16>().is_ok())
                && xauthority.is_absolute() =>
            {
                Ok(launch)
            }
            _ => return None,
        };
        // A permission dialog may have outlasted the last successful desktop operation.
        let status = timeout(
            GRANT_CHECK_TIMEOUT,
            active.request(
                Request::Status {
                    desktop_session_id: session.to_owned(),
                },
                cancellation,
            ),
        )
        .await;
        if observation.cancellation.is_cancelled() {
            return None;
        }
        let state = match status {
            Ok(Ok(HelperReply::Result {
                result: Reply::Session { session: state, .. },
            })) if state.desktop_session_id == session
                && state.scope == Scope::TestDesktop
                && matches!(state.state, SessionState::Active | SessionState::Paused) =>
            {
                state
            }
            _ => {
                self.control.stop_lease(session);
                return None;
            }
        };
        if state.access != Access::Control {
            if launch.is_ok() {
                self.control.stop_lease(session);
            }
            return None;
        }
        Some(DesktopProcessGrant {
            id: session,
            launch,
            lifetime: &active.lease.cancellation,
            launch_cancellation: observation.cancellation,
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| !active.lease.cancellation.is_cancelled())
    }

    pub(crate) fn observation_generation(&self) -> Option<u64> {
        self.observation_permit().map(|permit| permit.generation)
    }

    pub(crate) fn observation_permit(&self) -> Option<ObservationPermit> {
        self.active.as_ref()?.lease.observation()
    }

    pub(crate) fn has_live_frame(&self) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        self.control
            .subscribe()
            .borrow()
            .as_ref()
            .is_some_and(|preview| preview.desktop_session_id == active.lease.id)
    }

    pub(crate) async fn execute(
        &mut self,
        arguments: &Value,
        cancellation: &CancellationToken,
        interaction: Option<&InteractionClient>,
        image_limits: Option<&crate::runtime::ModelImageResizeOptions>,
    ) -> Reply {
        self.execute_interruptible(arguments, cancellation, interaction, image_limits, None)
            .await
    }

    async fn execute_interruptible(
        &mut self,
        arguments: &Value,
        cancellation: &CancellationToken,
        interaction: Option<&InteractionClient>,
        image_limits: Option<&crate::runtime::ModelImageResizeOptions>,
        mut close: Option<&mut PriorityClose>,
    ) -> Reply {
        let request = match serde_json::from_value::<Request>(arguments.clone()) {
            Ok(request) => request,
            Err(_) => return failure(ErrorCode::InvalidRequest, "Invalid computer_use arguments."),
        };
        if matches!(request, Request::Open { .. }) {
            return self
                .open(request, cancellation, interaction, image_limits)
                .await;
        }
        let Some(active) = self.active.as_ref().filter(|active| {
            !active.lease.cancellation.is_cancelled()
                && request.desktop_session_id() == Some(active.lease.id.as_str())
        }) else {
            if let Some(closed @ Reply::Session { session, .. }) = &self.closed
                && matches!(request, Request::Close { .. } | Request::Status { .. })
                && request.desktop_session_id() == Some(session.desktop_session_id.as_str())
            {
                return closed.clone();
            }
            return failure(ErrorCode::SessionClosed, "The desktop session is closed.");
        };
        if request.uses_clipboard() && !active.clipboard_write {
            return failure(
                ErrorCode::PermissionDenied,
                "This desktop grant does not allow clipboard writes.",
            );
        }
        let status_command = matches!(request, Request::Status { .. });
        let observation = active.lease.observation();
        if observation.is_none() && !status_command {
            return Reply::Error {
                error: user_paused(),
            };
        }
        let input_command = request.sends_input();
        let result = active
            .request_observed(
                request,
                cancellation,
                observation.as_ref().filter(|_| !status_command),
                close.as_deref_mut(),
            )
            .await;
        let preempted = close.is_some_and(|close| close.started);
        let reply = match result {
            Ok(HelperReply::Result {
                result: Reply::Session { session, .. },
            }) if status_command => Reply::Session {
                session,
                frame: None,
            },
            Ok(HelperReply::Result { result })
                if status_command && !matches!(result, Reply::Error { .. }) =>
            {
                return failure(
                    ErrorCode::BackendUnavailable,
                    "The desktop helper returned an invalid status reply.",
                );
            }
            Ok(HelperReply::Result { result }) => result,
            Ok(HelperReply::Error { error }) => Reply::Error { error },
            Ok(_) | Err(_) => {
                self.active = None;
                return if input_command {
                    failure(
                        ErrorCode::DeliveryUnknown,
                        "The desktop connection ended before an input result was confirmed. Reopen and observe before issuing more input.",
                    )
                } else {
                    failure(
                        ErrorCode::BackendUnavailable,
                        "The desktop connection ended.",
                    )
                };
            }
        };
        if preempted {
            self.control.stop_lease(&active.lease.id);
            self.active = None;
            return match reply {
                Reply::Act { mut result } => {
                    if result.frame.take().is_some() {
                        result.observation = Observation::Skipped;
                    }
                    Reply::Act { result }
                }
                reply @ Reply::Error { .. } => reply,
                _ => failure(
                    ErrorCode::Cancelled,
                    "The desktop grant closed during input.",
                ),
            };
        }
        if observation
            .as_ref()
            .is_some_and(|permit| permit.cancellation.is_cancelled())
            && !status_command
        {
            return hide_interrupted_observation(reply);
        }
        if matches!(&reply, Reply::Error { .. })
            || matches!(&reply, Reply::Act { result } if result.error.is_some())
            || matches!(&reply, Reply::Observation { .. })
                && self
                    .control
                    .snapshot()
                    .is_some_and(|session| session.state == SessionState::Paused)
        {
            let status = active
                .request(
                    Request::Status {
                        desktop_session_id: active.lease.id.clone(),
                    },
                    cancellation,
                )
                .await;
            let Ok(HelperReply::Result {
                result: status @ Reply::Session { .. },
            }) = status
            else {
                self.active = None;
                return reply;
            };
            if let Some(permit) = &observation {
                active.lease.publish_current(&status, permit);
            }
            if matches!(&status, Reply::Session { session, .. } if session.state == SessionState::Closed)
            {
                self.closed = Some(status);
                self.active = None;
                return reply;
            }
        }
        if let Some(permit) = &observation
            && !active.lease.publish_current(&reply, permit)
            && !status_command
        {
            return hide_interrupted_observation(reply);
        }
        if matches!(&reply, Reply::Session { session, .. } if session.state == SessionState::Closed)
        {
            self.closed = Some(reply.clone());
            self.active = None;
        }
        reply
    }

    async fn open(
        &mut self,
        request: Request,
        cancellation: &CancellationToken,
        interaction: Option<&InteractionClient>,
        image_limits: Option<&crate::runtime::ModelImageResizeOptions>,
    ) -> Reply {
        let Request::Open {
            source,
            access,
            purpose,
            clipboard_write,
        } = request
        else {
            unreachable!("only open requests reach desktop authorization");
        };
        if clipboard_write && access != Access::Control {
            return failure(
                ErrorCode::InvalidRequest,
                "Clipboard writes require desktop control access.",
            );
        }
        if self
            .owner_holds
            .as_ref()
            .is_some_and(|hold| hold.load(Ordering::Acquire))
        {
            return Reply::Error {
                error: user_paused(),
            };
        }
        if self.is_active() {
            return failure(
                ErrorCode::DesktopBusy,
                "Close the active desktop session before opening another.",
            );
        }
        self.active = None;
        if purpose.trim().is_empty() || purpose.len() > 512 || purpose.chars().any(char::is_control)
        {
            return failure(
                ErrorCode::InvalidRequest,
                "Provide a short, non-empty purpose.",
            );
        }
        let (environment_id, environment) = match &source {
            Source::TestDesktop { environment_id } => (
                Some(environment_id.as_str()),
                self.environments.get(environment_id),
            ),
            Source::UserSelected {} => (None, self.personal.as_ref()),
        };
        let Some(environment) = environment else {
            return failure(
                ErrorCode::PermissionDenied,
                "This desktop is not configured for the current workspace.",
            );
        };
        if access == Access::Control && !environment.control {
            return failure(
                ErrorCode::PermissionDenied,
                "This desktop is configured for observation only.",
            );
        }
        if clipboard_write && !environment.clipboard_write {
            return failure(
                ErrorCode::PermissionDenied,
                "Clipboard write access is disabled for this desktop.",
            );
        }
        let Some(lease) = self.control.begin() else {
            return failure(
                ErrorCode::PermissionDenied,
                "Desktop access requires a private owner-controlled session.",
            );
        };
        let selection = if environment_id.is_none() {
            let Some(interaction) = interaction else {
                return failure(
                    ErrorCode::PermissionDenied,
                    "A local TUI must approve this source.",
                );
            };
            if let Err(error) = with_cancellation(
                cancellation,
                &lease.cancellation,
                confirm_local_desktop(
                    interaction,
                    access,
                    &purpose,
                    clipboard_write,
                    &lease.cancellation,
                ),
            )
            .await
            {
                return Reply::Error { error };
            }
            Some(interaction)
        } else {
            None
        };
        let (transport, reply) = match with_cancellation(
            cancellation,
            &lease.cancellation,
            start(
                environment,
                selection,
                access,
                clipboard_write,
                &lease,
                image_limits,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                if lease.cancellation.is_cancelled() {
                    return failure(ErrorCode::Cancelled, "Desktop selection cancelled.");
                }
                return match error.downcast::<Failure>() {
                    Ok(error) => Reply::Error { error },
                    Err(error) => failure(ErrorCode::BackendUnavailable, format!("{error:#}")),
                };
            }
        };
        if let Reply::Session { session, .. } = &reply
            && session.state == SessionState::Active
        {
            if cancellation.is_cancelled() || !lease.publish(&reply) {
                return failure(ErrorCode::Cancelled, "Desktop selection cancelled.");
            }
            self.owner_holds = Some(Arc::clone(&lease.owner_holds));
            self.active = Some(ActiveDesktop::new(
                transport,
                lease,
                environment_id.map(|id| (id, session.access)),
                clipboard_write && session.capabilities.clipboard_write,
                self.control.clone(),
            ));
        }
        reply
    }
}

fn matches_workspace(environment: &Environment, root: &Path, test_desktop: bool) -> bool {
    let available = match environment.endpoint() {
        Some(HelperEndpoint::Process(_)) => true,
        Some(HelperEndpoint::WindowsPipe(_)) => cfg!(windows) && test_desktop,
        None => false,
    };
    available
        && environment.workspace.is_absolute()
        && dunce::canonicalize(&environment.workspace).is_ok_and(|workspace| workspace == root)
}

async fn confirm_local_desktop(
    interaction: &InteractionClient,
    access: Access,
    purpose: &str,
    clipboard_write: bool,
    cancellation: &CancellationToken,
) -> Result<(), Failure> {
    let mut reason = match access {
        Access::Observe => "Share a selected window or display with the current model.",
        Access::Control => "Allow keyboard and mouse input on a selected display. The current model will receive its screenshots.",
    }.to_owned();
    reason.push_str(" If this source provides accessibility data, the model can also read its labels and visible text.");
    if cfg!(windows) {
        reason.push_str(" Choose the source in the Windows sharing dialog on the desktop host.");
    }
    confirm_desktop_permission(
        interaction,
        json!({"access":access,"purpose":purpose}),
        reason,
        "The user declined access to the desktop.",
        cancellation,
    )
    .await?;
    if clipboard_write {
        confirm_desktop_permission(
            interaction,
            json!({"clipboardWrite": true, "purpose": purpose}),
            "Allow the model to replace the text on this desktop's clipboard during this grant."
                .to_owned(),
            "The user declined clipboard write access.",
            cancellation,
        )
        .await?;
    }
    Ok(())
}

async fn confirm_desktop_permission(
    interaction: &InteractionClient,
    input: Value,
    reason: String,
    declined: &'static str,
    cancellation: &CancellationToken,
) -> Result<(), Failure> {
    let permission = interaction.request(InteractionKind::Permission {
        tool_name: TOOL_NAME.to_owned(),
        input,
        reason: Some(reason),
        prefix_rule: None,
        requested_by: None,
        owner_only: false,
    });
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(Failure::new(ErrorCode::Cancelled, "Desktop selection cancelled.")),
        answer = permission => match answer {
            Ok(InteractionResponse::Permission(PermissionDecision::AllowOnce | PermissionDecision::AllowSession)) => Ok(()),
            _ => Err(Failure::new(ErrorCode::PermissionDenied, declined)),
        }
    }
}

async fn select_local_desktop(
    transport: &mut Transport,
    interaction: &InteractionClient,
    access: Access,
    cancellation: &CancellationToken,
) -> Result<Option<Scope>> {
    let targets = match transport
        .request(HelperCommand::AvailableTargets, cancellation)
        .await?
    {
        HelperReply::Targets { targets } => targets,
        HelperReply::Error { error } => return Err(error.into()),
        _ => bail!("The desktop helper could not list available sources."),
    };
    let targets = targets
        .into_iter()
        .filter(|target| access == Access::Observe || target.kind == TargetKind::Display)
        .take(16)
        .collect::<Vec<_>>();
    ensure!(
        !targets.is_empty(),
        "No desktop source supports the requested access."
    );
    let choices = targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let title = target
                .title
                .chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect::<String>();
            let kind = match target.kind {
                TargetKind::Window => "Window",
                TargetKind::Display => "Display",
                TargetKind::Surface => "Shared source",
            };
            format!("{}. {kind} · {title}", index + 1)
        })
        .collect::<Vec<_>>();
    let answer = interaction.request(InteractionKind::Question {
        question: "Choose the desktop source to share with this run.".to_owned(),
        choices: choices
            .iter()
            .cloned()
            .chain(["Cancel".to_owned()])
            .collect(),
        // A single question read as typed text, the way it was asked before forms.
        questions: Vec::new(),
        target: None,
    });
    let answer = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Ok(None),
        answer = answer => answer?,
    };
    let InteractionResponse::Answer(answer) = answer else {
        return Ok(None);
    };
    Ok(choices
        .iter()
        .position(|choice| choice == &answer)
        .map(|index| {
            let target = &targets[index];
            let target_id = target.id.clone();
            match target.kind {
                TargetKind::Window | TargetKind::Surface => Scope::Target { target_id },
                TargetKind::Display => Scope::Display { target_id },
            }
        }))
}

async fn start(
    environment: &Environment,
    selection: Option<&InteractionClient>,
    access: Access,
    clipboard_write: bool,
    lease: &ComputerUseLease,
    image_limits: Option<&crate::runtime::ModelImageResizeOptions>,
) -> Result<(Transport, Reply)> {
    let cancellation = &lease.cancellation;
    let mut transport = match environment
        .endpoint()
        .context("invalid desktop helper configuration")?
    {
        HelperEndpoint::Process(helper) => {
            let args = environment
                .args
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            if let Some(launch) = environment.launch.as_ref().filter(|_| selection.is_none()) {
                Transport::start_with_desktop(helper, &args, cancellation, Some(launch)).await?
            } else {
                Transport::start(helper, &args, cancellation).await?
            }
        }
        HelperEndpoint::WindowsPipe(pipe) => {
            ensure!(
                selection.is_none(),
                "a Windows desktop pipe is available only for a configured test desktop"
            );
            Transport::connect_windows_pipe(
                &pipe.name,
                &pipe.helper_sid,
                pipe.session_id,
                cancellation,
            )
            .await?
        }
    };
    let max_image_width = image_dimension(image_limits.and_then(|limits| limits.max_width));
    let max_image_height = image_dimension(image_limits.and_then(|limits| limits.max_height));
    let use_native_picker = if selection.is_some() {
        route_native_selection(
            transport
                .native_selection_available(access, cancellation)
                .await?,
            cfg!(windows),
        )?
    } else {
        false
    };
    let command = if use_native_picker {
        HelperCommand::OpenNative {
            desktop_session_id: lease.id.clone(),
            access,
            clipboard_write,
            max_image_width,
            max_image_height,
        }
    } else {
        let scope = if let Some(selection) = selection {
            let Some(scope) =
                select_local_desktop(&mut transport, selection, access, cancellation).await?
            else {
                return Ok((
                    transport,
                    failure(ErrorCode::Cancelled, "No desktop source was selected."),
                ));
            };
            scope
        } else {
            Scope::TestDesktop
        };
        HelperCommand::Open {
            grant: Grant {
                desktop_session_id: lease.id.clone(),
                scope,
                access,
                clipboard_write,
                max_image_width,
                max_image_height,
            },
        }
    };
    let reply = match transport.request(command.clone(), cancellation).await? {
        HelperReply::Result { result } => result,
        HelperReply::Error { error } => Reply::Error { error },
        _ => bail!("unexpected desktop helper response"),
    };
    if let Reply::Session { session, frame } = &reply {
        ensure!(
            open_grant_matches(&command, session)
                && (!matches!(command, HelperCommand::OpenNative { .. }) || frame.is_some()),
            "desktop helper returned a different session grant"
        );
    } else if matches!(command, HelperCommand::OpenNative { .. }) {
        ensure!(
            matches!(reply, Reply::Error { .. }),
            "desktop helper did not return a native session grant"
        );
    }
    Ok((transport, reply))
}

fn route_native_selection(
    availability: Option<bool>,
    native_required: bool,
) -> Result<bool, Failure> {
    if native_required && availability == Some(false) {
        return Err(Failure::new(
            ErrorCode::CapabilityUnavailable,
            "The Windows system sharing dialog is unavailable.",
        ));
    }
    Ok(availability.unwrap_or(native_required))
}

fn open_grant_matches(command: &HelperCommand, session: &SessionInfo) -> bool {
    match command {
        HelperCommand::Open { grant } => {
            session.desktop_session_id == grant.desktop_session_id
                && session.access == grant.access
                && session.scope == grant.scope
                && (!session.capabilities.clipboard_write || grant.clipboard_write)
        }
        HelperCommand::OpenNative {
            desktop_session_id,
            access,
            clipboard_write,
            ..
        } => {
            if session.desktop_session_id != *desktop_session_id
                || session.access != *access
                || session.state != SessionState::Active
                || (session.capabilities.clipboard_write && !clipboard_write)
            {
                return false;
            }
            let Some(target) = &session.target else {
                return false;
            };
            if target.id.is_empty()
                || (*access == Access::Observe && session.capabilities != Default::default())
            {
                return false;
            }
            match (&session.scope, target.kind, access) {
                (Scope::Display { target_id }, TargetKind::Display, _) => *target_id == target.id,
                (
                    Scope::Target { target_id },
                    TargetKind::Window | TargetKind::Surface,
                    Access::Observe,
                ) => *target_id == target.id,
                _ => false,
            }
        }
        _ => false,
    }
}

async fn with_cancellation<T>(
    run: &CancellationToken,
    lease: &CancellationToken,
    operation: impl Future<Output = T>,
) -> T {
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = run.cancelled() => {
            lease.cancel();
            operation.await
        }
        result = &mut operation => result,
    }
}

fn image_dimension(limit: Option<u64>) -> u32 {
    limit.unwrap_or(1536).clamp(1, 1536) as u32
}

fn failure(code: ErrorCode, message: impl Into<String>) -> Reply {
    Reply::Error {
        error: Failure::new(code, message),
    }
}

fn user_paused() -> Failure {
    Failure::new(
        ErrorCode::UserPaused,
        "The owner paused Computer Use. Wait for the owner to resume it.",
    )
}

fn hide_interrupted_observation(reply: Reply) -> Reply {
    match reply {
        Reply::Act { mut result } => {
            if result.frame.take().is_some() {
                result.observation = Observation::Skipped;
            }
            Reply::Act { result }
        }
        Reply::Error { .. } => reply,
        _ => Reply::Error {
            error: user_paused(),
        },
    }
}

/// Tool history contains only response metadata. Desktop observations travel
/// separately to the active model request.
pub(crate) fn split_reply(
    reply: Reply,
    status: bool,
) -> Result<(Value, Option<PiInputContent>, bool)> {
    let mut reply = match reply {
        Reply::Accessibility { snapshot_id, tree } => {
            return split_accessibility(snapshot_id, tree, &[]);
        }
        Reply::AccessibilityInteractive {
            snapshot_id,
            tree,
            invokable,
        } => {
            return split_accessibility(snapshot_id, tree, &invokable);
        }
        reply => reply,
    };
    let is_error = matches!(&reply, Reply::Error { .. })
        || matches!(&reply, Reply::Act { result } if result.error.is_some());
    let include_host = status && matches!(&reply, Reply::Session { .. });
    let frame = match &mut reply {
        Reply::Session { frame, .. } => frame.as_mut(),
        Reply::Observation { frame } => Some(frame),
        Reply::Act { result } => result.frame.as_mut(),
        _ => None,
    };
    let frame = frame.map(|frame| {
        PiInputContent::Image(PiImageContent {
            data: std::mem::take(&mut frame.data),
            mime_type: frame.mime_type.clone(),
        })
    });
    let mut metadata = serde_json::to_value(reply)?;
    if include_host {
        // The agent and desktop helper run on this host, including when a remote client submitted the task.
        let hostname = gethostname::gethostname();
        let hostname: String = hostname
            .to_string_lossy()
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        let hostname = hostname.trim();
        metadata["executionHost"] = json!((!hostname.is_empty()).then_some(hostname));
    }
    for pointer in ["/frame", "/result/frame"] {
        if let Some(frame) = metadata.pointer_mut(pointer).and_then(Value::as_object_mut) {
            frame.remove("data");
        }
    }
    Ok((metadata, frame, is_error))
}

fn split_accessibility(
    snapshot_id: String,
    tree: AccessibilityTree,
    invokable: &[InvokableElement],
) -> Result<(Value, Option<PiInputContent>, bool)> {
    let summary = json!({
        "type": "accessibility",
        "nodeCount": tree.nodes.len(),
        "truncated": tree.truncated,
    });
    let mut observation = json!({"snapshotId": snapshot_id, "tree": tree});
    if !invokable.is_empty() {
        observation["invokable"] = json!(invokable);
    }
    let block = PiInputContent::Text(PiTextContent {
        text: serde_json::to_string(&observation)?,
        text_signature: None,
    });
    Ok((summary, Some(block), false))
}

pub(crate) fn redact_input(input: &Value) -> Value {
    let action = input["action"].as_str().filter(|action| {
        [
            "open",
            "status",
            "targets",
            "select",
            "observe",
            "accessibility",
            "act",
            "invoke",
            "close",
            "export",
        ]
        .contains(action)
    });
    if let Some(action) = action {
        json!({"action": action})
    } else {
        json!({})
    }
}

pub(crate) fn redact_assistant_message(message: &mut crate::runtime::model::Message) {
    if let crate::runtime::model::Message::Assistant {
        tool_calls, replay, ..
    } = message
    {
        for call in tool_calls.iter_mut().filter(|call| call.name == TOOL_NAME) {
            call.input = redact_input(&call.input);
            call.arguments_error = None;
        }
        for block in replay.iter_mut().flat_map(|message| &mut message.content) {
            if let PiAssistantContent::ToolCall(call) = block
                && call.name == TOOL_NAME
            {
                let input = Value::Object(std::mem::take(&mut call.arguments));
                call.arguments = redact_input(&input)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                call.arguments_error = None;
            }
        }
    }
}

pub(crate) fn recorded_call(call: &ToolCall) -> (Value, Option<String>) {
    if call.name == TOOL_NAME {
        (redact_input(&call.input), None)
    } else {
        (call.input.clone(), call.arguments_error.clone())
    }
}

fn definition(
    environments: Vec<&str>,
    personal: bool,
    export: bool,
    clipboard_write: bool,
) -> ToolSpec {
    let action = |name, mut properties: Value, required: &[&str]| {
        properties["action"] = json!({"const":name});
        let mut required = required.to_vec();
        required.push("action");
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    };
    let input = |name, mut properties: Value, required: &[&str]| {
        properties["type"] = json!({"const":name});
        let mut required = required.to_vec();
        required.push("type");
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    };
    let session = json!({"type":"string","description":"Desktop session ID returned by open."});
    let pixel = json!({"type":"integer","minimum":0});
    let pointer = json!({"x":pixel,"y":pixel});
    let point = json!({"type":"object","properties":pointer,"required":["x","y"],"additionalProperties":false});
    let frame = json!({"type":"string","description":"ID of the screenshot providing the coordinate space."});
    let mut sources = Vec::new();
    if !environments.is_empty() {
        sources.push(json!({"type":"object","properties":{"kind":{"const":"test_desktop"},"environmentId":{"enum":environments}},"required":["kind","environmentId"],"additionalProperties":false}));
    }
    if personal {
        sources.push(json!({"type":"object","properties":{"kind":{"const":"user_selected"}},"required":["kind"],"additionalProperties":false}));
    }
    let methods = if clipboard_write {
        json!(["keyboard", "paste"])
    } else {
        json!(["keyboard"])
    };
    let inputs = json!({"type":"array","minItems":1,"maxItems":8,"items":{"oneOf":[
        input("move",pointer.clone(),&["x","y"]),
        input("click",json!({"x":pixel,"y":pixel,"button":{"enum":["left","middle","right"]},"count":{"enum":[1,2]}}),&["x","y"]),
        input("drag",json!({"path":{"type":"array","minItems":2,"maxItems":64,"items":point}}),&["path"]),
        input("scroll",json!({"x":pixel,"y":pixel,"deltaX":{"type":"integer"},"deltaY":{"type":"integer"}}),&["x","y","deltaX","deltaY"]),
        input("keypress",json!({"key":{"type":"string"},"modifiers":{"type":"array","items":{"enum":["Ctrl","Shift","Alt","Meta"]}},"holdMs":pixel}),&["key"]),
        input("type",json!({"text":{"type":"string"},"method":{"enum":methods}}),&["text"]),
        input("wait",json!({"durationMs":pixel}),&["durationMs"])
    ]}});
    let mut open = json!({"source":{"type":"object","oneOf":sources},"access":{"enum":["observe","control"]},"purpose":{"type":"string"}});
    if clipboard_write {
        open["clipboardWrite"] = json!({"type":"boolean","description":"Request permission to replace the desktop clipboard. Requires control. Use the paste method only if the session advertises clipboardWrite."});
    }
    let mut spec = ToolSpec {
        name: TOOL_NAME.to_owned(),
        description: "Observe and control a graphical desktop configured for this workspace. Open an available desktop, select a target, and use a recent screenshot's frameId for mouse and keyboard input. Status reports the execution host and current grant. Use accessibility to read UI labels and visible text. If the snapshot lists invokable elements, invoke runs the chosen element's default action. Actions return an updated screenshot by default. Close the desktop when finished.".to_owned(),
        input_schema: json!({"type":"object","oneOf":[
            action("open",open,&["source","access","purpose"]),
            action("status",json!({"desktopSessionId":session}),&["desktopSessionId"]),
            action("targets",json!({"desktopSessionId":session}),&["desktopSessionId"]),
            action("select",json!({"desktopSessionId":session,"targetId":{"type":"string"}}),&["desktopSessionId","targetId"]),
            action("observe",json!({"desktopSessionId":session,"crop":{"type":"object","properties":{"frameId":frame,"x":pixel,"y":pixel,"width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"required":["frameId","x","y","width","height"],"additionalProperties":false}}),&["desktopSessionId"]),
            action("accessibility",json!({"desktopSessionId":session}),&["desktopSessionId"]),
            action("act",json!({"desktopSessionId":session,"frameId":frame,"actions":inputs,"observeAfter":{"type":"boolean"}}),&["desktopSessionId","frameId","actions"]),
            action("invoke",json!({"desktopSessionId":session,"snapshotId":{"type":"string"},"elementId":{"type":"string"},"observeAfter":{"type":"boolean"}}),&["desktopSessionId","snapshotId","elementId"]),
            action("close",json!({"desktopSessionId":session}),&["desktopSessionId"])
        ]}),
        constrained_sampling: None,
        execution_mode: None,
    };
    if export {
        spec.description.push_str(" When the user wants to keep the latest screenshot, export can save it to a new workspace PNG after user confirmation.");
        if let Some(actions) = spec.input_schema["oneOf"].as_array_mut() {
            actions.push(action(
                "export",
                json!({"desktopSessionId":session,"frameId":frame,"path":{"type":"string","description":"New PNG file path relative to the workspace."}}),
                &["desktopSessionId", "frameId", "path"],
            ));
        }
    }
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_configuration_accepts_only_absolute_overrides() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(CONFIG_FILENAME);
        assert_eq!(desktop_config_path(Some(path.clone().into()))?, path);
        for invalid in ["", "computer-use.json", "../computer-use.json"] {
            let error = desktop_config_path(Some(invalid.into())).unwrap_err();
            assert_eq!(
                error.to_string(),
                "VANORA_COMPUTER_USE_CONFIG must be an absolute path"
            );
        }
        Ok(())
    }

    #[test]
    fn windows_pipe_is_an_exclusive_test_desktop_endpoint() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = dunce::canonicalize(directory.path())?;
        let program = std::env::current_exe()?;
        let pipe = json!({
            "workspace": workspace,
            "windowsPipe": {
                "name": "fixture",
                "helperSid": "S-1-5-21-10-20-30-1000",
                "sessionId": 1,
            },
        });
        let endpoint: Environment = serde_json::from_value(pipe.clone())?;
        assert!(matches!(
            endpoint.endpoint(),
            Some(HelperEndpoint::WindowsPipe(_))
        ));
        assert_eq!(
            matches_workspace(&endpoint, &workspace, true),
            cfg!(windows)
        );
        assert!(!matches_workspace(&endpoint, &workspace, false));
        assert!(endpoint.launch.is_none());

        for (field, value) in [
            ("helper", json!(program)),
            ("args", json!([])),
            ("launch", json!({"kind": "current_session"})),
        ] {
            let mut mixed = pipe.clone();
            mixed[field] = value;
            let mixed: Environment = serde_json::from_value(mixed)?;
            assert!(mixed.endpoint().is_none(), "accepted conflicting {field}");
        }
        for (field, value) in [
            ("name", json!(r"\\remote\pipe\fixture")),
            ("helperSid", json!("invalid-sid")),
            ("sessionId", json!(0)),
        ] {
            let mut invalid = pipe.clone();
            invalid["windowsPipe"][field] = value;
            let invalid: Environment = serde_json::from_value(invalid)?;
            assert!(invalid.endpoint().is_none(), "accepted invalid {field}");
        }

        let config = directory.path().join(CONFIG_FILENAME);
        std::fs::write(
            &config,
            serde_json::to_vec(&json!({
                "testDesktops": {
                    "registered": pipe,
                    "original": {"workspace": workspace, "helper": program, "args": []},
                },
                "personalDesktop": pipe,
            }))?,
        )?;
        let control = ComputerUseControl::default();
        control.install_test_config(config);
        control.enable_local_target_selection();
        let desktop =
            DesktopTool::for_workspace(&workspace, control)?.context("configured desktop")?;
        assert!(desktop.environments.contains_key("original"));
        assert_eq!(
            desktop.environments.contains_key("registered"),
            cfg!(windows)
        );
        assert!(desktop.personal.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn approving_desktop_control_does_not_approve_clipboard_writes() {
        let (interaction, mut frontend) = InteractionClient::channel();
        let cancellation = CancellationToken::new();
        let approval = confirm_local_desktop(
            &interaction,
            Access::Control,
            "Verify application input",
            true,
            &cancellation,
        );
        let frontend = async {
            let Some(crate::runtime::InteractionEvent::Request(control)) = frontend.recv().await
            else {
                panic!("expected desktop control request");
            };
            assert!(
                matches!(control.kind(), InteractionKind::Permission { input, .. }
                if input["access"] == "control" && input.get("clipboardWrite").is_none())
            );
            control
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowSession,
                ))
                .unwrap();

            let Some(crate::runtime::InteractionEvent::Request(clipboard)) = frontend.recv().await
            else {
                panic!("expected clipboard permission request");
            };
            assert!(
                matches!(clipboard.kind(), InteractionKind::Permission { input, reason: Some(reason), .. }
                if input["clipboardWrite"] == true && reason.contains("replace"))
            );
            drop(clipboard);
        };
        let (approval, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(approval, frontend)
        })
        .await
        .unwrap();
        assert_eq!(approval.unwrap_err().code, ErrorCode::PermissionDenied);
    }
    use vanora_protocol::computer_use::Frame;

    #[test]
    fn native_selection_falls_back_only_when_a_local_picker_is_allowed() {
        assert!(route_native_selection(Some(true), false).unwrap());
        assert!(route_native_selection(Some(true), true).unwrap());
        assert!(!route_native_selection(Some(false), false).unwrap());
        assert_eq!(
            route_native_selection(Some(false), true).unwrap_err().code,
            ErrorCode::CapabilityUnavailable
        );
        assert!(!route_native_selection(None, false).unwrap());
        assert!(route_native_selection(None, true).unwrap());
    }

    #[test]
    fn native_grants_match_only_the_selected_source_and_access() {
        use vanora_protocol::computer_use::{Capabilities, Target};

        let command = |access| HelperCommand::OpenNative {
            desktop_session_id: "native".into(),
            access,
            clipboard_write: false,
            max_image_width: 120,
            max_image_height: 120,
        };
        let observe = command(Access::Observe);
        let control = command(Access::Control);
        let mut session = SessionInfo {
            desktop_session_id: "native".into(),
            access: Access::Observe,
            state: SessionState::Active,
            scope: Scope::Target {
                target_id: "selected".into(),
            },
            target: Some(Target {
                id: "selected".into(),
                title: "Fixture".into(),
                kind: TargetKind::Surface,
            }),
            capabilities: Capabilities::default(),
        };
        assert!(open_grant_matches(&observe, &session));
        assert!(!open_grant_matches(&control, &session));
        session.capabilities.pointer = true;
        assert!(!open_grant_matches(&observe, &session));
        session.access = Access::Control;
        assert!(!open_grant_matches(&control, &session));
        session.target.as_mut().unwrap().kind = TargetKind::Display;
        session.scope = Scope::Display {
            target_id: "selected".into(),
        };
        assert!(open_grant_matches(&control, &session));
        session.state = SessionState::Paused;
        assert!(!open_grant_matches(&control, &session));
        session.state = SessionState::Active;
        session.scope = Scope::Display {
            target_id: "other".into(),
        };
        assert!(!open_grant_matches(&control, &session));
        session.scope = Scope::TestDesktop;
        assert!(!open_grant_matches(&control, &session));
    }

    #[cfg(unix)]
    async fn closed_desktop_transport(lease: &ComputerUseLease) -> Result<Transport> {
        use vanora_protocol::computer_use::{
            Capabilities, HelperResponse, PROTOCOL_VERSION, SessionInfo,
        };

        let hello = serde_json::to_string(&HelperResponse {
            id: 1,
            reply: HelperReply::Hello {
                version: PROTOCOL_VERSION,
            },
        })?;
        let revoked = serde_json::to_string(&HelperResponse {
            id: 2,
            reply: HelperReply::Result {
                result: Reply::Session {
                    session: SessionInfo {
                        desktop_session_id: lease.id.clone(),
                        state: SessionState::Closed,
                        access: Access::Control,
                        scope: Scope::TestDesktop,
                        target: None,
                        capabilities: Capabilities::default(),
                    },
                    frame: None,
                },
            },
        })?;
        let body = r#"
IFS= read -r hello
printf '%s\n' "$1"
IFS= read -r status
case "$status" in *'"action":"status"'*) ;; *) exit 1 ;; esac
printf '%s\n' "$2"
while IFS= read -r ignored; do :; done
"#;
        let args = [
            "-eu".into(),
            "-c".into(),
            body.into(),
            "probe".into(),
            hello.into(),
            revoked.into(),
        ];
        Transport::start(Path::new("/bin/sh"), &args, &lease.cancellation).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backend_revocation_clears_an_idle_desktop_preview() -> Result<()> {
        use vanora_protocol::computer_use::{Capabilities, SessionInfo};

        let control = ComputerUseControl::default();
        let lease = control.begin().context("create desktop lease")?;
        lease.publish(&Reply::Session {
            session: SessionInfo {
                desktop_session_id: lease.id.clone(),
                state: SessionState::Active,
                access: Access::Control,
                scope: Scope::TestDesktop,
                target: None,
                capabilities: Capabilities::default(),
            },
            frame: Some(Frame {
                frame_id: "idle-frame".into(),
                width: 1,
                height: 1,
                mime_type: "image/png".into(),
                data: "fixture".into(),
            }),
        });
        let mut previews = control.subscribe();
        assert!(previews.borrow_and_update().is_some());
        let cancellation = lease.cancellation.clone();
        let transport = closed_desktop_transport(&lease).await?;
        let active = ActiveDesktop::new(transport, lease, None, false, control.clone());
        timeout(Duration::from_secs(4), previews.changed()).await??;
        assert!(previews.borrow_and_update().is_none());
        assert!(cancellation.is_cancelled());
        assert!(control.snapshot().is_none());
        assert!(active.transport.lock().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn registered_windows_launch_refusal_requires_a_live_matching_control_grant() -> Result<()>
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream, duplex};
        use vanora_protocol::computer_use::{
            Capabilities, HelperRequest, HelperResponse, PROTOCOL_VERSION, SessionInfo,
        };

        let control = ComputerUseControl::default();
        let lease = control.begin().context("create desktop lease")?;
        let id = lease.id.clone();
        let (runtime, helper) = duplex(4096);
        let helper_id = id.clone();
        let helper = tokio::spawn(async move {
            let mut helper = BufStream::new(helper);
            let mut replies = vec![HelperReply::Hello {
                version: PROTOCOL_VERSION,
            }];
            for (access, state) in [
                (Access::Observe, SessionState::Active),
                (Access::Control, SessionState::Active),
                (Access::Control, SessionState::Closed),
            ] {
                replies.push(HelperReply::Result {
                    result: Reply::Session {
                        session: SessionInfo {
                            desktop_session_id: helper_id.clone(),
                            state,
                            access,
                            scope: Scope::TestDesktop,
                            target: None,
                            capabilities: Capabilities::default(),
                        },
                        frame: None,
                    },
                });
            }
            for reply in replies {
                let mut line = String::new();
                helper.read_line(&mut line).await?;
                let request: HelperRequest = serde_json::from_str(&line)?;
                match reply {
                    HelperReply::Hello { version } => {
                        assert_eq!(request.command, HelperCommand::Hello { version });
                    }
                    _ => assert!(matches!(
                        request.command,
                        HelperCommand::Execute {
                            request: Request::Status { desktop_session_id },
                            ..
                        } if desktop_session_id == helper_id
                    )),
                }
                let reply = serde_json::to_string(&HelperResponse {
                    id: request.id,
                    reply,
                })?;
                helper.write_all(format!("{reply}\n").as_bytes()).await?;
                helper.flush().await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let transport = Transport::from_test_stream(runtime, &lease.cancellation).await?;
        let workspace = tempfile::tempdir()?;
        let desktop = DesktopTool {
            environments: BTreeMap::from([(
                "fixture".to_owned(),
                Environment {
                    helper: None,
                    args: None,
                    windows_pipe: Some(WindowsPipe {
                        name: "fixture".to_owned(),
                        helper_sid: "S-1-5-21-10-20-30-1000".to_owned(),
                        session_id: 1,
                    }),
                    workspace: workspace.path().to_owned(),
                    control: true,
                    clipboard_write: false,
                    launch: None,
                },
            )]),
            personal: None,
            control: control.clone(),
            active: Some(ActiveDesktop::new(
                transport,
                lease,
                Some(("fixture", Access::Control)),
                false,
                control,
            )),
            closed: None,
            owner_holds: None,
        };
        let cancellation = CancellationToken::new();
        assert!(
            desktop
                .process_launch("unrelated", &cancellation)
                .await
                .is_none()
        );
        assert!(desktop.process_launch(&id, &cancellation).await.is_none());
        assert!(desktop.is_active(), "a live observation grant may continue");
        let grant = desktop
            .process_launch(&id, &cancellation)
            .await
            .context("identify the live registered Windows grant")?;
        assert!(matches!(
            grant.launch,
            Err(error) if error.code == ErrorCode::CapabilityUnavailable
                && error.message.contains("graphical login")
        ));
        assert!(desktop.process_launch(&id, &cancellation).await.is_none());
        assert!(!desktop.is_active(), "the expired grant must be revoked");
        assert!(desktop.process_launch(&id, &cancellation).await.is_none());
        helper.await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_launch_rechecks_the_grant_before_using_the_desktop() -> Result<()> {
        let control = ComputerUseControl::default();
        let lease = control.begin().context("create desktop lease")?;
        let id = lease.id.clone();
        let transport = closed_desktop_transport(&lease).await?;
        let cancellation = CancellationToken::new();
        let launch = if cfg!(target_os = "linux") {
            DesktopLaunch::X11 {
                display: ":91".into(),
                xauthority: "/tmp/fixture-Xauthority".into(),
                accessibility_bus: None,
            }
        } else {
            DesktopLaunch::CurrentSession {}
        };
        let desktop = DesktopTool {
            environments: BTreeMap::from([(
                "fixture".into(),
                Environment {
                    helper: Some("/bin/sh".into()),
                    args: None,
                    windows_pipe: None,
                    workspace: "/tmp".into(),
                    control: true,
                    clipboard_write: false,
                    launch: Some(launch),
                },
            )]),
            personal: None,
            control: control.clone(),
            active: Some(ActiveDesktop {
                lease,
                transport: Arc::new(Mutex::new(Some(transport))),
                control_environment: Some("fixture".into()),
                clipboard_write: false,
            }),
            closed: None,
            owner_holds: None,
        };
        assert!(desktop.is_active());
        assert!(
            desktop
                .process_launch("unrelated", &cancellation)
                .await
                .is_none()
        );
        assert!(desktop.is_active());
        assert!(desktop.process_launch(&id, &cancellation).await.is_none());
        assert!(!desktop.is_active());
        Ok(())
    }

    #[test]
    fn desktop_observations_keep_coordinate_metadata_without_serializing_pixels() -> Result<()> {
        let reply = Reply::Observation {
            frame: Frame {
                frame_id: "frame-7".into(),
                width: 1280,
                height: 800,
                mime_type: "image/png".into(),
                data: "only-for-model".into(),
            },
        };
        let (report, image, is_error) = split_reply(reply, false)?;
        assert!(!is_error);
        assert_eq!(report["frame"]["frameId"], "frame-7");
        assert_eq!(report["frame"]["width"], 1280);
        assert!(report["frame"].get("data").is_none());
        assert!(
            matches!(image, Some(PiInputContent::Image(image)) if image.data == "only-for-model")
        );
        Ok(())
    }

    #[test]
    fn accessibility_labels_are_sent_only_as_a_live_observation() -> Result<()> {
        use vanora_protocol::computer_use::AccessibilityNode;

        let tree = AccessibilityTree {
            nodes: vec![AccessibilityNode {
                depth: 0,
                role: "AXStaticText".into(),
                label: Some("private-window-label".into()),
                text: Some("private-ui-text".into()),
            }],
            truncated: false,
        };
        for (reply, interactive) in [
            (
                Reply::Accessibility {
                    snapshot_id: "private-snapshot".into(),
                    tree: tree.clone(),
                },
                false,
            ),
            (
                Reply::AccessibilityInteractive {
                    snapshot_id: "private-snapshot".into(),
                    tree,
                    invokable: vec![InvokableElement {
                        node_index: 0,
                        element_id: "private-element".into(),
                    }],
                },
                true,
            ),
        ] {
            let (metadata, observation, is_error) = split_reply(reply, false)?;
            assert!(!is_error);
            assert_eq!(
                metadata,
                json!({"type":"accessibility","nodeCount":1,"truncated":false})
            );
            let Some(PiInputContent::Text(text)) = observation else {
                bail!("expected live accessibility observation");
            };
            let observation: Value = serde_json::from_str(&text.text)?;
            assert_eq!(
                observation["tree"]["nodes"][0]["label"],
                "private-window-label"
            );
            assert_eq!(observation["tree"]["nodes"][0]["text"], "private-ui-text");
            assert_eq!(observation["snapshotId"], "private-snapshot");
            if interactive {
                assert_eq!(
                    observation["invokable"][0],
                    json!({"nodeIndex":0,"elementId":"private-element"})
                );
            } else {
                assert!(observation.get("invokable").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn desktop_input_summary_omits_text_and_transient_handles() {
        let input = json!({
            "action": "act",
            "desktopSessionId": "private-session",
            "frameId": "observation-1",
            "actions": [{"type": "type", "text": "private text"}]
        });
        assert_eq!(redact_input(&input), json!({"action": "act"}));
        assert_eq!(
            redact_input(&json!({
                "action": "invoke", "desktopSessionId": "private-session",
                "snapshotId": "private-snapshot", "elementId": "private-element"
            })),
            json!({"action": "invoke"})
        );
        assert_eq!(
            redact_input(&json!({"action": "arbitrary text"})),
            json!({})
        );
    }
}
