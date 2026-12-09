use crate::runtime::{AgentEvent, CompactionReason};
use serde_json::{Value, json};
use uuid::Uuid;
use vanora_protocol::{
    SessionActiveCompaction, SessionCompactionOutcome, SessionCompactionReason,
    SessionCompactionSummary,
};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_events_reuse_the_start_id_and_bound_snapshot_errors() {
        let mut events = CompactionEvents::default();
        let reason = CompactionReason::Manual;
        let start = AgentEvent::CompactionStart { reason };
        let mut wire_start = serde_json::to_value(&start).unwrap();
        let Some(CompactionUpdate::Started(activity)) =
            events.observe(&start, &mut wire_start, None, Some("compact-request"))
        else {
            panic!("missing compaction start");
        };
        assert_eq!(wire_start["compactionId"], activity.compaction_id);
        assert_eq!(wire_start["commandId"], "compact-request");

        let error_prefix = "e".repeat(MAX_ERROR_BYTES - 1);
        let full_error = format!("{error_prefix}🙂");
        let failure = AgentEvent::CompactionEnd {
            reason,
            result: None,
            aborted: false,
            will_retry: false,
            error_message: Some(full_error.clone()),
        };
        let mut wire_end = serde_json::to_value(&failure).unwrap();
        let Some(CompactionUpdate::Finished(summary)) =
            events.observe(&failure, &mut wire_end, None, None)
        else {
            panic!("missing compaction outcome");
        };
        assert_eq!(wire_end["compactionId"], wire_start["compactionId"]);
        assert_eq!(wire_end["commandId"], wire_start["commandId"]);
        assert_eq!(wire_end["outcome"], "failed");
        assert_eq!(wire_end["error_message"], full_error);
        assert_eq!(summary.activity.compaction_id, activity.compaction_id);
        assert_eq!(summary.error.as_deref(), Some(error_prefix.as_str()));
        let mut duplicate = serde_json::to_value(&failure).unwrap();
        assert!(
            events
                .observe(&failure, &mut duplicate, None, None)
                .is_none()
        );
        assert!(duplicate.get("compactionId").is_none());
    }
}
