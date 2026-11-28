//! Adapter process supervision and action correlation.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock, PoisonError, RwLock},
    time::Duration,
};

use crate::channel::{
    ActionReply, AdapterRecord, BridgeRecord, Capabilities, HelloOk, MAX_RECORD_BYTES,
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

use crate::config::{ChannelConfig, ImConfig};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const HEALTHY_RUN: Duration = Duration::from_secs(60);
const OUTBOUND_CAPACITY: usize = 64;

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

/// One inbound adapter record tagged with the channel that produced it.
#[derive(Clone, Debug)]
pub struct InboundRecord {
    pub channel: String,
    pub record: AdapterRecord,
}

/// A connected adapter process.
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

/// State the supervisor task updates and the bridge reads.
#[derive(Debug, Default)]
struct ChannelShared {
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
    reply: oneshot::Sender<Result<ActionReply>>,
}

struct ChannelRuntime {
    config: ChannelConfig,
    spool_dir: PathBuf,
    locale: String,
    /// The bridge's `instance:sender_id` owner entries, so the handshake can
    /// tell the adapter whose messages to forward.
    owners: Vec<String>,
    /// Bridge-owned variables that must not reach the adapter, such as the
    /// one `server.tokenEnv` names.
    secret_env: Vec<String>,
    shared: Arc<ChannelShared>,
}

impl Channel {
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
        if !self
            .current_capabilities()
            .extensions
            .get(DURABLE_INBOUND)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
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
    pub async fn send(&self, record: BridgeRecord) -> Result<ActionReply> {
        let id = record
            .action_id()
            .context("bridge record has no action id")?
            .to_owned();
        let (reply, received) = oneshot::channel();
        self.outbound
            .send(Outbound { record, reply })
            .await
            .map_err(|_| anyhow!("channel {:?} is closed", self.name))?;
        match timeout(ACTION_TIMEOUT, received).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(outcome_unknown(format!(
                "channel {:?} stopped before replying to action {id}",
                self.name
            ))),
            Err(_) => Err(outcome_unknown(format!(
                "channel {:?} did not reply to action {id} within {}s",
                self.name,
                ACTION_TIMEOUT.as_secs()
            ))),
        }
    }
}

/// Start every enabled adapter and wait for its handshake.
///
/// A startup failure shuts down the channels that already started and is
/// returned to the caller. Later adapter exits are retried with bounded
/// exponential backoff.
pub async fn spawn_channels(
    config: &ImConfig,
    inbound: mpsc::Sender<InboundRecord>,
    shutdown: &watch::Sender<bool>,
    spool_root: &Path,
) -> Result<Vec<Channel>> {
    let mut channels = Vec::new();
    for channel in config.channels.iter().filter(|channel| channel.enabled) {
        let spool_dir = spool_root.join(sanitize_name(&channel.name));
        create_private_dir(&spool_dir)?;
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (ready, ready_rx) = oneshot::channel();
        let shared = Arc::new(ChannelShared::default());
        let runtime = ChannelRuntime {
            shared: shared.clone(),
            config: channel.clone(),
            spool_dir: spool_dir.clone(),
            locale: config.locale.clone(),
            owners: config.owners.clone(),
            secret_env: config
                .server
                .iter()
                .filter_map(|server| server.token_env.clone())
                .filter(|name| !name.is_empty())
                .collect(),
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
        let result =
            connect_once(&runtime, &inbound, &mut outbound, &mut shutdown, &mut ready).await;
        if let Some(ready) = ready.take() {
            let error = result.err().unwrap_or_else(|| {
                anyhow!(
                    "channel {:?} stopped before completing the handshake",
                    runtime.config.name
                )
            });
            let _ = ready.send(Err(error));
            return;
        }
        if inbound.is_closed() || outbound.is_closed() {
            break;
        }
        if let Err(error) = &result {
            eprintln!(
                "vanora im: channel {} disconnected: {error:#}",
                runtime.config.name
            );
        }
        if *shutdown.borrow() {
            break;
        }
        backoff = if started.elapsed() >= HEALTHY_RUN {
            INITIAL_BACKOFF
        } else {
            (backoff * 2).min(MAX_BACKOFF)
        };
        tokio::select! {
            _ = sleep(backoff) => {}
            changed = shutdown.changed() => {
                let _ = changed;
                break;
            }
        }
    }
    while let Ok(outbound) = outbound.try_recv() {
        let _ = outbound
            .reply
            .send(Err(anyhow!("channel {:?} stopped", runtime.config.name)));
    }
}

async fn connect_once(
    runtime: &ChannelRuntime,
    inbound: &mpsc::Sender<InboundRecord>,
    outbound: &mut mpsc::Receiver<Outbound>,
    shutdown: &mut watch::Receiver<bool>,
    ready: &mut Option<oneshot::Sender<Result<(String, Capabilities)>>>,
) -> Result<()> {
    let mut command = build_command(runtime)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("start adapter {:?}", runtime.config.name))?;
    let mut stdin = child.stdin.take().context("adapter stdin")?;
    // The read below races outbound actions in `select!`; the record reader
    // keeps a partly read record when another branch wins.
    let mut stdout = RecordReader::new(
        BufReader::new(child.stdout.take().context("adapter stdout")?),
        MAX_RECORD_BYTES,
    );

    let hello = match timeout(HANDSHAKE_TIMEOUT, stdout.next_json::<AdapterRecord>()).await {
        Ok(Ok(Some(AdapterRecord::Hello(hello)))) => hello,
        Ok(Ok(Some(other))) => bail!("adapter sent {other:?} before its hello record"),
        Ok(Ok(None)) => bail!("adapter closed the channel before its hello record"),
        Ok(Err(error)) => return Err(error).context("read adapter hello"),
        Err(_) => bail!(
            "adapter handshake timed out after {}s",
            HANDSHAKE_TIMEOUT.as_secs()
        ),
    };
    validate_hello(&hello)
        .with_context(|| format!("adapter {:?} handshake", runtime.config.name))?;
    if let Some(instance) = runtime.shared.instance.get()
        && *instance != hello.instance
    {
        bail!(
            "adapter {:?} restarted as instance {:?} instead of {instance:?}; \
             restart the bridge to use the new instance",
            runtime.config.name,
            hello.instance
        );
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
        let journal = InboundJournal::open(&runtime.spool_dir, &hello.instance)?;
        let _ = runtime.shared.inbound_journal.set(journal);
    }
    write_record(
        &mut stdin,
        &BridgeRecord::HelloOk(HelloOk {
            protocol: PROTOCOL_VERSION,
            durable_inbound,
            bridge: format!("vanora/{}", env!("CARGO_PKG_VERSION")),
            spool_dir: runtime.spool_dir.clone(),
            locale: runtime.locale.clone(),
            // The adapter can then drop strangers' messages before it
            // downloads their attachments; the bridge still checks owners.
            allowed_senders: Some(allowed_senders(&runtime.owners, &hello.instance)),
        }),
    )
    .await
    .context("write hello_ok")?;
    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok((hello.instance.clone(), hello.capabilities.clone())));
    }

    let mut in_flight: HashMap<String, oneshot::Sender<Result<ActionReply>>> = HashMap::new();
    let outcome = loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break Ok(());
                }
            }
            incoming = stdout.next_json::<AdapterRecord>() => {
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
                        if inbound
                            .send(InboundRecord {
                                channel: runtime.config.name.clone(),
                                record,
                            })
                            .await
                            .is_err()
                        {
                            break Ok(());
                        }
                    }
                    Ok(None) => break Ok(()),
                    Err(error) => break Err(error),
                }
            }
            outbound_record = outbound.recv() => {
                let Some(outbound) = outbound_record else {
                    break Ok(());
                };
                let Some(id) = outbound.record.action_id().map(str::to_owned) else {
                    let _ = outbound.reply.send(Err(anyhow!("bridge record has no action id")));
                    continue;
                };
                let write = timeout(WRITE_TIMEOUT, write_record(&mut stdin, &outbound.record)).await;
                match write {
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
                        break Err(anyhow!("write to adapter workload failed: {error:#}"));
                    }
                    Err(_) => {
                        let _ = outbound.reply.send(Err(anyhow!(
                            "adapter {:?} did not accept action {id} within {}s",
                            runtime.config.name,
                            WRITE_TIMEOUT.as_secs()
                        )));
                        break Err(anyhow!("adapter did not read its standard input"));
                    }
                }
            }
        }
    };

    for (_, sender) in in_flight.drain() {
        let _ = sender.send(Err(outcome_unknown(format!(
            "adapter {:?} disconnected before replying",
            runtime.config.name
        ))));
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    outcome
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

/// Build the child command, removing bridge-owned secrets from its environment.
fn build_command(runtime: &ChannelRuntime) -> Result<Command> {
    let (program, arguments) = runtime.config.program()?;
    let mut command = Command::new(program);
    command.env_remove("OSC7577_TOKEN").args(arguments);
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
        let upper = key.to_ascii_uppercase();
        upper.starts_with("VANORA_")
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
    Ok(command)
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

#[cfg(test)]
impl Channel {
    /// A channel whose adapter accepts every action, for actor tests. Posts
    /// get the message IDs `m1`, `m2`, and so on; the returned list collects
    /// every record the adapter received.
    pub(crate) fn accepting(
        capabilities: Capabilities,
        spool_dir: PathBuf,
    ) -> (Self, Arc<Mutex<Vec<BridgeRecord>>>) {
        let (outbound, mut received) = mpsc::channel::<Outbound>(OUTBOUND_CAPACITY);
        let log = Arc::new(Mutex::new(Vec::new()));
        let records = log.clone();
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
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn channel_names_are_sanitized_for_spool_directories() {
        assert_eq!(sanitize_name("tg-main_1"), "tg-main_1");
        assert_eq!(sanitize_name("../escape"), ".._escape");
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
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bridge_secrets_never_reach_an_adapter() {
        let runtime = ChannelRuntime {
            config: ChannelConfig {
                name: "test".into(),
                adapter: None,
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
                inherit_env: true,
            },
            spool_dir: PathBuf::from("."),
            locale: "en".into(),
            owners: Vec::new(),
            secret_env: Vec::new(),
            shared: Default::default(),
        };
        let output = build_command(&runtime)
            .expect("build the adapter command")
            .output()
            .await
            .expect("run adapter");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "unset|visible");
    }

    #[test]
    fn the_server_token_variable_is_removed_from_adapters() {
        let runtime = ChannelRuntime {
            config: ChannelConfig {
                name: "test".into(),
                adapter: None,
                command: vec!["adapter".into()],
                env: BTreeMap::from([
                    ("agent_token".into(), "leak".into()),
                    ("vanora_other".into(), "leak".into()),
                    ("PLATFORM_TOKEN".into(), "visible".into()),
                ]),
                enabled: true,
                inherit_env: true,
            },
            spool_dir: PathBuf::from("."),
            locale: "en".into(),
            owners: Vec::new(),
            secret_env: vec!["AGENT_TOKEN".into()],
            shared: Default::default(),
        };
        let command = build_command(&runtime).expect("build the adapter command");
        let envs: Vec<(String, Option<String>)> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            envs.iter()
                .all(|(_, value)| value.as_deref() != Some("leak")),
            "{envs:?}"
        );
        assert!(
            envs.iter()
                .any(|(key, value)| key == "PLATFORM_TOKEN" && value.as_deref() == Some("visible")),
            "{envs:?}"
        );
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
}
