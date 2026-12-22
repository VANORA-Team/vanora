use crate::protocol::{
    SessionActiveCompaction, SessionCompactionOutcome, SessionCompactionReason,
    SessionCompactionSummary,
};
use crate::runtime::{AgentEvent, CompactionReason};
use serde_json::{Value, json};
use uuid::Uuid;

use super::active_bash::bounded_prefix;

const MAX_COMMAND_ID_BYTES: usize = 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

/// Pairs compaction events emitted by one worker operation.
#[derive(Default)]
pub(super) struct CompactionEvents {
    active: Option<SessionActiveCompaction>,
}

pub(super) enum CompactionUpdate {
    Started(SessionActiveCompaction),
    Finished(SessionCompactionSummary),
}

impl CompactionEvents {
    pub(super) fn observe(
        &mut self,
        event: &AgentEvent,
        payload: &mut Value,
        run_id: Option<&str>,
        command_id: Option<&str>,
    ) -> Option<CompactionUpdate> {
        let payload = payload.as_object_mut()?;
        let update = match event {
            AgentEvent::CompactionStart { reason } => {
                let activity = SessionActiveCompaction {
                    compaction_id: Uuid::new_v4().to_string(),
                    reason: match reason {
                        CompactionReason::Manual => SessionCompactionReason::Manual,
                        CompactionReason::Threshold => SessionCompactionReason::Threshold,
                        CompactionReason::Overflow => SessionCompactionReason::Overflow,
                    },
                    run_id: run_id.map(str::to_owned),
                    command_id: command_id
                        .filter(|id| {
                            *reason == CompactionReason::Manual && id.len() <= MAX_COMMAND_ID_BYTES
                        })
                        .map(str::to_owned),
                };
                self.active = Some(activity.clone());
                CompactionUpdate::Started(activity)
            }
            AgentEvent::CompactionEnd {
                result,
                aborted,
                will_retry,
                error_message,
                ..
            } => {
                let activity = self.active.take()?;
                let outcome = match (*aborted, error_message.is_some(), result.is_some()) {
                    (true, _, _) => SessionCompactionOutcome::Aborted,
                    (false, true, _) => SessionCompactionOutcome::Failed,
                    (false, false, true) => SessionCompactionOutcome::Completed,
                    (false, false, false) => SessionCompactionOutcome::Skipped,
                };
                payload.insert("outcome".into(), json!(outcome));
                CompactionUpdate::Finished(SessionCompactionSummary {
                    activity,
                    outcome,
                    will_retry: *will_retry,
                    error: error_message
                        .as_deref()
                        .map(|error| bounded_prefix(error, MAX_ERROR_BYTES).to_owned()),
                })
            }
            _ => return None,
        };
        let activity = match &update {
            CompactionUpdate::Started(activity) => activity,
            CompactionUpdate::Finished(summary) => &summary.activity,
        };
        payload.insert("compactionId".into(), json!(activity.compaction_id));
        if let Some(command_id) = &activity.command_id {
            payload.insert("commandId".into(), json!(command_id));
        }
        Some(update)
    }
}
