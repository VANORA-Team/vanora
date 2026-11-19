//! The bridge: channel registry, per-chat actors, and inbound dispatch.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;
use vanora_channel::AdapterRecord;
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
    actors: Mutex<HashMap<BindingKey, mpsc::Sender<ActorMessage>>>,
}

impl Bridge {
    /// Open the bridge state and prepare its channels for inbound records.
    pub async fn start(config: ImConfig, channels: Vec<Channel>) -> Result<Self> {
        config.validate()?;
        let token = config.server_token()?;
        let client = RemoteServerClient::new(&config.server.url, token)
            .context("create the Vanora server client")?;
        let state =
            Arc::new(State::open(&config.state_path()).context("open the IM bridge state")?);
        let mut registry = HashMap::new();
        for channel in channels {
            let channel = Arc::new(channel);
            binding::spawn_outbox_recovery(channel.clone(), state.clone());
            registry.insert(channel.name.clone(), channel);
        }
        Ok(Self {
            inner: Arc::new(BridgeInner {
                client,
                state,
                owners: Arc::new(config.owners),
                channels: registry,
                actors: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// Deliver one adapter record to the actor of its chat.
    pub async fn ingest(&self, record: InboundRecord) -> Result<()> {
        let Some(channel) = self.inner.channels.get(&record.channel).cloned() else {
            bail!("inbound record for unknown channel {:?}", record.channel);
        };
        let Some(chat) = record_chat(&record.record) else {
            return Ok(());
        };
        let key = BindingKey::new(&channel.instance, chat);
        let actor = self.actor(key.clone(), channel);
        if actor
            .send(ActorMessage::Inbound(Box::new(record)))
            .await
            .is_err()
        {
            bail!(
                "the binding actor for {}:{} stopped",
                key.instance,
                key.chat_id
            );
        }
        Ok(())
    }

    /// The channels this bridge drives.
    pub fn channels(&self) -> Vec<Arc<Channel>> {
        self.inner.channels.values().cloned().collect()
    }

    fn actor(&self, key: BindingKey, channel: Arc<Channel>) -> mpsc::Sender<ActorMessage> {
        let mut actors = self
            .inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = actors.get(&key) {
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
