//! Inbound service dispatch stays inside the binding actor. The guest chooses
//! a reply or a prompt. The actor retains the recipient and sender identity.

use super::*;
use crate::{im::state::now_ms, protocol::request_submission_ref, runtime::plugins::PluginManager};
use tenon::ServiceKey;
use vanora_plugin_sdk::im::{AgentAction, AgentDecision, AgentEvent};

#[derive(Clone)]
pub(crate) struct AgentService {
    pub plugins: Arc<PluginManager>,
    pub key: ServiceKey,
}

impl AgentService {
    pub(super) fn accepts(&self, provider: &str) -> bool {
        self.plugins
            .snapshot()
            .get_service(&self.key)
            .is_some_and(|p| p.provider_id.as_str() == provider)
    }

    fn authorize_outlet(&self, actor: &BindingActor, session: &str) {
        let snapshot = self.plugins.snapshot();
        let Some(service) = snapshot.get_service(&self.key) else {
            return;
        };
        let sender = actor.self_sender.clone();
        let provider = service.provider_id.to_string();
        let session = session.to_owned();
        self.plugins.bind_outlet(
            provider.clone(),
            actor.key.hash(),
            Box::new(move |text| {
                sender.upgrade().is_some_and(|s| {
                    s.send(ActorMessage::PluginNotice {
                        session: session.clone(),
                        provider: provider.clone(),
                        text: text.to_owned(),
                    })
                    .is_ok()
                })
            }),
        );
    }
    async fn decide(&self, method: &str, event: &AgentEvent) -> Result<AgentDecision> {
        let snapshot = self.plugins.snapshot();
        let provider = snapshot
            .get_service(&self.key)
            .context("agent service unavailable")?;
        let response = provider
            .host
            .handle_channel_event(self.key.as_str(), method, &serde_json::to_string(event)?)
            .await?;
        let decision: AgentDecision = serde_json::from_str(&response)?;
        match (decision.action, decision.text.as_deref()) {
            (AgentAction::Prompt | AgentAction::Reply, Some(text))
                if !text.trim().is_empty() && text.len() <= 65536 => {}
            (AgentAction::Pass, None) if method == "message" => (),
            (AgentAction::Ignore, None) => (),
            _ => bail!("invalid agent service response"),
        }
        if decision.wake_after_ms.is_some() && !event.owner {
            bail!("only an owner can schedule a wake");
        }
        Ok(decision)
    }
}

impl BindingActor {
    pub(super) async fn route_event(
        &mut self,
        event_id: &str,
        message: Option<&MessageEvent>,
        text: String,
        images: Vec<Value>,
        member: Option<InboundMember>,
    ) -> Result<()> {
        let service = self
            .services
            .agent
            .clone()
            .context("missing agent service")?;
        let mut session_id = self.ensure_session().await?;
        let mut request = InboundRequest::new_for_member(
            session_id.clone(),
            RpcCommand::Prompt {
                id: Some(format!("im-{}", Uuid::new_v4())),
                message: text,
                images,
                streaming_behavior: None,
                intent: None,
            },
            member,
        );
        let RpcCommand::Prompt { message: body, .. } = &mut request.command else {
            unreachable!()
        };
        let event = AgentEvent {
            instance: self.key.instance.clone(),
            binding: self.key.hash(),
            session_id: session_id.clone(),
            submission_ref: request_submission_ref(
                request
                    .request_id
                    .as_deref()
                    .context("missing submission ID")?,
            ),
            event_id: sha256_hex(event_id),
            owner: request.member.is_none(),
            mentioned: message.is_some_and(|m| m.mention),
            group: self.group.is_some() || requires_mention(self.chat.kind),
            text: body.clone(),
            now_ms: now_ms(),
        };
        if event.owner {
            service.authorize_outlet(self, &session_id);
        }
        let decision = service
            .decide(if message.is_some() { "message" } else { "wake" }, &event)
            .await?;
        let owner = message
            .map(|m| m.sender.id.clone())
            .or_else(|| self.wake.as_ref().map(|wake| wake.owner.clone()))
            .context("missing event sender")?;
        let text = decision.text.unwrap_or_default();
        match decision.action {
            AgentAction::Pass | AgentAction::Prompt => {
                if decision.action == AgentAction::Prompt {
                    *body = text;
                }
                let prompted = self.submit_prompt(event_id, request).await?;
                if prompted != session_id {
                    session_id = prompted;
                    if event.owner {
                        service.authorize_outlet(self, &session_id);
                    }
                }
            }
            AgentAction::Ignore | AgentAction::Reply => {
                if decision.action == AgentAction::Reply {
                    self.post_text(&text);
                }
                self.complete_inbound(event_id).await?;
            }
        }
        if let Some(delay) = decision
            .wake_after_ms
            .or_else(|| message.is_none().then_some(0))
        {
            let due = (delay > 0)
                .then(|| now_ms().saturating_add(delay.clamp(1000, 2_592_000_000) as i64));
            self.state
                .schedule_wake_async(
                    self.key.clone(),
                    session_id,
                    service.key.as_str().to_owned(),
                    owner,
                    due.map(|time| (time, self.chat.kind)),
                )
                .await?;
            self.load_wake().await?;
        }
        Ok(())
    }

    pub(super) async fn load_wake(&mut self) -> Result<()> {
        let Some(service) = &self.services.agent else {
            return Ok(());
        };
        self.wake = self
            .state
            .current_wake_async(self.key.clone(), service.key.as_str().to_owned())
            .await?
            .filter(|wake| self.is_owner(&wake.owner));
        if let Some(wake) = &self.wake {
            // A binding key alone cannot distinguish a DM from a group after restart.
            self.chat.kind = wake.chat_kind;
            service.authorize_outlet(self, &wake.session_id);
            self.ensure_session().await?;
        }
        Ok(())
    }

    pub(super) async fn fire_wake(&mut self) -> Result<()> {
        let Some(expected) = self.wake.clone() else {
            return Ok(());
        };
        self.load_wake().await?;
        if self.wake.as_ref().is_none_or(|wake| wake.id != expected.id) {
            return Ok(());
        }
        let event_id = format!("im-wake-{}", expected.id);
        // A staged prompt may already have reached the server before a crash.
        // Replay that exact envelope, never a fresh prompt for the same wake.
        if self.replay_inbound(&event_id, None).await? {
            self.state
                .schedule_wake_async(
                    self.key.clone(),
                    expected.session_id,
                    expected.service,
                    expected.owner,
                    None,
                )
                .await?;
            self.wake = None;
            return Ok(());
        }
        self.route_event(&event_id, None, String::new(), Vec::new(), None)
            .await
    }
}
