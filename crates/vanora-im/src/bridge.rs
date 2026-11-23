//! The bridge: channel registry, per-chat actors, and inbound dispatch.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;
use vanora_channel::{AdapterRecord, BridgeRecord};
use vanora_client::RemoteServerClient;

use crate::{
    binding::{self, ActorContext, ActorMessage, BindingKey},
    config::ImConfig,
    state::State,
    supervisor::{Channel, InboundRecord},
};

/// A running bridge shared by the inbound reader and tests.
#[derive(Clone)]
pub struct Bridge {
    inner: Arc<BridgeInner>,
}

struct BridgeInner {
    client: RemoteServerClient,
    state: Arc<State>,
    owners: Arc<Vec<String>>,
    channels: HashMap<String, Arc<Channel>>,
    actors: Mutex<HashMap<BindingKey, mpsc::UnboundedSender<ActorMessage>>>,
}

impl Bridge {
    /// Open the bridge state and prepare its channels for inbound records.
    pub async fn start(config: ImConfig, channels: Vec<Channel>) -> Result<Self> {
        config.validate()?;
        let token = config.server_token()?;
        let client = RemoteServerClient::new(&config.require_server()?.url, token)
            .context("create the Vanora server client")?;
        let state =
            Arc::new(State::open(&config.state_path()).context("open the IM bridge state")?);
        let registry = channels
            .into_iter()
            .map(|channel| (channel.name.clone(), Arc::new(channel)))
            .collect();
        let bridge = Self {
            inner: Arc::new(BridgeInner {
                client,
                state,
                owners: Arc::new(config.owners),
                channels: registry,
                actors: Mutex::new(HashMap::new()),
            }),
        };
        for channel in bridge.channels() {
            bridge.recover_outbox(&channel).await;
        }
        Ok(bridge)
    }

    /// Hand the actions a previous run persisted but never finished to the
    /// workers of their chats, ahead of new traffic, so they are paced like
    /// any other action.
    async fn recover_outbox(&self, channel: &Arc<Channel>) {
        let entries = match self.inner.state.pending_outbox(&channel.instance).await {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("vanora im: read outbox for {}: {error:#}", channel.instance);
                return;
            }
        };
        let (records, dropped) = binding::recovery_plan(entries);
        for action_id in &dropped {
            self.inner.state.complete_outbox(action_id);
        }
        for record in records {
            let Some(chat) = recovered_chat(&record) else {
                continue;
            };
            let key = BindingKey::new(&channel.instance, chat);
            let actor = self.actor(key, channel.clone());
            if actor.send(ActorMessage::Recover(Box::new(record))).is_err() {
                eprintln!(
                    "vanora im: the binding actor for {} stopped before recovery",
                    channel.instance
                );
            }
        }
    }

    /// Deliver one adapter record to the actor of its chat.
    ///
    /// Routing never waits on a chat: actor mailboxes are unbounded, so one
    /// busy chat cannot hold up the records of other chats or channels.
    pub async fn ingest(&self, record: InboundRecord) -> Result<()> {
        let Some(channel) = self.inner.channels.get(&record.channel).cloned() else {
            bail!("inbound record for unknown channel {:?}", record.channel);
        };
        if let AdapterRecord::Notice(notice) = &record.record
            && notice.chat.is_none()
        {
            eprintln!(
                "vanora im: [{}] adapter {:?}: {}",
                record.channel, notice.level, notice.message
            );
            return Ok(());
        }
        // Drop records from bots and non-owners before they reach an actor, so
        // strangers cannot create actors or queue work.
        if let Some(sender) = record_sender(&record.record)
            && (sender.is_bot || !self.is_owner(&channel.instance, &sender.id))
        {
            if !sender.is_bot && matches!(record.record, AdapterRecord::Message(_)) {
                eprintln!(
                    "vanora im: ignoring message from {} on {}: not an owner",
                    sender.id, channel.instance
                );
            }
            return Ok(());
        }
        let Some(chat) = record_chat(&record.record) else {
            return Ok(());
        };
        let key = BindingKey::new(&channel.instance, chat);
        let mut message = ActorMessage::Inbound(Box::new(record));
        // A stopped actor (for example after a panic) is replaced once.
        for _ in 0..2 {
            let actor = self.actor(key.clone(), channel.clone());
            match actor.send(message) {
                Ok(()) => return Ok(()),
                Err(returned) => {
                    message = returned.0;
                    self.remove_actor(&key);
                }
            }
        }
        bail!(
            "the binding actor for {}:{} stopped",
            key.instance,
            key.chat_id
        )
    }

    /// The channels this bridge drives.
    pub fn channels(&self) -> Vec<Arc<Channel>> {
        self.inner.channels.values().cloned().collect()
    }

    fn is_owner(&self, instance: &str, sender_id: &str) -> bool {
        let owner = format!("{instance}:{sender_id}");
        self.inner
            .owners
            .iter()
            .any(|candidate| candidate == &owner)
    }

    fn remove_actor(&self, key: &BindingKey) {
        self.inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }

    fn actor(&self, key: BindingKey, channel: Arc<Channel>) -> mpsc::UnboundedSender<ActorMessage> {
        let mut actors = self
            .inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = actors.get(&key).filter(|sender| !sender.is_closed()) {
            return sender.clone();
        }
        let sender = binding::spawn(ActorContext {
            key: key.clone(),
            owners: self.inner.owners.clone(),
            state: self.inner.state.clone(),
            client: self.inner.client.clone(),
            channel,
        });
        actors.insert(key, sender.clone());
        sender
    }
}

fn record_sender(record: &AdapterRecord) -> Option<&vanora_channel::Sender> {
    match record {
        AdapterRecord::Message(message) => Some(&message.sender),
        AdapterRecord::Action(action) => Some(&action.sender),
        AdapterRecord::Notice(_) | AdapterRecord::Hello(_) | AdapterRecord::Reply(_) => None,
    }
}

/// The chat a persisted outbox action belongs to.
fn recovered_chat(record: &BridgeRecord) -> Option<&vanora_channel::ChatRef> {
    match record {
        BridgeRecord::Post(post) => Some(&post.chat),
        BridgeRecord::Edit(edit) => Some(&edit.chat),
        BridgeRecord::Delete(delete) => Some(&delete.chat),
        BridgeRecord::Typing(_) | BridgeRecord::AnswerAction(_) | BridgeRecord::HelloOk(_) => None,
    }
}

fn record_chat(record: &AdapterRecord) -> Option<&vanora_channel::ChatRef> {
    match record {
        AdapterRecord::Message(message) => Some(&message.chat),
        AdapterRecord::Action(action) => Some(&action.chat),
        AdapterRecord::Notice(notice) => notice.chat.as_ref(),
        AdapterRecord::Hello(_) | AdapterRecord::Reply(_) => None,
    }
}

/// Feed supervised adapter records into the bridge until the channel closes.
pub async fn forward_inbound(bridge: Bridge, mut inbound: mpsc::Receiver<InboundRecord>) {
    while let Some(record) = inbound.recv().await {
        if let Err(error) = bridge.ingest(record).await {
            eprintln!("vanora im: {error:#}");
        }
    }
}
