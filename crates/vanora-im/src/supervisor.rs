//! Adapter process supervision and action correlation.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::BufReader,
    process::Command,
    sync::{mpsc, oneshot, watch},
    time::{Instant, sleep, timeout},
};
use vanora_channel::{
    ActionReply, AdapterRecord, BridgeRecord, Capabilities, HelloOk, MAX_RECORD_BYTES,
    PROTOCOL_VERSION,
    codec::{read_json, write_record},
    validate_hello,
};

use crate::config::{ChannelConfig, ImConfig};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const HEALTHY_RUN: Duration = Duration::from_secs(60);
const OUTBOUND_CAPACITY: usize = 64;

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
    pub capabilities: Capabilities,
    outbound: mpsc::Sender<Outbound>,
}

struct Outbound {
    record: BridgeRecord,
    reply: oneshot::Sender<Result<ActionReply>>,
}

struct ChannelRuntime {
    config: ChannelConfig,
    spool_dir: PathBuf,
    locale: String,
}

impl Channel {
    /// Send one action and wait for the adapter's reply.
    ///
    /// A disconnected adapter fails the waiting call instead of leaving it
    /// pending. The caller owns retry policy.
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
            Ok(Err(_)) => bail!(
                "channel {:?} stopped before replying to action {id}",
                self.name
            ),
            Err(_) => bail!(
                "channel {:?} did not reply to action {id} within {}s",
                self.name,
                ACTION_TIMEOUT.as_secs()
            ),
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
        std::fs::create_dir_all(&spool_dir)
            .with_context(|| format!("create spool directory {}", spool_dir.display()))?;
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (ready, ready_rx) = oneshot::channel();
        let runtime = ChannelRuntime {
            config: channel.clone(),
            spool_dir,
            locale: config.locale.clone(),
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
                outbound,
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
    let mut command = Command::new(&runtime.config.command[0]);
    command
        .args(&runtime.config.command[1..])
        .envs(&runtime.config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("start adapter {:?}", runtime.config.name))?;
    let mut stdin = child.stdin.take().context("adapter stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().context("adapter stdout")?);

    let hello = match timeout(
        HANDSHAKE_TIMEOUT,
        read_json::<_, AdapterRecord>(&mut stdout, MAX_RECORD_BYTES),
    )
    .await
    {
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
    write_record(
        &mut stdin,
        &BridgeRecord::HelloOk(HelloOk {
            protocol: PROTOCOL_VERSION,
            bridge: format!("vanora/{}", env!("CARGO_PKG_VERSION")),
            spool_dir: runtime.spool_dir.clone(),
            locale: runtime.locale.clone(),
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
            incoming = read_json::<_, AdapterRecord>(&mut stdout, MAX_RECORD_BYTES) => {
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
        let _ = sender.send(Err(anyhow!(
            "adapter {:?} disconnected",
            runtime.config.name
        )));
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    outcome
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
    use super::*;

    #[test]
    fn channel_names_are_sanitized_for_spool_directories() {
        assert_eq!(sanitize_name("tg-main_1"), "tg-main_1");
        assert_eq!(sanitize_name("../escape"), ".._escape");
    }
}
