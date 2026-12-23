//! Chat connection supervision and action correlation.

use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, OnceLock, PoisonError, RwLock},
    time::Duration,
};

use crate::im::channel::{
    ActionReply, AdapterRecord, BridgeRecord, Capabilities, HelloOk, MAX_RECORD_BYTES, NoticeLevel,
    PROTOCOL_VERSION, RecordReader,
    codec::write_record,
    sdk::{DURABLE_INBOUND, InboundJournal},
    validate_hello,
};
use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::BufReader,
    process::Command,
    sync::{mpsc, oneshot, watch},
    time::{Instant, sleep, timeout},
};

use crate::im::config::{ChannelConfig, GroupConfig, ImConfig};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const HEALTHY_RUN: Duration = Duration::from_secs(60);
const OUTBOUND_CAPACITY: usize = 64;
/// How long to wait for a disconnected adapter to report its real exit status
/// before killing it.
const EXIT_WAIT: Duration = Duration::from_secs(1);
/// Standard BSD `EX_CONFIG` exit code used by adapters to signal a permanent
/// configuration or authentication failure that restarting will not fix.
pub const FATAL_EXIT_CODE: i32 = 78;

/// The action reached the adapter, but no reply arrived: the adapter timed out
/// or disconnected. Sending it again may repeat its effect.
#[derive(Debug)]
pub struct OutcomeUnknown;

impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the adapter may already have applied the action")
    }
}

impl std::error::Error for OutcomeUnknown {}

fn outcome_unknown(message: String) -> anyhow::Error {
    anyhow::Error::new(OutcomeUnknown).context(message)
}

/// Maps each negotiated instance to its channel for the life of this bridge.
///
/// Bindings, owners, and the outbox are keyed by instance, so two configured
/// channels must never claim the same one, while a restarted adapter keeps the
/// instance it negotiated first. Distinct channel names can point the same
/// adapter at one account, so the handshake alone cannot catch a duplicate.
#[derive(Debug, Default)]
struct InstanceReservations {
    claims: Mutex<HashMap<String, String>>,
}

impl InstanceReservations {
    /// Claim `instance` for `channel`. A channel re-claiming the instance it
    /// already holds succeeds, because it restarted; another channel claiming
    /// it is a conflict that names the owner.
    fn claim(&self, channel: &str, instance: &str) -> std::result::Result<(), String> {
        let mut claims = self.claims.lock().unwrap_or_else(PoisonError::into_inner);
        match claims.get(instance) {
            Some(owner) if owner == channel => Ok(()),
            Some(owner) => Err(format!(
                "{owner:?} already claimed it; configure distinct instances"
            )),
            None => {
                claims.insert(instance.to_owned(), channel.to_owned());
                Ok(())
            }
        }
    }
}

/// One inbound adapter record tagged with the channel that produced it.
#[derive(Clone, Debug)]
pub struct InboundRecord {
    pub channel: String,
    pub record: AdapterRecord,
}

/// A connected chat account.
#[derive(Debug)]
pub struct Channel {
    pub name: String,
    pub instance: String,
    /// Capabilities from the first handshake. Use [`Channel::current_capabilities`]
    /// for the declaration of the running adapter process.
    pub capabilities: Capabilities,
    /// Directory the adapter writes downloaded attachments below.
    pub spool_dir: PathBuf,
    outbound: mpsc::Sender<Outbound>,
    shared: Arc<ChannelShared>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) enum ConnectionState {
    #[default]
    Connecting,
    Connected,
    Reconnecting,
    Fatal,
}

/// State the supervisor task updates and the bridge reads.
#[derive(Debug, Default)]
struct ChannelShared {
    builtin: bool,
    status: watch::Sender<ConnectionState>,
    /// The instance of the first handshake. A restarted adapter must keep it,
    /// because bindings, owners, and the outbox are keyed by it.
    instance: OnceLock<String>,
    /// Capabilities of the latest handshake.
    capabilities: RwLock<Option<Capabilities>>,
    inbound_journal: OnceLock<InboundJournal>,
    /// The earliest time the next action may be sent under `global_per_sec`.
    next_slot: Mutex<Option<Instant>>,
}

struct Outbound {
    record: BridgeRecord,
    /// Told when a connection takes the action. This fails once the caller
    /// has given up, and then the action must not be sent any more.
    taken: oneshot::Sender<()>,
    reply: oneshot::Sender<Result<ActionReply>>,
}

struct ChannelRuntime {
    config: ChannelConfig,
    spool_dir: PathBuf,
    locale: String,
    /// The bridge's `instance:sender_id` owner entries, so the handshake can
    /// tell the adapter whose messages to forward.
    owners: Vec<String>,
    /// Multi-user group configurations; when any group targets this channel,
    /// adapter-side `allowed_senders` filtering is disabled so the bridge can
    /// apply per-group member and chitchat routing rules.
    groups: Vec<GroupConfig>,
    /// Bridge-owned variables that must not reach the adapter, such as the
    /// one `server.tokenEnv` names.
    secret_env: Vec<String>,
    shared: Arc<ChannelShared>,
    /// Instances claimed by the other channels started by the same bridge.
    reservations: Arc<InstanceReservations>,
}

impl Channel {
    pub(crate) fn is_builtin(&self) -> bool {
        self.shared.builtin
    }

    pub(crate) fn connection_status(&self) -> String {
        // Provider errors may contain credentials. Only expose fixed descriptions.
        match *self.shared.status.borrow() {
            ConnectionState::Fatal => "Error (authentication or configuration failed)",
            _ if self.outbound.is_closed() => "Error (connection stopped)",
            ConnectionState::Connecting => "Connecting",
            ConnectionState::Connected => "Connected",
            ConnectionState::Reconnecting => "Reconnecting",
        }
        .to_owned()
    }

    /// The capabilities the running adapter process declared. They can change
    /// when a restarted adapter declares different limits.
    pub fn current_capabilities(&self) -> Capabilities {
        self.shared
            .capabilities
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| self.capabilities.clone())
    }

    pub(crate) fn complete_inbound(&self, event_id: &str) {
        if !self.uses_durable_inbound() {
            return;
        }
        if let Some(journal) = self.shared.inbound_journal.get()
            && let Err(error) = journal.complete(event_id)
        {
            eprintln!(
                "vanora im: could not complete inbound event for {}: {error:#}",
                self.instance
            );
        }
    }

    pub(crate) async fn complete_inbound_async(&self, event_id: &str) {
        if !self.uses_durable_inbound() || self.shared.inbound_journal.get().is_none() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let instance = self.instance.clone();
        let event_id = event_id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(journal) = shared.inbound_journal.get()
                && let Err(error) = journal.complete(&event_id)
            {
                eprintln!("vanora im: could not complete inbound event for {instance}: {error:#}");
            }
        })
        .await;
    }

    fn uses_durable_inbound(&self) -> bool {
        self.current_capabilities()
            .extensions
            .get(DURABLE_INBOUND)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    /// Reserve the next send slot under the adapter's `global_per_sec` limit
    /// and return when it starts.
    pub fn reserve_slot(&self) -> Instant {
        let per_sec = self.current_capabilities().limits.global_per_sec;
        let interval = Duration::from_secs_f64(1.0 / per_sec.max(0.001));
        let mut next = self
            .shared
            .next_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let slot = next.map_or(now, |next| next.max(now));
        *next = Some(slot + interval);
        slot
    }

    /// Send one action and wait for the adapter's reply.
    ///
    /// A disconnected adapter fails the waiting call instead of leaving it
    /// pending. The caller owns retry policy. When the action may have reached
    /// the adapter but no reply arrived, the error carries [`OutcomeUnknown`].
    /// After any other error the action did not reach the adapter and never
    /// will.
    pub async fn send(&self, record: BridgeRecord) -> Result<ActionReply> {
        let id = record
            .action_id()
            .context("bridge record has no action id")?
            .to_owned();
        let (taken, mut was_taken) = oneshot::channel();
        let (reply, received) = oneshot::channel();
        self.outbound
            .send(Outbound {
                record,
                taken,
                reply,
            })
            .await
            .map_err(|_| anyhow!("channel {:?} is closed", self.name))?;
        let problem = match timeout(ACTION_TIMEOUT, received).await {
            Ok(Ok(result)) => return result,
            Ok(Err(_)) => format!(
                "channel {:?} stopped before replying to action {id}",
                self.name
            ),
            Err(_) => format!(
                "channel {:?} did not reply to action {id} within {}s",
                self.name,
                ACTION_TIMEOUT.as_secs()
            ),
        };
        was_taken.close();
        if was_taken.try_recv().is_ok() {
            Err(outcome_unknown(problem))
        } else {
            Err(anyhow!("channel {:?} is not connected", self.name))
        }
    }
}

/// Start every enabled adapter and wait for its handshake.
///
/// A startup failure shuts down the channels that already started and is
/// returned to the caller. A channel whose adapter reports an instance that
/// another channel already claimed is such a failure. Later adapter exits are
/// retried with bounded exponential backoff.
pub async fn spawn_channels(
    config: &ImConfig,
    inbound: mpsc::Sender<InboundRecord>,
    shutdown: &watch::Sender<bool>,
    spool_root: &Path,
) -> Result<Vec<Channel>> {
    spawn_channels_with_extra_secrets(config, &[], inbound, shutdown, spool_root).await
}

/// Like [`spawn_channels`], also stripping `extra_secret_env` from adapter
/// child processes (for example, an original `server.tokenEnv` captured before
/// `vanora serve --im` replaces `config.server`).
pub(crate) async fn spawn_channels_with_extra_secrets(
    config: &ImConfig,
    extra_secret_env: &[String],
    inbound: mpsc::Sender<InboundRecord>,
    shutdown: &watch::Sender<bool>,
    spool_root: &Path,
) -> Result<Vec<Channel>> {
    let secret_env = collect_secret_env(config, extra_secret_env);
    let reservations = Arc::new(InstanceReservations::default());
    let mut channels = Vec::new();
    for channel in config.channels.iter().filter(|channel| channel.enabled) {
        let spool_dir = spool_root.join(sanitize_name(&channel.name));
        create_private_dir(&spool_dir)?;
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (ready, ready_rx) = oneshot::channel();
        let shared = Arc::new(ChannelShared {
            builtin: channel
                .adapter
                .as_deref()
                .is_some_and(super::native::supported),
            ..Default::default()
        });
        let runtime = ChannelRuntime {
            shared: shared.clone(),
            config: channel.clone(),
            spool_dir: spool_dir.clone(),
            locale: config.locale.clone(),
            owners: config.owners.clone(),
            groups: config.groups.clone(),
            secret_env: secret_env.clone(),
            reservations: reservations.clone(),
        };
        tokio::spawn(channel_task(
            runtime,
            inbound.clone(),
            outbound_rx,
            shutdown.subscribe(),
            ready,
        ));
        match timeout(HANDSHAKE_TIMEOUT + Duration::from_secs(1), ready_rx).await {
            Ok(Ok(Ok((instance, capabilities)))) => channels.push(Channel {
                name: channel.name.clone(),
                instance,
                capabilities,
                spool_dir: spool_dir.clone(),
                outbound,
                shared,
            }),
            Ok(Ok(Err(error))) => {
                let _ = shutdown.send(true);
                return Err(error).with_context(|| format!("start channel {:?}", channel.name));
            }
            Ok(Err(_)) => {
                let _ = shutdown.send(true);
                bail!("channel {:?} stopped during startup", channel.name);
            }
            Err(_) => {
                let _ = shutdown.send(true);
                bail!(
                    "channel {:?} did not complete the handshake within {}s",
                    channel.name,
                    HANDSHAKE_TIMEOUT.as_secs()
                );
            }
        }
    }
    Ok(channels)
}

fn collect_secret_env(config: &ImConfig, extra_secret_env: &[String]) -> Vec<String> {
    let mut secrets: Vec<String> = config
        .server
        .iter()
        .filter_map(|server| server.token_env.as_deref())
        .chain(extra_secret_env.iter().map(String::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    secrets.sort();
    secrets.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    secrets
}

enum ConnectOutcome {
    /// Clean stop requested by shutdown or closed bridge channels.
    Shutdown,
    /// Transient disconnect or crash; retry with exponential backoff.
    Reconnect(Option<anyhow::Error>),
    /// Permanent auth/configuration failure; stop supervising without tight-looping.
    Fatal(anyhow::Error),
}

fn next_backoff(current: Duration, ran_for: Duration) -> Duration {
    if ran_for >= HEALTHY_RUN {
        INITIAL_BACKOFF
    } else {
        (current * 2).min(MAX_BACKOFF)
    }
}

fn is_fatal_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "authentication failed",
        "unauthorized",
        "invalid token",
        "token was rejected",
        "4004",
        "4010",
        "4011",
        "4012",
        "4013",
        "4014",
        "privileged intent",
        "message content intent",
        "check discord_bot_token",
        "app secret invalid",
        "permission_denied",
        "is required",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

fn fatal_exit_reason(
    status: Option<ExitStatus>,
    last_error_notice: Option<&str>,
) -> Option<String> {
    let status = status?;
    if status.code() == Some(FATAL_EXIT_CODE) {
        return Some(
            last_error_notice
                .map(str::to_owned)
                .unwrap_or_else(|| format!("adapter exited with fatal config status {status}")),
        );
    }
    if !status.success()
        && let Some(notice) = last_error_notice
        && is_fatal_error_message(notice)
    {
        return Some(format!("{notice} ({status})"));
    }
    None
}

async fn channel_task(
    runtime: ChannelRuntime,
    inbound: mpsc::Sender<InboundRecord>,
    mut outbound: mpsc::Receiver<Outbound>,
    mut shutdown: watch::Receiver<bool>,
    ready: oneshot::Sender<Result<(String, Capabilities)>>,
) {
    let mut ready = Some(ready);
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let started = Instant::now();
        let outcome =
            connect_once(&runtime, &inbound, &mut outbound, &mut shutdown, &mut ready).await;
        if let Some(ready) = ready.take() {
            let error = match outcome {
                ConnectOutcome::Fatal(error) | ConnectOutcome::Reconnect(Some(error)) => error,
                ConnectOutcome::Shutdown | ConnectOutcome::Reconnect(None) => anyhow!(
                    "channel {:?} stopped before completing the handshake",
                    runtime.config.name
                ),
            };
            let _ = ready.send(Err(error));
            return;
        }
        if inbound.is_closed() || outbound.is_closed() {
            break;
        }
        match outcome {
            ConnectOutcome::Shutdown => break,
            ConnectOutcome::Fatal(error) => {
                runtime.shared.status.send_replace(ConnectionState::Fatal);
                eprintln!(
                    "vanora im: channel {} stopped due to fatal auth/config error (not restarting): {error:#}",
                    runtime.config.name
                );
                break;
            }
            ConnectOutcome::Reconnect(error) => {
                runtime
                    .shared
                    .status
                    .send_replace(ConnectionState::Reconnecting);
                if let Some(error) = error {
                    eprintln!(
                        "vanora im: channel {} disconnected: {error:#}",
                        runtime.config.name
                    );
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
        backoff = next_backoff(backoff, started.elapsed());
        tokio::select! {
            _ = sleep(backoff) => {}
            _ = shutdown.changed() => break,
        }
    }
    outbound.close();
    while let Ok(outbound) = outbound.try_recv() {
        let _ = outbound
            .reply
            .send(Err(anyhow!("channel {:?} stopped", runtime.config.name)));
    }
}

/// Built-in accounts exchange typed messages in memory. Only external programs use pipes.
pub(super) enum Connection {
    BuiltIn(Box<super::native::Session>),
    External {
        stdin: tokio::process::ChildStdin,
        stdout: RecordReader<BufReader<tokio::process::ChildStdout>>,
    },
}

impl Connection {
    pub fn external(child: &mut tokio::process::Child) -> Result<Self> {
        Ok(Self::External {
            stdin: child.stdin.take().context("adapter stdin")?,
            stdout: RecordReader::new(
                BufReader::new(child.stdout.take().context("adapter stdout")?),
                MAX_RECORD_BYTES,
            ),
        })
    }

    pub async fn close(self) {
        if let Self::BuiltIn(mut session) = self {
            session.close().await;
        }
    }

    pub async fn next(&mut self) -> Result<Option<AdapterRecord>> {
        match self {
            Self::BuiltIn(account) => account.next().await,
            Self::External { stdout, .. } => stdout.next_json().await,
        }
    }

    pub async fn send(&mut self, record: BridgeRecord) -> Result<()> {
        match self {
            Self::BuiltIn(account) => {
                account.send(record);
                Ok(())
            }
            Self::External { stdin, .. } => write_record(stdin, &record).await,
        }
    }
}

// Backpressure on either pipe or on the bridge queue must not prevent shutdown.
async fn until_shutdown<T>(
    shutdown: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        _ = shutdown.wait_for(|stop| *stop) => None,
        result = work => Some(result),
    }
}

async fn connect_once(
    runtime: &ChannelRuntime,
    inbound: &mpsc::Sender<InboundRecord>,
    outbound: &mut mpsc::Receiver<Outbound>,
    shutdown: &mut watch::Receiver<bool>,
    ready: &mut Option<oneshot::Sender<Result<(String, Capabilities)>>>,
) -> ConnectOutcome {
    // Retain the configured program until its process stops.
    let program;
    let mut child = None;
    let (mut connection, hello) = if let Some(id) = runtime
        .config
        .adapter
        .as_deref()
        .filter(|id| super::native::supported(id))
    {
        let lookup = |key: &str| {
            if runtime
                .secret_env
                .iter()
                .any(|name| name.eq_ignore_ascii_case(key))
            {
                return None;
            }
            runtime.config.env.get(key).cloned().or_else(|| {
                if runtime.config.inherit_env {
                    std::env::var(key).ok()
                } else {
                    None
                }
            })
        };
        // Group text is a per-account opt-in. An inherited environment value
        // must not enable it on accounts with existing group policies.
        let groups = match runtime.config.env.get("TELEGRAM_GROUPS") {
            Some(value) if value.trim() == "true" => &runtime.groups[..],
            _ => &[],
        };
        let account = match super::native::Session::open_with_groups(id, lookup, groups) {
            Ok(account) => account,
            Err(err) => return ConnectOutcome::Fatal(err),
        };
        let hello = account.hello.clone();
        (Connection::BuiltIn(Box::new(account)), hello)
    } else {
        program = match until_shutdown(shutdown, adapter_program(runtime)).await {
            None => return ConnectOutcome::Shutdown,
            Some(Ok(program)) => program,
            // A missing or invalid adapter program is a configuration failure:
            // retrying cannot install it, and no fallback adapter is started.
            Some(Err(error)) => return ConnectOutcome::Fatal(error),
        };
        let mut command = build_command(runtime, &program);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut process = match command
            .spawn()
            .with_context(|| format!("start adapter {:?}", runtime.config.name))
        {
            Ok(child) => child,
            Err(error) => return ConnectOutcome::Reconnect(Some(error)),
        };
        let mut connection = match Connection::external(&mut process) {
            Ok(connection) => connection,
            Err(err) => return ConnectOutcome::Reconnect(Some(err)),
        };
        child = Some(process);
        let Some(result) =
            until_shutdown(shutdown, timeout(HANDSHAKE_TIMEOUT, connection.next())).await
        else {
            return ConnectOutcome::Shutdown;
        };
        let hello = match result {
            Ok(Ok(Some(AdapterRecord::Hello(hello)))) => hello,
            Ok(Ok(Some(other))) => {
                return ConnectOutcome::Reconnect(Some(anyhow!(
                    "adapter sent {other:?} before its hello record"
                )));
            }
            Ok(Ok(None)) => {
                return ConnectOutcome::Reconnect(Some(anyhow!(
                    "adapter closed the channel before its hello record"
                )));
            }
            Ok(Err(error)) => {
                return ConnectOutcome::Reconnect(Some(error.context("read adapter hello")));
            }
            Err(_) => {
                return ConnectOutcome::Reconnect(Some(anyhow!(
                    "adapter handshake timed out after {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                )));
            }
        };
        (connection, hello)
    };
    if let Err(error) = validate_hello(&hello)
        .with_context(|| format!("adapter {:?} handshake", runtime.config.name))
    {
        return ConnectOutcome::Fatal(error);
    }
    // Both checks run before the hello_ok reply, so a rejected adapter never
    // learns the spool directory, locale, or allowed senders and never acts.
    if let Some(instance) = runtime.shared.instance.get()
        && *instance != hello.instance
    {
        return ConnectOutcome::Fatal(anyhow!(
            "adapter {:?} restarted as instance {:?} instead of {instance:?}; \
             restart the bridge to use the new instance",
            runtime.config.name,
            hello.instance
        ));
    }
    if let Err(conflict) = runtime
        .reservations
        .claim(&runtime.config.name, &hello.instance)
    {
        return ConnectOutcome::Fatal(anyhow!(
            "adapter {:?} reported instance {:?}, but {conflict}",
            runtime.config.name,
            hello.instance
        ));
    }
    let _ = runtime.shared.instance.set(hello.instance.clone());
    *runtime
        .shared
        .capabilities
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(hello.capabilities.clone());
    let durable_inbound = hello
        .capabilities
        .extensions
        .get(DURABLE_INBOUND)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if durable_inbound && runtime.shared.inbound_journal.get().is_none() {
        match InboundJournal::open(&runtime.spool_dir, &hello.instance) {
            Ok(journal) => {
                let _ = runtime.shared.inbound_journal.set(journal);
            }
            Err(error) => return ConnectOutcome::Reconnect(Some(error)),
        }
    }
    if let Connection::BuiltIn(session) = &mut connection
        && let Err(err) = session.start_with_status(runtime.shared.status.clone())
    {
        return ConnectOutcome::Reconnect(Some(err));
    }
    if let Connection::External { stdin, .. } = &mut connection {
        let hello_ok = BridgeRecord::HelloOk(HelloOk {
            protocol: PROTOCOL_VERSION,
            durable_inbound,
            bridge: format!("vanora/{}", env!("CARGO_PKG_VERSION")),
            spool_dir: runtime.spool_dir.clone(),
            locale: runtime.locale.clone(),
            // The adapter can drop strangers' messages before downloading
            // attachments unless multi-user groups are configured on this
            // channel, in which case the bridge enforces owner/member policies.
            allowed_senders: handshake_allowed_senders(
                &runtime.owners,
                &runtime.groups,
                &hello.instance,
                &runtime.config.name,
            ),
        });
        let Some(result) = until_shutdown(shutdown, write_record(stdin, &hello_ok)).await else {
            return ConnectOutcome::Shutdown;
        };
        if let Err(error) = result.context("write hello_ok") {
            return ConnectOutcome::Reconnect(Some(error));
        }
        runtime
            .shared
            .status
            .send_replace(ConnectionState::Connected);
    }
    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok((hello.instance.clone(), hello.capabilities.clone())));
    }

    let mut in_flight: HashMap<String, oneshot::Sender<Result<ActionReply>>> = HashMap::new();
    let mut last_error_notice: Option<String> = None;
    let mut shutting_down = false;
    let loop_error: Option<anyhow::Error> = loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    shutting_down = true;
                    break None;
                }
            }
            incoming = connection.next() => {
                match incoming {
                    Ok(Some(AdapterRecord::Reply(reply))) => {
                        match in_flight.remove(&reply.reply_to) {
                            Some(sender) => {
                                let _ = sender.send(Ok(reply));
                            }
                            None => eprintln!(
                                "vanora im: channel {} replied to unknown action {}",
                                runtime.config.name, reply.reply_to
                            ),
                        }
                    }
                    Ok(Some(record)) => {
                        if let AdapterRecord::Notice(notice) = &record
                            && notice.level == NoticeLevel::Error
                        {
                            last_error_notice = Some(notice.message.clone());
                        }
                        let forward = inbound.send(InboundRecord {
                            channel: runtime.config.name.clone(),
                            record,
                        });
                        if !matches!(until_shutdown(shutdown, forward).await, Some(Ok(()))) {
                            shutting_down = true;
                            break None;
                        }
                    }
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                }
            }
            outbound_record = outbound.recv() => {
                let Some(outbound) = outbound_record else {
                    shutting_down = true;
                    break None;
                };
                let Some(id) = outbound.record.action_id().map(str::to_owned) else {
                    let _ = outbound.reply.send(Err(anyhow!("bridge record has no action id")));
                    continue;
                };
                if outbound.taken.send(()).is_err() {
                    continue;
                }
                let write = timeout(WRITE_TIMEOUT, connection.send(outbound.record));
                let Some(result) = until_shutdown(shutdown, write).await else {
                    shutting_down = true;
                    break None;
                };
                match result {
                    Ok(Ok(())) => {
                        // Drop waiters that already gave up after ACTION_TIMEOUT.
                        in_flight.retain(|_, waiter| !waiter.is_closed());
                        in_flight.insert(id, outbound.reply);
                    }
                    Ok(Err(error)) => {
                        let _ = outbound.reply.send(Err(anyhow!(
                            "write to adapter {:?} failed: {error:#}",
                            runtime.config.name
                        )));
                        break Some(anyhow!("write to adapter workload failed: {error:#}"));
                    }
                    Err(_) => {
                        let _ = outbound.reply.send(Err(anyhow!(
                            "adapter {:?} did not accept action {id} within {}s",
                            runtime.config.name,
                            WRITE_TIMEOUT.as_secs()
                        )));
                        break Some(anyhow!("adapter did not read its standard input"));
                    }
                }
            }
        }
    };

    // A built-in account that lost its connection for receiving can still
    // learn how its posts end. Only a post without an answer is in doubt.
    if !shutting_down && let Connection::BuiltIn(account) = &mut connection {
        let finish = timeout(ACTION_TIMEOUT, async {
            while !in_flight.is_empty() {
                let Some(reply) = account.next_reply().await else {
                    break;
                };
                if let Some(sender) = in_flight.remove(&reply.reply_to) {
                    let _ = sender.send(Ok(reply));
                }
            }
        });
        shutting_down = until_shutdown(shutdown, finish).await.is_none();
    }
    for (_, sender) in in_flight.drain() {
        let _ = sender.send(Err(outcome_unknown(format!(
            "adapter {:?} disconnected before replying",
            runtime.config.name
        ))));
    }
    connection.close().await;
    let Some(mut child) = child else {
        if shutting_down {
            return ConnectOutcome::Shutdown;
        }
        if let Some(error) = &loop_error
            && is_fatal_error_message(&error.to_string())
        {
            return ConnectOutcome::Fatal(anyhow!("{error:#}"));
        }
        return ConnectOutcome::Reconnect(loop_error);
    };
    let status = if shutting_down {
        let _ = child.start_kill();
        child.wait().await.ok()
    } else {
        // Wait briefly for the adapter's real exit status before killing it so
        // fatal config/auth exit codes are preserved.
        match timeout(EXIT_WAIT, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            _ => {
                let _ = child.start_kill();
                child.wait().await.ok()
            }
        }
    };
    if shutting_down {
        return ConnectOutcome::Shutdown;
    }
    if let Some(reason) = fatal_exit_reason(status, last_error_notice.as_deref()) {
        return ConnectOutcome::Fatal(anyhow!("{reason}"));
    }
    ConnectOutcome::Reconnect(loop_error)
}

/// Variables a process needs to start and reach the network when the adapter
/// does not inherit the bridge environment.
#[cfg(not(windows))]
const BASE_ENV: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];

/// Windows programs cannot initialise sockets without `SystemRoot`, and many
/// need the profile and temporary directories.
#[cfg(windows)]
const BASE_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HOME",
    "TZ",
];

/// Resolve the external adapter program. Every adapter is a standalone program:
/// a configured `command`, or a named program found next to Vanora or in the
/// user IM plugin directory.
async fn adapter_program(runtime: &ChannelRuntime) -> Result<(OsString, Vec<OsString>)> {
    runtime.config.program()
}

/// Build the child command, removing bridge-owned secrets from its environment.
fn build_command(runtime: &ChannelRuntime, program: &(OsString, Vec<OsString>)) -> Command {
    let (program, arguments) = program;
    let mut command = Command::new(program);
    command.args(arguments);
    command.env_remove("OSC7577_TOKEN");
    if !runtime.config.inherit_env {
        command.env_clear();
        for key in BASE_ENV {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    let is_secret = |key: &str| {
        // Windows variable names are case-insensitive.
        key.to_ascii_uppercase().starts_with("VANORA_")
            || runtime
                .secret_env
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(key))
    };
    for (key, value) in &runtime.config.env {
        if is_secret(key) {
            continue;
        }
        command.env(key, value);
    }
    for (key, _) in std::env::vars_os() {
        if is_secret(&key.to_string_lossy()) {
            command.env_remove(key);
        }
    }
    command
}

/// Create a directory readable only by the bridge user on Unix.
pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict permissions on {}", path.display()))?;
    }
    Ok(())
}

/// The sender IDs that `owners` lists for `instance`. Owner entries match
/// `instance:sender_id` exactly, so the sender ID is everything after the
/// instance and its colon.
fn allowed_senders(owners: &[String], instance: &str) -> Vec<String> {
    let prefix = format!("{instance}:");
    owners
        .iter()
        .filter_map(|owner| owner.strip_prefix(prefix.as_str()))
        .map(str::to_owned)
        .collect()
}

fn handshake_allowed_senders(
    owners: &[String],
    groups: &[GroupConfig],
    instance: &str,
    channel_name: &str,
) -> Option<Vec<String>> {
    if groups
        .iter()
        .any(|group| group.channel == instance || group.channel == channel_name)
    {
        return None;
    }
    Some(allowed_senders(owners, instance))
}

#[cfg(test)]
pub(crate) struct GatedChannel {
    pub(crate) channel: Channel,
    pub(crate) records: Arc<Mutex<Vec<BridgeRecord>>>,
    pub(crate) started: Arc<tokio::sync::Notify>,
    pub(crate) release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl Channel {
    /// A channel whose adapter accepts every action, for actor tests. Posts
    /// get the message IDs `m1`, `m2`, and so on; the returned list collects
    /// every record the adapter received.
    pub(crate) fn accepting(
        capabilities: Capabilities,
        spool_dir: PathBuf,
    ) -> (Self, Arc<Mutex<Vec<BridgeRecord>>>) {
        Self::failing(capabilities, spool_dir, |_| None)
    }

    /// Like [`Self::accepting`], but an action that `fail` answers gets that
    /// answer and is not collected.
    pub(crate) fn failing(
        capabilities: Capabilities,
        spool_dir: PathBuf,
        mut fail: impl FnMut(&BridgeRecord) -> Option<Result<ActionReply>> + Send + 'static,
    ) -> (Self, Arc<Mutex<Vec<BridgeRecord>>>) {
        let (outbound, mut received) = mpsc::channel::<Outbound>(OUTBOUND_CAPACITY);
        let log = Arc::new(Mutex::new(Vec::new()));
        let records = log.clone();
        tokio::spawn(async move {
            let mut posted = 0u64;
            while let Some(outbound) = received.recv().await {
                let _ = outbound.taken.send(());
                if let Some(answer) = fail(&outbound.record) {
                    let _ = outbound.reply.send(answer);
                    continue;
                }
                let reply_to = outbound.record.action_id().unwrap_or_default().to_owned();
                let message_id = match &outbound.record {
                    BridgeRecord::Post(_) => {
                        posted += 1;
                        Some(format!("m{posted}"))
                    }
                    BridgeRecord::Edit(edit) => Some(edit.message_id.clone()),
                    _ => None,
                };
                records
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(outbound.record);
                let _ = outbound.reply.send(Ok(ActionReply {
                    reply_to,
                    ok: true,
                    message_id,
                    error: None,
                }));
            }
        });
        let shared = Arc::new(ChannelShared::default());
        if capabilities.extensions.get(DURABLE_INBOUND) == Some(&serde_json::Value::Bool(true)) {
            shared
                .inbound_journal
                .set(InboundJournal::open(&spool_dir, "test").expect("adapter journal"))
                .expect("new channel");
        }
        let channel = Self {
            name: "test".into(),
            instance: "test".into(),
            capabilities,
            spool_dir,
            outbound,
            shared,
        };
        (channel, log)
    }

    /// Like [`Self::accepting`], but each outbound action signals `started`
    /// and waits for `release` before replying so tests can inspect in-flight
    /// state and graceful shutdown.
    pub(crate) fn gated(capabilities: Capabilities, spool_dir: PathBuf) -> GatedChannel {
        let (outbound, mut received) = mpsc::channel::<Outbound>(OUTBOUND_CAPACITY);
        let log = Arc::new(Mutex::new(Vec::new()));
        let records = log.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_signal = started.clone();
        let release_wait = release.clone();
        tokio::spawn(async move {
            let mut posted = 0u64;
            while let Some(outbound) = received.recv().await {
                let reply_to = outbound.record.action_id().unwrap_or_default().to_owned();
                let message_id = match &outbound.record {
                    BridgeRecord::Post(_) => {
                        posted += 1;
                        Some(format!("m{posted}"))
                    }
                    BridgeRecord::Edit(edit) => Some(edit.message_id.clone()),
                    _ => None,
                };
                let _ = outbound.taken.send(());
                started_signal.notify_waiters();
                release_wait.notified().await;
                records
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(outbound.record);
                let _ = outbound.reply.send(Ok(ActionReply {
                    reply_to,
                    ok: true,
                    message_id,
                    error: None,
                }));
            }
        });
        let shared = Arc::new(ChannelShared::default());
        let channel = Self {
            name: "test".into(),
            instance: "test".into(),
            capabilities,
            spool_dir,
            outbound,
            shared,
        };
        GatedChannel {
            channel,
            records: log,
            started,
            release,
        }
    }
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::collections::BTreeMap;

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn channel_names_are_sanitized_for_spool_directories() {
        let directory = tempfile::tempdir().expect("temp dir");
        let spool_root = directory.path().join("spool");
        let hello = serde_json::to_string(&AdapterRecord::Hello(crate::im::channel::Hello {
            protocol: PROTOCOL_VERSION,
            channel: "fake".into(),
            instance: "fake".into(),
            account: None,
            capabilities: Capabilities::minimal(1024),
        }))
        .expect("hello json");
        let script = format!("printf '%s\\n' '{hello}'; read line");
        let config: ImConfig = serde_json::from_value(serde_json::json!({
            "server": { "url": "http://127.0.0.1:7717", "tokenEnv": "MY_SECRET_TOKEN" },
            "owners": ["fake:owner"],
            "channels": [{ "name": "../escape", "command": ["sh", "-c", script] }]
        }))
        .expect("config");
        let (inbound, _inbound_rx) = mpsc::channel(8);
        let (shutdown, _shutdown_rx) = watch::channel(false);
        let channels =
            spawn_channels_with_extra_secrets(&config, &[], inbound, &shutdown, &spool_root)
                .await
                .expect("channel starts");
        // A channel name must never decide that its spool directory lives
        // outside the shared spool root.
        let spool_dir = &channels[0].spool_dir;
        assert_eq!(
            spool_dir.parent(),
            Some(spool_root.as_path()),
            "spool directory escaped the root: {}",
            spool_dir.display()
        );
        assert!(spool_dir.is_dir(), "{}", spool_dir.display());
        assert!(
            spool_dir
                .canonicalize()
                .expect("canonical spool directory")
                .starts_with(spool_root.canonicalize().expect("canonical spool root"))
        );
    }

    #[test]
    fn the_handshake_names_the_owners_of_one_instance() {
        let owners = [
            "telegram:1".to_owned(),
            "discord:2".to_owned(),
            "telegram:a:b".to_owned(),
            "telegram-work:3".to_owned(),
        ];
        assert_eq!(allowed_senders(&owners, "telegram"), ["1", "a:b"]);
        assert_eq!(allowed_senders(&owners, "telegram-work"), ["3"]);
        assert!(allowed_senders(&owners, "tele").is_empty());

        let group = GroupConfig {
            channel: "telegram".to_owned(),
            chat_id: "-1001".to_owned(),
            thread_id: None,
            members: Vec::new(),
            allow_any_member: false,
            default_member_role: crate::im::config::GroupMemberRole::Message,
            owner_dm_chat_id: None,
        };
        assert_eq!(
            handshake_allowed_senders(
                &owners,
                std::slice::from_ref(&group),
                "telegram",
                "telegram"
            ),
            None
        );
        assert_eq!(
            handshake_allowed_senders(&owners, std::slice::from_ref(&group), "discord", "discord"),
            Some(vec!["2".to_owned()])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bridge_secrets_never_reach_an_adapter() {
        let runtime = ChannelRuntime {
            config: ChannelConfig {
                name: "test".into(),
                adapter: None,
                presentation_service: None,
                behavior_service: None,
                agent_service: None,
                event_plugins: Vec::new(),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '%s|%s' \"${VANORA_SERVER_TOKEN-unset}\" \"$PLATFORM_TOKEN\"".into(),
                ],
                env: BTreeMap::from([
                    ("VANORA_SERVER_TOKEN".into(), "leak".into()),
                    ("PLATFORM_TOKEN".into(), "visible".into()),
                ]),
                enabled: true,
                managed: false,
                inherit_env: true,
            },
            spool_dir: PathBuf::from("."),
            locale: "en".into(),
            owners: Vec::new(),
            groups: Vec::new(),
            secret_env: Vec::new(),
            shared: Default::default(),
            reservations: Default::default(),
        };
        let program = adapter_program(&runtime).await.expect("program");
        let output = build_command(&runtime, &program)
            .output()
            .await
            .expect("run adapter");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "unset|visible");
    }

    #[cfg(unix)]
    #[test]
    fn spool_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("spool");
        create_private_dir(&path).expect("create private directory");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// A caller that gives up learns whether the action can still take effect.
    /// One that waited for a connection in vain must not be sent later.
    #[tokio::test(start_paused = true)]
    async fn an_action_that_no_connection_took_is_not_in_doubt() {
        for taken in [false, true] {
            let (outbound, mut queued) = mpsc::channel(1);
            let channel = Channel {
                name: "test".into(),
                instance: "test".into(),
                capabilities: Capabilities::minimal(1024),
                spool_dir: PathBuf::new(),
                outbound,
                shared: Default::default(),
            };
            let record = serde_json::from_value(serde_json::json!({
                "type": "post", "id": "a1", "chat": {"kind": "dm", "id": "chat"},
                "document": {"markdown": "text", "buttons": [], "attachments": []}
            }))
            .expect("a post");
            let connection = async {
                let mut waiting = queued.recv().await.expect("the queued post");
                if taken {
                    waiting.taken.send(()).expect("the caller still waits");
                } else {
                    waiting.reply.closed().await;
                    assert!(
                        waiting.taken.send(()).is_err(),
                        "sent after the caller left"
                    );
                }
                waiting.reply.closed().await;
            };
            let (result, ()) = tokio::join!(channel.send(record), connection);
            let error = result.expect_err("nobody replied");
            assert_eq!(
                error.downcast_ref::<OutcomeUnknown>().is_some(),
                taken,
                "{error:#}"
            );
        }
    }

    #[test]
    fn backoff_grows_exponentially_to_sixty_seconds_and_resets_after_healthy_run() {
        let mut backoff = INITIAL_BACKOFF;
        let mut seen = Vec::new();
        for _ in 0..10 {
            backoff = next_backoff(backoff, Duration::from_secs(1));
            seen.push(backoff);
        }
        // Every unhealthy run doubles the wait until it reaches the cap.
        for pair in seen.windows(2) {
            assert_eq!(
                pair[1],
                (pair[0] * 2).min(MAX_BACKOFF),
                "backoff must double up to the cap: {seen:?}"
            );
        }
        assert_eq!(seen.last().copied(), Some(MAX_BACKOFF));
        assert_eq!(next_backoff(backoff, HEALTHY_RUN), INITIAL_BACKOFF);
    }

    #[test]
    fn fatal_auth_and_config_errors_are_distinguished_from_transient_failures() {
        assert!(is_fatal_error_message(
            "discord closed the gateway (close code 4004): authentication failed; check DISCORD_BOT_TOKEN"
        ));
        assert!(is_fatal_error_message(
            "telegram getMe failed: Unauthorized"
        ));
        assert!(is_fatal_error_message(
            "the bot is not allowed a privileged intent (4014)"
        ));
        assert!(!is_fatal_error_message("connection reset by peer"));
        assert!(!is_fatal_error_message("upstream 502 bad gateway"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fatal_auth_notice_stops_supervision_without_restarting() {
        let dir = tempfile::tempdir().expect("temp dir");
        let starts = dir.path().join("starts.log");
        let hello = serde_json::to_string(&AdapterRecord::Hello(crate::im::channel::Hello {
            protocol: PROTOCOL_VERSION,
            channel: "fake".into(),
            instance: "fake".into(),
            account: None,
            capabilities: Capabilities::minimal(1024),
        }))
        .expect("hello json");
        let fatal = serde_json::to_string(&AdapterRecord::Notice(crate::im::channel::AdapterNotice {
            level: NoticeLevel::Error,
            message: "discord closed the gateway (close code 4004): authentication failed; check DISCORD_BOT_TOKEN".into(),
            chat: None,
        }))
        .expect("notice json");
        let script = format!(
            "echo start >> '{log}'; printf '%s\\n' '{hello}'; read line; printf '%s\\n' '{fatal}'; exit 1",
            log = starts.display()
        );
        let runtime = ChannelRuntime {
            config: ChannelConfig {
                name: "fake".into(),
                adapter: None,
                presentation_service: None,
                behavior_service: None,
                agent_service: None,
                event_plugins: Vec::new(),
                command: vec!["sh".into(), "-c".into(), script],
                env: BTreeMap::new(),
                enabled: true,
                managed: false,
                inherit_env: true,
            },
            spool_dir: dir.path().to_path_buf(),
            locale: "en".into(),
            owners: Vec::new(),
            groups: Vec::new(),
            secret_env: Vec::new(),
            shared: Default::default(),
            reservations: Default::default(),
        };
        let (inbound, mut inbound_rx) = mpsc::channel(8);
        let (_outbound, outbound_rx) = mpsc::channel(8);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(channel_task(
            runtime,
            inbound,
            outbound_rx,
            shutdown_rx,
            ready_tx,
        ));
        ready_rx.await.expect("ready").expect("handshake succeeds");
        let record = inbound_rx.recv().await.expect("fatal notice forwarded");
        assert!(matches!(record.record, AdapterRecord::Notice(_)));
        timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor stops promptly instead of tight-looping")
            .expect("task joins");
        let run_count = std::fs::read_to_string(&starts)
            .expect("starts log")
            .lines()
            .count();
        assert_eq!(run_count, 1, "fatal auth failure must not restart adapter");
    }

    #[test]
    fn collect_secret_env_keeps_original_token_env_after_override() {
        let mut config: ImConfig = serde_json::from_value(serde_json::json!({
            "server": { "url": "http://127.0.0.1:7717", "tokenEnv": "MY_SECRET_TOKEN" },
            "owners": ["echo:owner"],
            "channels": [{ "name": "echo", "command": ["test-adapter"] }]
        }))
        .expect("config");
        let extra = crate::im::runtime::apply_server_override(
            &mut config,
            Some(crate::im::ServerConfig {
                url: "http://127.0.0.1:8888".into(),
                token: Some("inline-token".into()),
                token_env: None,
            }),
        );
        let secrets = collect_secret_env(&config, &extra);
        assert_eq!(secrets, vec!["MY_SECRET_TOKEN".to_owned()]);
    }
}
