use std::collections::VecDeque;
use std::sync::Arc;

use crate::protocol::SessionActiveRun;
use crate::runtime::AgentEvent;

use super::EVENT_JOURNAL_MAX_RECORD_BYTES;
use crate::service::sessions::SharedEvent;

const MAX_ACTIVE_RUN_EVENTS: usize = 2_048;
const MAX_ACTIVE_RUN_BYTES: usize = 1024 * 1024;

/// Transient prompt output held until its corresponding message is committed.
pub(super) struct ActiveRun {
    run_id: String,
    prompt_id: Option<String>,
    submission_ref: Option<String>,
    turn: Option<usize>,
    events: VecDeque<BufferedEvent>,
    bytes: usize,
    truncated: bool,
}

#[derive(PartialEq, Eq)]
enum EventOwner {
    Assistant,
    Tool(String),
}

struct BufferedEvent {
    owner: EventOwner,
    /// Shared with the event journal and subscribers instead of copied.
    payload: Arc<SharedEvent>,
    bytes: usize,
}

impl ActiveRun {
    pub(super) fn new(run_id: &str, prompt_id: Option<&str>, submission_ref: Option<&str>) -> Self {
        Self {
            run_id: run_id.to_owned(),
            prompt_id: prompt_id.map(str::to_owned),
            submission_ref: submission_ref.map(str::to_owned),
            turn: None,
            events: VecDeque::new(),
            bytes: 0,
            truncated: false,
        }
    }

    pub(super) fn observe(&mut self, event: &AgentEvent, payload: &Arc<SharedEvent>, bytes: usize) {
        let owner = match event {
            AgentEvent::AgentStart => {
                self.turn = None;
                self.clear();
                return;
            }
            AgentEvent::TurnStart { turn } => {
                self.turn = Some(*turn);
                self.clear();
                return;
            }
            AgentEvent::TurnEnd { .. } => {
                self.clear();
                return;
            }
            AgentEvent::MessageStart { message } if message["role"] == "assistant" => {
                self.remove(&EventOwner::Assistant);
                EventOwner::Assistant
            }
            AgentEvent::MessageEnd { message } => {
                match message["role"].as_str() {
                    Some("assistant") => self.remove(&EventOwner::Assistant),
                    Some("toolResult") => {
                        if let Some(id) = message["toolCallId"].as_str() {
                            self.remove(&EventOwner::Tool(id.to_owned()));
                        }
                    }
                    _ => {}
                }
                return;
            }
            AgentEvent::TextDelta { .. } | AgentEvent::AssistantStream { .. } => {
                EventOwner::Assistant
            }
            // Parallel tools can emit their end event while another tool is
            // still running. Keep that result until it reaches the transcript.
            AgentEvent::ToolCallStart { id, .. }
            | AgentEvent::ToolCallPreview { id, .. }
            | AgentEvent::ToolCallOutput { id, .. }
            | AgentEvent::ToolCallEnd { id, .. } => EventOwner::Tool(id.clone()),
            _ => return,
        };

        if bytes > EVENT_JOURNAL_MAX_RECORD_BYTES {
            self.truncated = true;
            return;
        }
        while self.events.len() >= MAX_ACTIVE_RUN_EVENTS
            || self.bytes + bytes > MAX_ACTIVE_RUN_BYTES
        {
            let expired = self
                .events
                .pop_front()
                .expect("the active run exceeded its buffer");
            self.bytes -= expired.bytes;
            self.truncated = true;
        }
        self.events.push_back(BufferedEvent {
            owner,
            payload: Arc::clone(payload),
            bytes,
        });
        self.bytes += bytes;
    }

    /// What a client that opens the event stream during this run has not
    /// seen: the run's start, the turn in progress and its output that is
    /// not in the saved history yet, in order. These records carry no cursor,
    /// so the client's cursor bookkeeping starts at the live stream.
    pub(super) fn replay(&self) -> Vec<Arc<SharedEvent>> {
        let mut events = Vec::with_capacity(self.events.len() + 2);
        events.extend(
            SharedEvent::new(serde_json::json!({"type": "agent_start"}))
                .ok()
                .map(Arc::new),
        );
        if self.turn.is_some() {
            events.extend(
                SharedEvent::new(serde_json::json!({"type": "turn_start"}))
                    .ok()
                    .map(Arc::new),
            );
        }
        events.extend(self.events.iter().map(|event| Arc::clone(&event.payload)));
        events
    }

    pub(super) fn snapshot(&self) -> SessionActiveRun {
        SessionActiveRun {
            run_id: self.run_id.clone(),
            prompt_id: self.prompt_id.clone(),
            submission_ref: self.submission_ref.clone(),
            turn: self.turn,
            events: self
                .events
                .iter()
                .map(|event| event.payload.value().clone())
                .collect(),
            truncated: self.truncated,
        }
    }

    fn remove(&mut self, owner: &EventOwner) {
        self.events.retain(|event| {
            if &event.owner == owner {
                self.bytes -= event.bytes;
                false
            } else {
                true
            }
        });
    }

    fn clear(&mut self) {
        self.events.clear();
        self.bytes = 0;
        self.truncated = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn observe(run: &mut ActiveRun, event: AgentEvent) {
        let record = Arc::new(SharedEvent::new(serde_json::to_value(&event).unwrap()).unwrap());
        let bytes = record.json().len();
        run.observe(&event, &record, bytes);
    }

    #[test]
    fn clears_assistant_and_tool_output_only_after_their_messages() {
        let mut run = ActiveRun::new("run", Some("prompt"), Some("origin"));
        observe(&mut run, AgentEvent::TurnStart { turn: 1 });
        observe(
            &mut run,
            AgentEvent::TextDelta {
                text: "draft".into(),
            },
        );
        observe(
            &mut run,
            AgentEvent::MessageEnd {
                message: json!({ "role": "assistant" }),
            },
        );
        for id in ["first", "second"] {
            observe(
                &mut run,
                AgentEvent::ToolCallStart {
                    id: id.into(),
                    name: "read".into(),
                    input: json!({ "path": "note" }),
                    arguments_error: None,
                },
            );
        }
        observe(
            &mut run,
            AgentEvent::ToolCallEnd {
                id: "first".into(),
                name: "read".into(),
                content: "note".into(),
                is_error: false,
                details: None,
                duration_ms: Some(1),
            },
        );
        let draft = run.snapshot();
        assert_eq!(draft.turn, Some(1));
        assert_eq!(draft.submission_ref.as_deref(), Some("origin"));
        assert_eq!(draft.events.len(), 3);
        assert_eq!(draft.events[2]["type"], "tool_call_end");

        observe(
            &mut run,
            AgentEvent::MessageEnd {
                message: json!({ "role": "toolResult", "toolCallId": "first" }),
            },
        );
        let events = run.snapshot().events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["id"], "second");
    }

    #[test]
    fn keeps_a_bounded_tail_until_the_turn_ends() {
        let mut run = ActiveRun::new("run", None, None);
        for index in 0..=MAX_ACTIVE_RUN_EVENTS {
            observe(
                &mut run,
                AgentEvent::TextDelta {
                    text: index.to_string(),
                },
            );
        }
        let draft = run.snapshot();
        assert!(draft.truncated);
        assert_eq!(draft.events.len(), MAX_ACTIVE_RUN_EVENTS);
        assert_eq!(draft.events[0]["text"], "1");
        assert_eq!(draft.events.last().unwrap()["text"], "2048");
        assert!(run.bytes <= MAX_ACTIVE_RUN_BYTES);

        observe(&mut run, AgentEvent::TurnStart { turn: 2 });
        let draft = run.snapshot();
        assert_eq!(draft.turn, Some(2));
        assert!(draft.events.is_empty());
        assert!(!draft.truncated);
    }
}
