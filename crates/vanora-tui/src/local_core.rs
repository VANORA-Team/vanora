//! The Core that runs this terminal's conversations when it does not connect
//! to a named host.
//!
//! Every conversation runs in a Core, and this terminal UI is one of its
//! clients. Every launch uses the shared Core in the background, the one
//! phones and other terminals reach too, so a conversation shows the same
//! live state everywhere; options that configure a whole Core travel with
//! each conversation this terminal opens. Only `--no-daemon` runs a private
//! Core inside this process instead. Both are reached through the same client
//! path; only where the Core runs differs.

use super::*;
use std::{ffi::OsString, future::Future, pin::Pin};

/// A Core the CLI started inside this process for `--no-daemon`.
pub struct EmbeddedCore {
    /// The owner connection to the Core's private loopback endpoint.
    pub peer: RemotePeer,
    /// Asks the Core to stop.
    pub stop: tokio::sync::oneshot::Sender<()>,
    /// Finishes once the Core stopped and its session workers saved their state.
    pub stopped: JoinHandle<Result<()>>,
}

impl EmbeddedCore {
    /// Stop serving and wait for the session workers to finish their writes.
    pub(crate) async fn shutdown(self) {
        let _ = self.stop.send(());
        match self.stopped.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("vanora-tui: the embedded Core stopped with {error:#}"),
            Err(error) => eprintln!("vanora-tui: the embedded Core task failed: {error}"),
        }
    }
}

/// Starts a Core inside this process from `vanora serve` options.
pub type StartEmbeddedCore =
    fn(Vec<OsString>) -> Pin<Box<dyn Future<Output = Result<EmbeddedCore>> + Send>>;

/// What a Core-backed mode knows about a Core on this machine, as opposed to
/// a Core on a named host.
#[derive(Clone, Debug)]
pub(crate) struct LocalCoreInfo {
    /// How to reach the shared Core again after it restarted; `None` while
    /// this process hosts the Core (`--no-daemon`).
    pub(crate) shared: Option<SharedCoreReconnect>,
    /// Launch options applied to the first conversation and every new tab.
    pub(crate) overrides: LaunchOverrides,
    /// Options that configure a whole Core, which the shared Core applies to
    /// each conversation this terminal opens; empty when there are none.
    pub(crate) launch: Vec<String>,
    /// The folder this terminal was started in, where a conversation opened
    /// without one goes: the shared Core's own start folder is another
    /// terminal's.
    pub(crate) workspace: String,
}

/// Builds a fresh owner connection to the shared Core.
///
/// The shared Core publishes a new endpoint and owner token each time it
/// starts: when it crashed, when `vanora daemon` restarted it, or when a Core
/// started by an older Vanora was replaced. A tab that
/// lost its connection reads the published endpoint again instead of
/// retrying the old one forever.
#[derive(Clone, Debug)]
pub(crate) struct SharedCoreReconnect {
    pub(crate) owner: fn() -> Result<RemotePeer>,
    pub(crate) participant_name: Option<String>,
    /// Every tab reads the endpoint for itself, and this is where they find
    /// the connection the first of them opened to the new Core.
    pub(crate) connection: SharedConnection,
}

impl SharedCoreReconnect {
    /// The owner connection to the Core the discovery file names now.
    ///
    /// Reconnection only polls the discovery file and never restarts a Core
    /// that the user explicitly stopped.
    pub(crate) async fn peer(&self) -> Result<RemotePeer> {
        let owner = self.owner;
        let peer = tokio::task::spawn_blocking(owner)
            .await
            .context("read the shared Core endpoint")??;
        // The owner token grants owner access, as it did for the first
        // connection.
        let peer = peer.with_shared_connection(self.connection.clone());
        let peer = crate::session::terminal_client(peer, true);
        match self.participant_name.as_deref() {
            Some(name) => peer.with_participant_name(name),
            None => Ok(peer),
        }
    }
}

/// The Core this terminal uses for conversations it starts itself.
pub(crate) struct LocalCore {
    pub(crate) peer: RemotePeer,
    /// Present while this process hosts the Core; dropping it stops the Core.
    pub(crate) embedded: Option<EmbeddedCore>,
    /// Why this terminal runs its own Core although it did not ask to.
    pub(crate) notice: Option<String>,
    /// Options the shared Core applies to each conversation this terminal
    /// opens; see [`LocalCoreInfo::launch`].
    pub(crate) launch: Vec<String>,
}

/// The provider this invocation selects: `--provider`, else `VANORA_PROVIDER`
/// in this terminal's environment. The shared Core was started from another
/// environment, so the terminal passes it on rather than leaving it unread.
fn requested_provider(args: &Args) -> Option<String> {
    args.provider.clone().or_else(|| {
        env::var("VANORA_PROVIDER")
            .ok()
            .filter(|provider| !provider.trim().is_empty())
    })
}

/// `--api-key`, else `VANORA_API_KEY` in this terminal's environment when a
/// provider is selected, which is when the runtime would read it.
fn requested_api_key(args: &Args) -> Option<String> {
    args.api_key.clone().or_else(|| {
        requested_provider(args)?;
        env::var("VANORA_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())
    })
}

/// An option of this invocation that configures a whole Core, if any.
///
/// The shared Core started before this terminal, so it applies these options
/// to each conversation the terminal opens instead: the terminal sends them
/// with every new conversation. Options the Core can change in a running
/// conversation travel as [`LaunchOverrides`].
pub(crate) fn whole_core_option(args: &Args) -> Option<&'static str> {
    let provider = requested_provider(args);
    [
        (args.api.is_some(), "--api"),
        (requested_api_key(args).is_some(), "--api-key"),
        (args.base_url.is_some(), "--base-url"),
        (
            args.google_cloud_project.is_some(),
            "--google-cloud-project",
        ),
        (
            args.google_cloud_location.is_some(),
            "--google-cloud-location",
        ),
        (
            provider.is_some() && args.model.is_none(),
            "--provider without --model",
        ),
        // A model ID without a provider names a model of the default
        // provider, which the Core resolves when it opens the conversation.
        (
            provider.is_none() && args.model.is_some(),
            "--model without --provider",
        ),
        (!args.models.is_empty(), "--models"),
        (args.permission_mode.is_some(), "--permission-mode"),
        (args.action_review.is_some(), "--action-review"),
        (!args.plugins.is_empty(), "--plugin"),
        (args.no_plugins, "--no-plugins"),
        (args.trust_project, "--trust-project"),
    ]
    .into_iter()
    .find_map(|(present, flag)| present.then_some(flag))
}

/// The `vanora serve` options that configure an embedded Core like this
/// invocation configured the local agent before every conversation ran in a
/// Core.
pub(crate) fn embedded_core_argv(args: &Args, tool_dir: &Path) -> Vec<OsString> {
    let mut argv = Vec::<OsString>::new();
    let mut push = |flag: &str, value: OsString| {
        argv.push(flag.into());
        argv.push(value);
    };
    push("--tool-dir", tool_dir.as_os_str().to_owned());
    let provider = requested_provider(args);
    let api_key = requested_api_key(args);
    for (flag, value) in [
        ("--provider", provider.as_deref()),
        ("--model", args.model.as_deref()),
        ("--base-url", args.base_url.as_deref()),
        (
            "--google-cloud-project",
            args.google_cloud_project.as_deref(),
        ),
        (
            "--google-cloud-location",
            args.google_cloud_location.as_deref(),
        ),
        ("--api-key", api_key.as_deref()),
        ("--permissions", args.permission_preset.as_deref()),
        ("--sandbox-mode", args.sandbox_mode.as_deref()),
        ("--action-review", args.action_review.as_deref()),
    ] {
        if let Some(value) = value {
            push(flag, value.into());
        }
    }
    if let Some(api) = args.api {
        push("--api", api.as_str().into());
    }
    if let Some(thinking) = args.thinking
        && let Some(value) = thinking.to_possible_value()
    {
        push("--thinking", value.get_name().into());
    }
    if let Some(mode) = args.permission_mode
        && let Some(value) = mode.to_possible_value()
    {
        push("--permission-mode", value.get_name().into());
    }
    if let Some(policy) = &args.approval_policy {
        push("--approval-policy", policy.to_string().into());
    }
    for patterns in &args.models {
        push("--models", patterns.into());
    }
    for plugin in &args.plugins {
        push("--plugin", plugin.as_os_str().to_owned());
    }
    if let Some(agent_dir) = &args.agent_dir {
        push("--agent-dir", agent_dir.as_os_str().to_owned());
    }
    if args.auto_review {
        argv.push("--auto-review".into());
    }
    if args.ultracode {
        argv.push("--ultracode".into());
    }
    if args.trust_project {
        argv.push("--trust-project".into());
    }
    if args.no_plugins {
        argv.push("--no-plugins".into());
    }
    argv
}

/// Start or reach the Core for this invocation.
///
/// Every launch uses the shared Core unless `--no-daemon` asks for a private
/// one; options that configure a whole Core travel with each conversation
/// (see [`whole_core_option`]). A shared Core that cannot be started or
/// reached falls back to a private one, with a notice, so a broken background
/// process never keeps the terminal UI from opening. That includes a Core of
/// another Vanora version, which can still be running after an upgrade;
/// `vanora daemon stop` lets the next terminal start one of this version.
pub(crate) async fn start_local_core(
    args: &Args,
    tool_dir: &Path,
    owner: fn() -> Result<RemotePeer>,
    start_embedded: StartEmbeddedCore,
) -> Result<LocalCore> {
    let mut notice = None;
    if !args.no_daemon {
        match usable_shared_core(owner).await {
            Ok(peer) => {
                let launch = if whole_core_option(args).is_some() {
                    embedded_core_argv(args, tool_dir)
                        .into_iter()
                        .map(|option| {
                            option.into_string().map_err(|option| {
                                anyhow::anyhow!("the launch option {option:?} is not valid UTF-8")
                            })
                        })
                        .collect::<Result<_>>()?
                } else {
                    Vec::new()
                };
                return Ok(LocalCore {
                    peer,
                    embedded: None,
                    notice: None,
                    launch,
                });
            }
            Err(error) if args.daemon => return Err(error),
            Err(error) => {
                notice = Some(format!(
                    "Running without the shared Core: {}. Other terminals and devices cannot see these conversations.",
                    sanitize_terminal_text(&format!("{error:#}"))
                ));
            }
        }
    }
    let embedded = start_embedded(embedded_core_argv(args, tool_dir)).await?;
    Ok(LocalCore {
        peer: embedded.peer.clone(),
        embedded: Some(embedded),
        notice,
        launch: Vec::new(),
    })
}

/// The shared Core, when this version of Vanora started it.
async fn usable_shared_core(owner: fn() -> Result<RemotePeer>) -> Result<RemotePeer> {
    // Starting the Core waits for it to publish its endpoint, up to seconds,
    // so it runs off the async runtime and the startup screen keeps drawing.
    let peer = tokio::task::spawn_blocking(move || shared_core_peer(owner))
        .await
        .context("reach the shared Core")??;
    peer.list_sessions()
        .await
        .context("the shared Core does not serve this version of Vanora")?;
    Ok(peer)
}

/// The owner connection to the shared Core, starting the Core when it is not
/// running. It blocks while the Core starts.
pub(crate) fn shared_core_peer(owner: fn() -> Result<RemotePeer>) -> Result<RemotePeer> {
    let endpoint = resolve_daemon_endpoint()?;
    // A Core another Vanora started would ignore the options this terminal
    // sends with each conversation and reject the commands it added.
    let ours = vanora_core::runtime::daemon::core_identity();
    if endpoint.core_identity.as_deref() != Some(ours.as_str()) {
        bail!(
            "the shared Core was started by {}, not this Vanora ({ours}); `vanora daemon stop` lets the next terminal start one of this version",
            endpoint.core_identity.as_deref().map_or_else(
                || "an older Vanora".to_owned(),
                |identity| format!("Vanora {identity}")
            )
        );
    }
    owner()
}

/// Reads the shared Core's published endpoint, starting the Core when the
/// discovery file is missing or names a Core that is gone.
fn resolve_daemon_endpoint() -> Result<vanora_core::runtime::daemon::DaemonEndpoint> {
    use vanora_core::runtime::daemon;
    let path = daemon::daemon_file_path()?;
    if let Ok(Some(endpoint)) = daemon::read_daemon_endpoint(&path)
        && daemon::endpoint_is_running(&endpoint)
    {
        return Ok(endpoint);
    }
    start_shared_core(&path)?;
    daemon::read_daemon_endpoint(&path)?
        .filter(daemon::endpoint_is_running)
        .context("the shared Core did not publish its endpoint")
}

/// Run `vanora daemon start`, which waits for the endpoint and reports its own
/// log on failure, so this needs no second wait loop.
fn start_shared_core(path: &Path) -> Result<()> {
    let executable = env::current_exe().context("locate the vanora executable")?;
    // Its error output goes to a file, not a pipe: on Windows the Core it
    // starts inherits every inheritable handle of `vanora daemon start`, a pipe
    // included, and would keep the pipe open for as long as it runs.
    let mut errors = tempfile::tempfile().context("create the shared Core start log")?;
    let mut command = std::process::Command::new(executable);
    command
        .env_remove(vanora_core::runtime::OSC7577_TOKEN_ENV)
        // The Core publishes where this terminal reads, for the same
        // `--agent-dir`.
        .env(vanora_core::runtime::daemon::DAEMON_FILE_ENV, path)
        .args(["daemon", "start"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(
            errors
                .try_clone()
                .context("share the shared Core start log")?,
        );
    if let Some(agent_dir) = vanora_core::runtime::explicit_agent_dir() {
        command.env("VANORA_AGENT_DIR", agent_dir);
    }
    let status = command.status().context("start the shared Core")?;
    if !status.success() {
        use std::io::{Read as _, Seek as _};
        let mut output = String::new();
        let _ = errors.rewind();
        let _ = errors.read_to_string(&mut output);
        bail!("could not start the shared Core: {}", output.trim());
    }
    Ok(())
}

/// Launch options that the shared Core applies to one conversation.
///
/// They apply to the conversation this invocation opens and to every new tab,
/// the way they applied to the local agent before conversations ran in a
/// Core. Conversations opened later with `/resume` keep their own settings.
#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchOverrides {
    model: Option<(String, String)>,
    thinking: Option<ThinkingSelection>,
    permissions: Option<LaunchPermissions>,
    /// `--permission-mode`; it wins over the saved default permissions, even
    /// when it asks for approval.
    permission_mode: Option<PermissionMode>,
    ultracode: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchPermissions {
    pub(crate) preset: Option<vanora_core::protocol::PermissionPreset>,
    pub(crate) sandbox_mode: Option<vanora_core::protocol::SandboxMode>,
    pub(crate) approval_policy: Option<vanora_core::protocol::ApprovalPolicy>,
    pub(crate) auto_review: Option<bool>,
    pub(crate) network_access: Option<bool>,
}

impl LaunchOverrides {
    pub(crate) fn from_args(args: &Args) -> Result<Self> {
        let model = match (requested_provider(args), &args.model) {
            (Some(provider), Some(model)) => Some((provider, model.clone())),
            _ => None,
        };
        let preset = args
            .permission_preset
            .as_deref()
            .map(|preset| {
                serde_json::from_value(serde_json::Value::String(preset.to_owned()))
                    .with_context(|| format!("unknown permission preset {preset:?}"))
            })
            .transpose()?;
        let sandbox_mode = args
            .sandbox_mode
            .as_deref()
            .map(|mode| {
                serde_json::from_value(serde_json::Value::String(mode.to_owned()))
                    .with_context(|| format!("unknown sandbox mode {mode:?}"))
            })
            .transpose()?;
        let approval_policy = args.approval_policy.map(Into::into);
        let auto_review = args.auto_review.then_some(true);
        let permissions = (preset.is_some()
            || sandbox_mode.is_some()
            || approval_policy.is_some()
            || auto_review.is_some())
        .then_some(LaunchPermissions {
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
            network_access: None,
        });
        Ok(Self {
            model,
            thinking: args.thinking.map(ThinkingArg::selection),
            permissions,
            permission_mode: args.permission_mode.map(Into::into),
            ultracode: args.ultracode,
        })
    }

    /// The permissions a new conversation starts with: this launch's, with
    /// the user's saved `defaultPermissions` preset when the launch names no
    /// preset. The default is read as each conversation opens, so one chosen
    /// in `/settings` applies to the next tab.
    fn permissions(&self) -> Option<LaunchPermissions> {
        let mut permissions = self.permissions.clone();
        if self.permission_mode.is_none()
            && permissions
                .as_ref()
                .is_none_or(|permissions| permissions.preset.is_none())
            && let Some(preset) = preferences::current().default_permissions
        {
            permissions.get_or_insert_default().preset =
                Some(vanora_core::runtime::session_rpc::permissions::rpc_permission_preset(preset));
        }
        permissions
    }

    /// Queue the overrides on the worker of a tab that shows a new
    /// conversation. They reach the Core before any prompt, since the tab
    /// cannot submit one before its worker connects.
    pub(crate) fn apply(&self, tab: &Tab) {
        self.apply_with(tab, self.permissions());
    }

    /// Queue this launch's own overrides on a tab that resumed a
    /// conversation, which keeps the permissions it recorded otherwise.
    pub(crate) fn apply_to_resumed(&self, tab: &Tab) {
        self.apply_with(tab, self.permissions.clone());
    }

    /// Queue the permissions of a new conversation on a tab that shows an
    /// imported one, which brings none of its own but keeps its model.
    pub(crate) fn apply_to_imported(&self, tab: &Tab) {
        use vanora_core::protocol::PermissionPreset;

        let mut permissions = self.permissions();
        // A new conversation takes `--permission-mode` from its launch options.
        if let Some(mode) = self.permission_mode
            && permissions
                .as_ref()
                .is_none_or(|permissions| permissions.preset.is_none())
        {
            permissions.get_or_insert_default().preset = Some(match mode {
                PermissionMode::Allow => PermissionPreset::FullAccess,
                PermissionMode::Ask => PermissionPreset::AskForApproval,
                PermissionMode::ReadOnly => PermissionPreset::ReadOnly,
            });
        }
        if let Some(permissions) = permissions {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::LaunchPermissions(permissions));
        }
        if self.ultracode {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::Agent(AgentSettingRequest {
                    command: String::new(),
                    sync_id: 0,
                    setting: AutoAgentSetting::Ultracode,
                    enabled: true,
                }));
        }
    }

    fn apply_with(&self, tab: &Tab, permissions: Option<LaunchPermissions>) {
        if let Some((provider, model_id)) = &self.model {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::Model(ModelSwitchRequest {
                    command: String::new(),
                    provider: provider.clone(),
                    model_id: model_id.clone(),
                    speed: ModelSpeed::default(),
                }));
        }
        if let Some(selection) = self.thinking {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::Thinking(ThinkingLevelRequest {
                    command: String::new(),
                    selection,
                }));
        }
        if let Some(permissions) = permissions {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::LaunchPermissions(permissions));
        }
        if self.ultracode {
            let _ = tab
                .setting_tx
                .send(SessionSettingRequest::Agent(AgentSettingRequest {
                    command: String::new(),
                    sync_id: 0,
                    setting: AutoAgentSetting::Ultracode,
                    enabled: true,
                }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_review_opens_the_terminal_and_reaches_its_core() {
        let argv = ["vanora", "--action-review", "observe"];
        assert!(is_interactive_invocation(argv.map(OsString::from)));
        let args = Args::try_parse_from(argv).unwrap();
        assert!(
            whole_core_option(&args).is_some(),
            "the shared Core gets the option with each conversation"
        );
        let launch = embedded_core_argv(&args, Path::new("/work"));
        assert!(
            launch
                .windows(2)
                .any(|option| option == ["--action-review", "observe"]),
            "{launch:?}"
        );
    }

    #[tokio::test]
    async fn reconnect_polls_owner_without_starting_a_stopped_core() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        fn scripted_owner() -> Result<RemotePeer> {
            let attempt = ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            if attempt < 10 {
                bail!("start the local Core with `vanora daemon start`");
            }
            RemotePeer::new("http://127.0.0.1:1", "owner-token")
        }

        ATTEMPTS.store(0, Ordering::SeqCst);
        let reconnect = SharedCoreReconnect {
            owner: scripted_owner,
            participant_name: None,
            connection: SharedConnection::default(),
        };
        for _ in 0..10 {
            let Err(error) = reconnect.peer().await else {
                panic!("stopped Core must surface its error instead of restarting");
            };
            assert!(
                error.to_string().contains("vanora daemon start"),
                "{error:#}"
            );
        }
        let peer = reconnect
            .peer()
            .await
            .expect("reconnect succeeds once a Core publishes again");
        assert_eq!(peer.server_authority(), "127.0.0.1:1");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 11);
    }
}
