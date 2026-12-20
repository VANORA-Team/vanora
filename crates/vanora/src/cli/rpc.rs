//! Pi-style stdio JSONL frontend of a headless run.
//!
//! The run's conversation executes in its Core; [`bridge`] relays the client
//! on standard input and output to it. This module keeps the parts of the
//! stdio dialect the frontend writes itself.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::protocol::{RpcOutputRecord, RpcThinkingLevel};
use crate::runtime::{AgentEvent, AgentQueueHandle, AgentSession};
use anyhow::Result;
use serde_json::json;

use crate::cli::json_events::PiJsonEventMapper;

mod bridge;
mod browser;
mod session_switch;
mod stdio;

pub(crate) use bridge::{ConversationControls, run as run_bridge};
pub(crate) use session_switch::SessionSwitchContext;
use stdio::{Output, write_record};

/// Writes `queue_update` when the texts waiting in a conversation's queue
/// change.
struct QueueUpdateEmitter {
    queue: AgentQueueHandle,
    last_contents: Arc<Mutex<(Vec<String>, Vec<String>)>>,
}

impl QueueUpdateEmitter {
    fn new(queue: AgentQueueHandle) -> Self {
        let snapshot = queue.snapshot();
        Self {
            queue,
            last_contents: Arc::new(Mutex::new((snapshot.steering, snapshot.follow_up))),
        }
    }

    fn emit_if_changed(&self, output: &Output, force: bool) -> Result<()> {
        let snapshot = self.queue.snapshot();
        let event = {
            let mut last_contents = lock(&self.last_contents);
            if !force
                && last_contents.0 == snapshot.steering
                && last_contents.1 == snapshot.follow_up
            {
                None
            } else {
                *last_contents = (snapshot.steering.clone(), snapshot.follow_up.clone());
                Some(json!({
                    "type": "queue_update",
                    "steering": snapshot.steering,
                    "followUp": snapshot.follow_up,
                }))
            }
        };
        if let Some(event) = event {
            write_record(output, &RpcOutputRecord::Event(event))?;
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn effective_thinking_level(agent: &AgentSession) -> RpcThinkingLevel {
    crate::runtime::session_rpc::pi_thinking_level(
        agent.thinking_selection(),
        agent.model_info().ok().as_ref(),
    )
}

fn thinking_level_changed_event(level: RpcThinkingLevel) -> serde_json::Value {
    json!({"type": "thinking_level_changed", "level": level})
}

fn write_session_info_changed(output: &Output, name: Option<String>) -> Result<()> {
    let mut mapper = PiJsonEventMapper::with_vanora_extensions();
    for event in mapper.map(AgentEvent::SessionInfoChanged { name })? {
        write_record(output, &RpcOutputRecord::Event(event))?;
    }
    Ok(())
}

/// Pi's SessionEntry timestamp representation. Values outside the JavaScript
/// Date range stay in the original Vanora shape.
pub(super) fn pi_iso_timestamp(timestamp_ms: u64) -> Option<String> {
    crate::runtime::pi_iso_timestamp(timestamp_ms)
}
