//! Run one adapter for the setup wizard, so the owner can pair by messaging
//! the bot.
//!
//! A probe is a bridge in miniature: it starts the adapter, completes the
//! handshake, and reports what arrives, without a server or a state database.
//! Unlike the bridge, it captures the adapter's standard error, because a
//! terminal UI owns the screen the bridge would print it to.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    process::Stdio,
    time::{Duration, Instant},
};

use crate::im::channel::{
    ActionOptions, AdapterNotice, AdapterRecord, BridgeRecord, ChatRef, Document, HelloOk,
    MAX_RECORD_BYTES, MessageEvent, PROTOCOL_VERSION, PostAction, RecordReader,
    codec::write_record, validate_hello,
};
use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};

use super::{MAX_PAIRING_ATTEMPTS, PAIRING_COOLDOWN, PairingGate, PairingOutcome, is_private_chat};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the adapter's last words may take to arrive after it exits.
const STDERR_DRAIN: Duration = Duration::from_secs(1);
/// How long to wait for the adapter to confirm delivery of a pairing reply
/// before stopping the probe.
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the probe keeps polling after a pairing match for the caller to
/// queue its confirmation post. Match the delivery confirmation timeout:
/// under load the UI can take seconds to process the matched message, and a
/// window shorter than the confirmation path loses the post entirely.
const MATCHED_POST_GRACE: Duration = Duration::from_secs(5);
/// Cap total unverified messages forwarded by a probe without an embedded code.
const MAX_UNSCOPED_PROBE_MESSAGES: usize = 10;

/// Sensitive provider, cloud, and Vanora prefixes scrubbed from probe child
/// environments so setup plugins never inherit unrelated credentials.
const SENSITIVE_ENV_PREFIXES: &[&str] = &[
    "VANORA_",
    "ANTHROPIC_",
    "OPENAI_",
    "GEMINI_",
    "GOOGLE_",
    "DEEPSEEK_",
    "OPENROUTER_",
    "MOONSHOT_",
    "KIMI_",
    "MISTRAL_",
    "GROQ_",
    "XAI_",
    "COHERE_",
    "TOGETHER_",
    "FIREWORKS_",
    "PERPLEXITY_",
    "CEREBRAS_",
    "BEDROCK_",
    "AWS_",
    "AZURE_",
    "GCP_",
    "VERTEX_",
    "HUGGINGFACE_",
    "HF_",
    "GITHUB_",
    "GH_",
    "RADIUS_",
    "MINIMAX_",
    "ZAI_",
    "ZHIPU_",
    "DASHSCOPE_",
    "QIANFAN_",
    "VOLC_",
    "ARK_",
    "NPM_TOKEN",
    "CARGO_REGISTRY_",
];

/// Suffixes that mark secret variables in the inherited parent environment.
const SENSITIVE_INHERITED_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET",
    "_SECRET_KEY",
    "_TOKEN",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_PASSWORD",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_AUTH",
    "_AUTH_KEY",
];

/// What a running probe reports, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeEvent {
    /// The handshake completed.
    Ready {
        instance: String,
        account: Option<String>,
    },
    /// A chat message reached the bot.
    Message(Box<MessageEvent>),
    /// The adapter reported a problem or progress.
    Notice(AdapterNotice),
    /// One line the adapter wrote to standard error.
    Log(String),
    /// The adapter stopped; the last event a probe sends. `None` means it
    /// exited cleanly.
    Stopped(Option<String>),
}

/// A running adapter. Dropping the probe stops the adapter.
pub struct Probe {
    events: mpsc::UnboundedReceiver<ProbeEvent>,
    posts: mpsc::UnboundedSender<(ChatRef, String)>,
    task: JoinHandle<()>,
}

impl Probe {
    /// Run an installed channel plugin using the same resolution as the bridge.
    pub fn adapter(adapter: &str, env: BTreeMap<String, String>) -> Result<Self> {
        let program = crate::im::config::adapter_program(adapter)?;
        Ok(Self::spawn(program.into_os_string(), Vec::new(), env))
    }

    /// Run an installed channel plugin bound to a specific pairing code so the
    /// probe enforces exact code matching, cooldown, attempt caps, and
    /// immediate stop on match.
    pub fn adapter_for_pairing(
        adapter: &str,
        env: BTreeMap<String, String>,
        code: impl Into<String>,
    ) -> Result<Self> {
        let program = crate::im::config::adapter_program(adapter)?;
        Ok(Self::spawn_for_pairing(
            program.into_os_string(),
            Vec::new(),
            env,
            code,
        ))
    }

    /// Run `program` with `arguments` as an adapter, with `env` added to the
    /// sanitized environment. `VANORA_*` and sensitive server/provider
    /// variables never reach it.
    pub fn spawn(
        program: OsString,
        arguments: Vec<OsString>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self::spawn_inner(program, arguments, env, None)
    }

    /// Like [`Self::spawn`], enforcing [`PairingGate`] inside the probe.
    pub fn spawn_for_pairing(
        program: OsString,
        arguments: Vec<OsString>,
        env: BTreeMap<String, String>,
        code: impl Into<String>,
    ) -> Self {
        Self::spawn_inner(program, arguments, env, Some(PairingGate::new(code)))
    }

    fn spawn_inner(
        program: OsString,
        arguments: Vec<OsString>,
        env: BTreeMap<String, String>,
        gate: Option<PairingGate>,
    ) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (posts, posts_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let result = drive(program, arguments, env, gate, &events_tx, posts_rx).await;
            let _ = events_tx.send(ProbeEvent::Stopped(
                result.err().map(|error| format!("{error:#}")),
            ));
        });
        Self {
            events,
            posts,
            task,
        }
    }

    /// The next event, if one arrived.
    pub fn try_next(&mut self) -> Option<ProbeEvent> {
        self.events.try_recv().ok()
    }

    /// Wait for the next event; `None` once the probe stopped and every event
    /// was read.
    pub async fn next(&mut self) -> Option<ProbeEvent> {
        self.events.recv().await
    }

    /// Post `markdown` to `chat`, for example to confirm the pairing. Delivery
    /// is best effort: a failure shows up only as a log line.
    pub fn post(&self, chat: ChatRef, markdown: impl Into<String>) {
        let _ = self.posts.send((chat, markdown.into()));
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        // The child process is killed when the aborted task drops it.
        self.task.abort();
    }
}

async fn drive(
    program: OsString,
    arguments: Vec<OsString>,
    env: BTreeMap<String, String>,
    gate: Option<PairingGate>,
    events: &mpsc::UnboundedSender<ProbeEvent>,
    mut posts: mpsc::UnboundedReceiver<(ChatRef, String)>,
) -> Result<()> {
    let spool_dir = create_probe_spool_dir()?;
    let inherited_keys: Vec<OsString> = std::env::vars_os().map(|(key, _)| key).collect();
    let mut command = build_probe_command(&program, &arguments, &env, &inherited_keys);
    let mut child = command
        .spawn()
        .with_context(|| format!("start the adapter {}", program.to_string_lossy()))?;
    let mut stdin = child.stdin.take().context("adapter stdin")?;
    let mut stdout = RecordReader::new(
        BufReader::new(child.stdout.take().context("adapter stdout")?),
        MAX_RECORD_BYTES,
    );
    let stderr = child.stderr.take().context("adapter stderr")?;
    let log_events = events.clone();
    let mut stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                let _ = log_events.send(ProbeEvent::Log(line));
            }
        }
    });

    let handshake = async {
        let hello = match timeout(HANDSHAKE_TIMEOUT, stdout.next_json::<AdapterRecord>()).await {
            Ok(Ok(Some(AdapterRecord::Hello(hello)))) => hello,
            Ok(Ok(Some(other))) => bail!("the adapter sent {other:?} before its hello record"),
            Ok(Ok(None)) => bail!("the adapter stopped before it was ready"),
            Ok(Err(error)) => return Err(error).context("read the adapter hello"),
            Err(_) => bail!(
                "the adapter did not start within {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            ),
        };
        validate_hello(&hello).context("adapter handshake")?;
        write_record(
            &mut stdin,
            &BridgeRecord::HelloOk(HelloOk {
                protocol: PROTOCOL_VERSION,
                durable_inbound: false,
                bridge: format!("vanora-setup/{}", env!("CARGO_PKG_VERSION")),
                spool_dir: spool_dir.path().to_path_buf(),
                locale: "en".into(),
                // Pairing needs the messages of a sender who is not an owner
                // yet, so the adapter must forward everything.
                allowed_senders: None,
            }),
        )
        .await
        .context("write hello_ok")?;
        let _ = events.send(ProbeEvent::Ready {
            instance: hello.instance,
            account: hello.account,
        });
        Ok(())
    };
    let outcome = match handshake.await {
        Ok(()) => serve(&mut stdin, &mut stdout, gate, events, &mut posts).await,
        Err(error) => Err(error),
    };
    drop(stdin);
    // An adapter that failed usually explains why on standard error; wait for
    // those lines before reporting the stop.
    let status = match outcome {
        Ok(()) => timeout(STDERR_DRAIN, child.wait())
            .await
            .ok()
            .and_then(Result::ok),
        Err(_) => {
            let status = timeout(STDERR_DRAIN, child.wait())
                .await
                .ok()
                .and_then(Result::ok);
            if status.is_none() {
                let _ = child.start_kill();
            }
            status
        }
    };
    let _ = timeout(STDERR_DRAIN, &mut stderr_task).await;
    stderr_task.abort();
    // Hold the temporary spool directory until the adapter has stopped.
    drop(spool_dir);
    match (outcome, status) {
        (Err(error), _) => Err(error),
        (Ok(()), Some(status)) if !status.success() => {
            Err(anyhow!("the adapter exited with {status}"))
        }
        (Ok(()), _) => Ok(()),
    }
}

fn build_probe_command(
    program: &OsString,
    arguments: &[OsString],
    env: &BTreeMap<String, String>,
    inherited_keys: &[OsString],
) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("OSC7577_TOKEN")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in inherited_keys {
        if is_sensitive_inherited_env(&key.to_string_lossy()) {
            command.env_remove(key);
        }
    }
    for (key, value) in env {
        if !is_blocked_explicit_env(key) {
            command.env(key, value);
        }
    }
    command
}

fn is_sensitive_inherited_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || SENSITIVE_INHERITED_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

fn is_blocked_explicit_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

async fn serve<R>(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut RecordReader<R>,
    mut gate: Option<PairingGate>,
    events: &mpsc::UnboundedSender<ProbeEvent>,
    posts: &mut mpsc::UnboundedReceiver<(ChatRef, String)>,
) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut sequence = 0u64;
    let mut posts_open = true;
    // Once a pairing confirmation post is sent, stop forwarding messages and
    // end polling as soon as the confirmation reply arrives (or times out).
    let mut confirming_id: Option<String> = None;
    let mut confirm_deadline: Option<tokio::time::Instant> = None;
    // Track per-sender attempts when the caller checks the code itself.
    let mut unscoped_total = 0usize;
    let mut unscoped_sender_last: HashMap<String, (usize, Instant)> = HashMap::new();

    loop {
        let confirm_wait = async {
            match confirm_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = confirm_wait, if confirm_deadline.is_some() => {
                return Ok(());
            }
            record = stdout.next_json::<AdapterRecord>() => match record? {
                Some(AdapterRecord::Message(message)) => {
                    if confirming_id.is_some() {
                        continue;
                    }
                    if message.sender.is_bot {
                        continue;
                    }
                    if !is_private_chat(&message.chat) {
                        let _ = events.send(ProbeEvent::Log(format!(
                            "ignored pairing message from non-direct chat ({:?})",
                            message.chat.kind
                        )));
                        continue;
                    }
                    if let Some(gate) = gate.as_mut() {
                        match gate.check(&message) {
                            PairingOutcome::Matched => {
                                let _ = events.send(ProbeEvent::Message(message));
                                // Give the caller a brief window to queue a
                                // confirmation post, then stop polling immediately.
                                confirm_deadline =
                                    Some(tokio::time::Instant::now() + MATCHED_POST_GRACE);
                            }
                            PairingOutcome::IgnoredBot | PairingOutcome::AlreadyPaired => {}
                            PairingOutcome::RejectedNonPrivate => {
                                let _ = events.send(ProbeEvent::Log(
                                    "ignored pairing message from non-direct chat".to_owned(),
                                ));
                            }
                            PairingOutcome::Cooldown => {
                                let _ = events.send(ProbeEvent::Log(
                                    "pairing attempt ignored during cooldown".to_owned(),
                                ));
                            }
                            PairingOutcome::InvalidCode { remaining } => {
                                let _ = events.send(ProbeEvent::Log(format!(
                                    "incorrect pairing code ({remaining} attempt(s) remaining)"
                                )));
                            }
                            PairingOutcome::LockedOut => {
                                let _ = events.send(ProbeEvent::Log(
                                    "pairing locked out after too many failed attempts".to_owned(),
                                ));
                                bail!("pairing locked out after {MAX_PAIRING_ATTEMPTS} failed attempts");
                            }
                        }
                        continue;
                    }
                    let now = Instant::now();
                    if unscoped_total >= MAX_UNSCOPED_PROBE_MESSAGES {
                        let _ = events.send(ProbeEvent::Log(
                            "pairing stopped after too many attempts".to_owned(),
                        ));
                        bail!("pairing stopped after {MAX_UNSCOPED_PROBE_MESSAGES} attempts");
                    }
                    let entry = unscoped_sender_last
                        .entry(message.sender.id.clone())
                        .or_insert((0, now));
                    if entry.0 >= 2 && now.saturating_duration_since(entry.1) < PAIRING_COOLDOWN {
                        let _ = events.send(ProbeEvent::Log(
                            "pairing attempt ignored during cooldown".to_owned(),
                        ));
                        continue;
                    }
                    entry.0 += 1;
                    entry.1 = now;
                    unscoped_total += 1;
                    let _ = events.send(ProbeEvent::Message(message));
                }
                Some(AdapterRecord::Notice(notice)) => {
                    let _ = events.send(ProbeEvent::Notice(notice));
                }
                Some(AdapterRecord::Reply(reply)) => {
                    if !reply.ok {
                        let reason = reply
                            .error
                            .map(|error| error.message)
                            .unwrap_or_else(|| "no reason given".to_owned());
                        let _ = events.send(ProbeEvent::Log(format!(
                            "the confirmation message was not delivered: {reason}"
                        )));
                    }
                    if confirming_id.as_deref() == Some(reply.reply_to.as_str()) {
                        return Ok(());
                    }
                }
                Some(_) => {}
                None => return Ok(()),
            },
            post = posts.recv(), if posts_open => {
                let Some((chat, markdown)) = post else {
                    posts_open = false;
                    continue;
                };
                sequence += 1;
                let id = format!("setup-{sequence}");
                let record = BridgeRecord::Post(Box::new(PostAction {
                    id: id.clone(),
                    chat,
                    document: Document {
                        markdown,
                        buttons: Vec::new(),
                        attachments: Vec::new(),
                    },
                    reply_to: None,
                    options: ActionOptions::default(),
                }));
                write_record(stdin, &record).await.context("write to the adapter")?;
                confirming_id = Some(id);
                confirm_deadline = Some(tokio::time::Instant::now() + CONFIRMATION_TIMEOUT);
            }
        }
    }
}

/// Create a private temporary spool directory for one pairing probe.
fn create_probe_spool_dir() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("vanora-im-probe-")
        .tempdir()
        .context("create temporary IM probe spool directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict permissions on {}", directory.path().display()))?;
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_command_scrubs_sensitive_server_and_provider_env_vars() {
        let inherited = vec![
            OsString::from("PATH"),
            OsString::from("VANORA_SERVER_TOKEN"),
            OsString::from("OPENAI_API_KEY"),
            OsString::from("ANTHROPIC_API_KEY"),
            OsString::from("AWS_SECRET_ACCESS_KEY"),
            OsString::from("GEMINI_API_KEY"),
            OsString::from("CUSTOM_SERVER_TOKEN"),
            OsString::from("DB_PASSWORD"),
        ];
        let explicit = BTreeMap::from([
            ("TELEGRAM_BOT_TOKEN".to_owned(), "tg-token".to_owned()),
            ("VANORA_SERVER_TOKEN".to_owned(), "blocked".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "blocked-provider".to_owned()),
        ]);
        let command = build_probe_command(&OsString::from("adapter"), &[], &explicit, &inherited);
        let envs: Vec<(String, Option<String>)> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for secret in [
            "VANORA_SERVER_TOKEN",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GEMINI_API_KEY",
            "CUSTOM_SERVER_TOKEN",
            "DB_PASSWORD",
        ] {
            assert!(
                envs.iter()
                    .any(|(key, value)| key == secret && value.is_none()),
                "{secret} must be removed from probe env: {envs:?}"
            );
            assert!(
                envs.iter()
                    .all(|(key, value)| key != secret || value.is_none()),
                "{secret} must never be set in probe env: {envs:?}"
            );
        }
        assert!(
            envs.iter().any(|(key, value)| {
                key == "TELEGRAM_BOT_TOKEN" && value.as_deref() == Some("tg-token")
            }),
            "adapter credentials must pass through: {envs:?}"
        );
    }

    #[test]
    fn probe_spool_dir_is_unique_and_private() {
        let first = create_probe_spool_dir().expect("first spool dir");
        let second = create_probe_spool_dir().expect("second spool dir");
        assert_ne!(first.path(), second.path());
        assert!(
            first
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("vanora-im-probe-"))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(first.path())
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }
}
