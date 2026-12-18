//! The bridge: channel registry, per-chat actors, and inbound dispatch.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use crate::im::channel::{
    ActionOptions, AdapterRecord, BridgeRecord, ChatKind, ChatRef, Document, PostAction,
};
use crate::remote::RemotePeer;
use crate::runtime::plugins::PluginManager;
use anyhow::{Context, Result, bail};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

/// How long graceful shutdown waits for binding actors to finish in-flight
/// outbound sends before aborting them.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

use crate::im::{
    binding::{self, ActorContext, ActorMessage, BindingKey, ChannelServices},
    config::{GroupConfig, ImConfig, group_for},
    presentation::{Behavior, Presentation},
    state::State,
    supervisor::{Channel, InboundRecord},
};

/// A running bridge shared by the inbound reader and tests.
#[derive(Clone)]
pub struct Bridge {
    inner: Arc<BridgeInner>,
}

struct BridgeInner {
    peer: RemotePeer,
    state: Arc<State>,
    owners: Arc<Vec<String>>,
    groups: Arc<Vec<GroupConfig>>,
    /// Maps button callback tokens posted to a group's configured
    /// `ownerDmChatId` back to the owning group's [`BindingKey`].
    owner_dm_tokens: Arc<Mutex<HashMap<String, BindingKey>>>,
    /// The last direct chat an owner spoke from, per instance. A test message
    /// from a control surface has no inbound record to answer, so it goes to
    /// the conversation the owner already started.
    owner_dms: Arc<Mutex<HashMap<String, ChatRef>>>,
    channels: HashMap<String, Arc<Channel>>,
    services: HashMap<String, ChannelServices>,
    actors: Mutex<Actors>,
}

#[derive(Default)]
struct Actors {
    stopped: bool,
    workers: HashMap<BindingKey, ActorWorker>,
}

struct ActorWorker {
    sender: mpsc::UnboundedSender<ActorMessage>,
    task: JoinHandle<()>,
}

impl Bridge {
    /// Open the bridge state and prepare its channels for inbound records.
    pub async fn start(config: ImConfig, channels: Vec<Channel>) -> Result<Self> {
        Self::start_with_plugins(config, channels, None).await
    }

    /// Open the bridge with an optional ordinary plugin catalog for configured presentation services.
    pub async fn start_with_plugins(
        config: ImConfig,
        channels: Vec<Channel>,
        plugins: Option<Arc<PluginManager>>,
    ) -> Result<Self> {
        let token = config.server_token()?;
        let peer = RemotePeer::new(&config.require_server()?.url, token)
            .context("configure the remote Vanora peer")?;
        Self::start_with_peer(config, channels, plugins, peer).await
    }

    pub(super) async fn start_with_peer(
        config: ImConfig,
        channels: Vec<Channel>,
        plugins: Option<Arc<PluginManager>>,
        peer: RemotePeer,
    ) -> Result<Self> {
        config.validate()?;
        let mut instances = HashSet::new();
        for channel in &channels {
            if !instances.insert(&channel.instance) {
                bail!(
                    "multiple adapters reported instance {:?}; configure distinct adapter instance IDs",
                    channel.instance
                );
            }
        }
        for entry in config.channels.iter().filter(|entry| entry.enabled) {
            if let Some(name) = &entry.agent_service
                && !plugins.as_ref().is_some_and(|plugins| {
                    plugins
                        .snapshot()
                        .get_service(&tenon::ServiceKey::from(name.as_str()))
                        .is_some()
                })
            {
                bail!("agentService {name} unavailable for {}", entry.name);
            }
        }
        let services = plugins.map_or_else(HashMap::new, |plugins| {
            config
                .channels
                .iter()
                .filter(|entry| entry.enabled)
                .filter_map(|entry| {
                    let presentation = entry
                        .presentation_service
                        .as_deref()
                        .map(|name| Presentation::new(plugins.clone(), name));
                    let behavior = entry
                        .behavior_service
                        .as_deref()
                        .map(|name| Behavior::new(plugins.clone(), name));
                    let agent = entry
                        .agent_service
                        .as_deref()
                        .map(|name| binding::AgentService {
                            plugins: plugins.clone(),
                            key: name.into(),
                        });
                    let events =
                        (!entry.event_plugins.is_empty()).then(|| binding::ChannelEvents {
                            plugins: plugins.clone(),
                            allowed: entry.event_plugins.clone().into(),
                        });
                    let bridged = presentation.is_some()
                        || behavior.is_some()
                        || agent.is_some()
                        || events.is_some();
                    bridged.then(|| {
                        (
                            entry.name.clone(),
                            ChannelServices {
                                agent,
                                presentation,
                                behavior,
                                events,
                            },
                        )
                    })
                })
                .collect()
        });
        let state =
            Arc::new(State::open(&config.state_path()).context("open the IM bridge state")?);
        let registry = channels
            .into_iter()
            .map(|channel| (channel.name.clone(), Arc::new(channel)))
            .collect();
        let bridge = Self {
            inner: Arc::new(BridgeInner {
                peer,
                state,
                owners: Arc::new(config.owners),
                groups: Arc::new(config.groups),
                owner_dm_tokens: Arc::new(Mutex::default()),
                owner_dms: Arc::new(Mutex::default()),
                channels: registry,
                services,
                actors: Mutex::default(),
            }),
        };
        for channel in bridge.channels() {
            bridge.recover_outbox(&channel).await;
            if let Some(agent) = bridge
                .inner
                .services
                .get(&channel.name)
                .and_then(|services| services.agent.as_ref())
            {
                for wake in bridge
                    .inner
                    .state
                    .service_wakes_async(channel.instance.clone(), agent.key.as_str().to_owned())
                    .await?
                {
                    bridge.send(&wake.key, &channel, ActorMessage::RestoreWake)?;
                }
            }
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
            if self
                .send(&key, channel, ActorMessage::Recover(Box::new(record)))
                .is_err()
            {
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
        let Some(chat) = record_chat(&record.record) else {
            return Ok(());
        };
        let group = group_for(
            &self.inner.groups,
            &channel.instance,
            &chat.id,
            chat.thread_id.as_deref().unwrap_or_default(),
        );
        // Drop records from bots and unauthorized senders before they reach an
        // actor, so strangers cannot create actors or queue work.
        if let Some(sender) = record_sender(&record.record) {
            let authorized = !sender.is_bot
                && (self.is_owner(&channel.instance, &sender.id)
                    || group.is_some_and(|group| group.resolve_member(sender).is_some()));
            if !authorized {
                if !sender.is_bot && matches!(record.record, AdapterRecord::Message(_)) {
                    eprintln!(
                        "vanora im: ignoring message from {} on {}: not an owner or group member",
                        sender.id, channel.instance
                    );
                }
                match &record.record {
                    AdapterRecord::Message(message) => channel.complete_inbound(&message.event_id),
                    AdapterRecord::Action(action) => channel.complete_inbound(&action.event_id),
                    _ => {}
                }
                return Ok(());
            }
        }
        if let Some(sender) = record_sender(&record.record)
            && self.is_owner(&channel.instance, &sender.id)
            && chat.kind == ChatKind::Dm
            && chat.thread_id.is_none()
            && matches!(record.record, AdapterRecord::Message(_))
        {
            self.inner
                .owner_dms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(channel.instance.clone(), chat.clone());
        }
        // Route Owner DM button replies for group approvals back to the owning
        // group's actor so its token registry and session handle the approval.
        let key = if let AdapterRecord::Action(action) = &record.record
            && self.is_owner(&channel.instance, &action.sender.id)
            && let Some(routed) = self
                .inner
                .owner_dm_tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&action.value)
                .filter(|key| {
                    key.instance == channel.instance
                        && group_for(
                            &self.inner.groups,
                            &key.instance,
                            &key.chat_id,
                            key.thread(),
                        )
                        .and_then(|group| group.owner_dm_chat_id.as_deref())
                            == Some(chat.id.as_str())
                })
                .cloned()
        {
            routed
        } else {
            BindingKey::new(&channel.instance, chat)
        };
        self.send(&key, &channel, ActorMessage::Inbound(Box::new(record)))
    }

    /// Deliver one host-originated message to the owner's direct chat.
    ///
    /// The daemon owns the adapter connections, so a control surface asks here
    /// instead of opening a second connection. The target is the last direct
    /// conversation the owner started; without one there is no chat to address.
    pub async fn test_message(&self, channel: &str, markdown: &str) -> Result<()> {
        let (instance, handle) = self
            .inner
            .channels
            .get(channel)
            .map(|handle| (handle.instance.clone(), handle.clone()))
            .with_context(|| format!("unknown IM channel {channel:?}"))?;
        let chat = self
            .inner
            .owner_dms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&instance)
            .cloned()
            .with_context(|| format!("channel {channel:?} has no owner conversation yet"))?;
        let id = format!("im-test-{}", Uuid::new_v4());
        let record = BridgeRecord::Post(Box::new(PostAction {
            id,
            chat,
            document: Document {
                markdown: markdown.to_owned(),
                buttons: Vec::new(),
                attachments: Vec::new(),
            },
            reply_to: None,
            options: ActionOptions::default(),
        }));
        let reply = handle.send(record).await?;
        if !reply.ok {
            let message = reply
                .error
                .map(|error| error.message)
                .unwrap_or_else(|| "the adapter refused the message".to_owned());
            bail!("channel {channel:?} rejected the test message: {message}");
        }
        Ok(())
    }

    /// Stop all chats gracefully, allowing in-flight outbound sends to finish
    /// within a bounded drain window before aborting stuck tasks.
    pub async fn stop(&self) {
        let tasks = self.close_actors();
        let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        for mut task in tasks {
            if timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }

    /// Close actor mailboxes without aborting tasks so in-flight outbound
    /// requests can complete and settle their outbox entries.
    fn close_actors(&self) -> Vec<JoinHandle<()>> {
        let mut actors = self
            .inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        actors.stopped = true;
        actors
            .workers
            .drain()
            .map(|(_, worker)| {
                drop(worker.sender);
                worker.task
            })
            .collect()
    }

    pub(crate) fn cancel_actors(&self) -> Vec<JoinHandle<()>> {
        let mut actors = self
            .inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        actors.stopped = true;
        actors
            .workers
            .drain()
            .map(|(_, worker)| {
                worker.task.abort();
                worker.task
            })
            .collect()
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

    fn send(
        &self,
        key: &BindingKey,
        channel: &Arc<Channel>,
        mut message: ActorMessage,
    ) -> Result<()> {
        let mut actors = self
            .inner
            .actors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if actors.stopped {
            bail!("the IM bridge has stopped");
        }
        // Sending and retiring an idle actor share this lock. A message
        // therefore reaches the old actor before it retires, or starts a new one.
        for _ in 0..2 {
            let worker = actors.workers.entry(key.clone()).or_insert_with(|| {
                let bridge = Arc::downgrade(&self.inner);
                let key = key.clone();
                let group = group_for(
                    &self.inner.groups,
                    &key.instance,
                    &key.chat_id,
                    key.thread(),
                )
                .cloned();
                let (sender, task) = binding::spawn_worker(
                    ActorContext {
                        key: key.clone(),
                        owners: self.inner.owners.clone(),
                        group,
                        owner_dm_tokens: self.inner.owner_dm_tokens.clone(),
                        state: self.inner.state.clone(),
                        client: self.inner.peer.clone(),
                        channel: channel.clone(),
                    },
                    self.inner.services.get(&channel.name).cloned(),
                    move |receiver| {
                        let Some(bridge) = bridge.upgrade() else {
                            return true;
                        };
                        let mut actors =
                            bridge.actors.lock().unwrap_or_else(PoisonError::into_inner);
                        if !receiver.is_empty() {
                            return false;
                        }
                        actors.workers.remove(&key);
                        true
                    },
                );
                ActorWorker { sender, task }
            });
            match worker.sender.send(message) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    message = error.0;
                    actors.workers.remove(key);
                }
            }
        }
        bail!(
            "the binding actor for {}:{} stopped",
            key.instance,
            key.chat_id
        )
    }
}

fn record_sender(record: &AdapterRecord) -> Option<&crate::im::channel::Sender> {
    match record {
        AdapterRecord::Message(message) => Some(&message.sender),
        AdapterRecord::Action(action) => Some(&action.sender),
        AdapterRecord::Notice(_) | AdapterRecord::Hello(_) | AdapterRecord::Reply(_) => None,
    }
}

/// The chat a persisted outbox action belongs to.
fn recovered_chat(record: &BridgeRecord) -> Option<&crate::im::channel::ChatRef> {
    match record {
        BridgeRecord::Post(post) => Some(&post.chat),
        BridgeRecord::Edit(edit) => Some(&edit.chat),
        BridgeRecord::Delete(delete) => Some(&delete.chat),
        BridgeRecord::Typing(_) | BridgeRecord::AnswerAction(_) | BridgeRecord::HelloOk(_) => None,
    }
}

fn record_chat(record: &AdapterRecord) -> Option<&crate::im::channel::ChatRef> {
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
