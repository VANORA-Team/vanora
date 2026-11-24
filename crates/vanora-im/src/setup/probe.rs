//! Run one adapter for the setup wizard, so the owner can pair by messaging
//! the bot.
//!
//! A probe is a bridge in miniature: it starts the adapter, completes the
//! handshake, and reports what arrives, without a server or a state database.
//! Unlike the bridge, it captures the adapter's standard error, because a
//! terminal UI owns the screen the bridge would print it to.

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use vanora_channel::{
    ActionOptions, AdapterNotice, AdapterRecord, BridgeRecord, ChatRef, Document, HelloOk,
    MAX_RECORD_BYTES, MessageEvent, PROTOCOL_VERSION, PostAction, RecordReader,
    codec::write_record, validate_hello,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the adapter's last words may take to arrive after it exits.
const STDERR_DRAIN: Duration = Duration::from_secs(1);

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
    /// Run a bundled adapter from this executable, as the bridge does.
    pub fn bundled(adapter: &str, env: BTreeMap<String, String>) -> Result<Self> {
        let executable =
            std::env::current_exe().context("locate the vanora executable that runs adapters")?;
        Ok(Self::spawn(
            executable.into_os_string(),
            vec!["channel".into(), adapter.into()],
            env,
        ))
    }

    /// Run `program` with `arguments` as an adapter, with `env` added to the
    /// inherited environment. `VANORA_*` variables never reach it.
    pub fn spawn(
        program: OsString,
        arguments: Vec<OsString>,
        env: BTreeMap<String, String>,
    ) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (posts, posts_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let result = drive(program, arguments, env, &events_tx, posts_rx).await;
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
    events: &mpsc::UnboundedSender<ProbeEvent>,
    mut posts: mpsc::UnboundedReceiver<(ChatRef, String)>,
) -> Result<()> {
    let mut command = Command::new(&program);
    command
        .args(&arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("VANORA_")
        {
            command.env_remove(key);
        }
    }
    for (key, value) in &env {
        if !key.to_ascii_uppercase().starts_with("VANORA_") {
            command.env(key, value);
        }
    }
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
                spool_dir: spool_dir(),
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
        Ok(()) => serve(&mut stdin, &mut stdout, events, &mut posts).await,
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
    match (outcome, status) {
        (Err(error), _) => Err(error),
        (Ok(()), Some(status)) if !status.success() => {
            Err(anyhow!("the adapter exited with {status}"))
        }
        (Ok(()), _) => Ok(()),
    }
}

async fn serve<R>(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut RecordReader<R>,
    events: &mpsc::UnboundedSender<ProbeEvent>,
    posts: &mut mpsc::UnboundedReceiver<(ChatRef, String)>,
) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut sequence = 0u64;
    let mut posts_open = true;
    loop {
        tokio::select! {
            record = stdout.next_json::<AdapterRecord>() => match record? {
                Some(AdapterRecord::Message(message)) => {
                    let _ = events.send(ProbeEvent::Message(message));
                }
                Some(AdapterRecord::Notice(notice)) => {
                    let _ = events.send(ProbeEvent::Notice(notice));
                }
                Some(AdapterRecord::Reply(reply)) if !reply.ok => {
                    let reason = reply
                        .error
                        .map(|error| error.message)
                        .unwrap_or_else(|| "no reason given".to_owned());
                    let _ = events.send(ProbeEvent::Log(format!(
                        "the confirmation message was not delivered: {reason}"
                    )));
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
                let record = BridgeRecord::Post(Box::new(PostAction {
                    id: format!("setup-{sequence}"),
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
            }
        }
    }
}

/// Where the adapter may save attachments a user sends while pairing.
fn spool_dir() -> PathBuf {
    let directory = std::env::temp_dir().join("vanora-im-setup");
    let _ = std::fs::create_dir_all(&directory);
    directory
}
