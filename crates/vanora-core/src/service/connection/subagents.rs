//! Bounded snapshots of a session's background subagent runs.

use crate::runtime::{
    BackgroundSubagentSnapshot, BackgroundSubagentStatus, MAX_BACKGROUND_SUBAGENT_TASKS,
    MAX_SUBAGENT_TASKS, SessionId, SubagentStepSnapshot,
};

const SUBAGENT_METADATA_BYTES: usize = 256;
const SUBAGENT_DETAIL_BYTES: usize = 1_024;
/// What an agent wrote is what its detail view shows, so it keeps more.
const SUBAGENT_OUTPUT_BYTES: usize = 4_096;

pub(super) fn bounded_subagent_runs(
    runs: &[BackgroundSubagentSnapshot],
    session_id: SessionId,
) -> Vec<BackgroundSubagentSnapshot> {
    fn prefix(value: &str, limit: usize) -> String {
        value[..value.floor_char_boundary(limit)].to_owned()
    }

    // Every active run must keep its steering ID, even when completed history fills the list.
    // The workspace's persisted task file can contain runs from several sessions.
    let session_id = session_id.to_string();
    let mut ordered = runs
        .iter()
        .filter(|run| run.parent_session_id.as_deref() == Some(session_id.as_str()))
        .collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|run| {
        (
            !matches!(
                run.status,
                BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling
            ),
            std::cmp::Reverse(run.started_at_ms),
            run.task_id.as_str(),
        )
    });
    ordered
        .into_iter()
        .filter(|run| run.task_id.len() <= SUBAGENT_METADATA_BYTES)
        .take(MAX_BACKGROUND_SUBAGENT_TASKS)
        .map(|run| BackgroundSubagentSnapshot {
            task_id: run.task_id.clone(),
            parent_session_id: None,
            kind: run.kind,
            status: run.status,
            steps: run
                .steps
                .iter()
                .take(MAX_SUBAGENT_TASKS)
                .map(|step| SubagentStepSnapshot {
                    id: prefix(&step.id, SUBAGENT_METADATA_BYTES),
                    agent: prefix(&step.agent, SUBAGENT_METADATA_BYTES),
                    prompt: prefix(&step.prompt, SUBAGENT_DETAIL_BYTES),
                    cwd: step
                        .cwd
                        .as_deref()
                        .and_then(std::path::Path::to_str)
                        .filter(|cwd| cwd.len() <= SUBAGENT_METADATA_BYTES)
                        .map(Into::into),
                    owns: step
                        .owns
                        .iter()
                        .take(64)
                        .map(|entry| prefix(entry, SUBAGENT_METADATA_BYTES))
                        .collect(),
                    status: step.status,
                    model: step
                        .model
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    model_source: step
                        .model_source
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    branch: step
                        .branch
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    output: step
                        .output
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
                    error: step
                        .error
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
                    started_at_ms: step.started_at_ms,
                    ended_at_ms: step.ended_at_ms,
                    activity: step
                        .activity
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    log: step
                        .log
                        .iter()
                        .map(|entry| prefix(entry, SUBAGENT_METADATA_BYTES))
                        .collect(),
                    turns: step.turns,
                    tool_calls: step.tool_calls,
                    tokens: step.tokens,
                    cache: step.cache.clone(),
                    cost: step.cost,
                    context_tokens: step.context_tokens,
                    context_window: step.context_window,
                    value: None,
                    last_progress_at_ms: step.last_progress_at_ms,
                    history_revision: step.history_revision,
                    delivery: step.delivery,
                })
                .collect(),
            output: run
                .output
                .as_deref()
                .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
            error: run
                .error
                .as_deref()
                .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
            started_at_ms: run.started_at_ms,
            ended_at_ms: run.ended_at_ms,
            origin: run
                .origin
                .as_deref()
                .map(|origin| prefix(origin, SUBAGENT_METADATA_BYTES)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_subagent_snapshot_preserves_live_steering_ids_and_bounds_details() {
        use crate::runtime::{BackgroundSubagentKind, SubagentStepStatus};

        let session_id = SessionId::new();
        let long = "界".repeat(SUBAGENT_OUTPUT_BYTES);
        let step = SubagentStepSnapshot {
            id: "1".into(),
            agent: "worker".into(),
            prompt: long.clone(),
            cwd: None,
            owns: vec![long.clone()],
            status: SubagentStepStatus::Running,
            model: None,
            model_source: None,
            branch: None,
            output: Some(long.clone()),
            error: None,
            started_at_ms: Some(1),
            ended_at_ms: None,
            activity: Some(long.clone()),
            log: vec![long.clone()],
            turns: 2,
            tool_calls: 3,
            tokens: 400,
            cache: Default::default(),
            cost: 0.0,
            context_tokens: 0,
            context_window: 0,
            value: None,
            last_progress_at_ms: None,
            history_revision: 9,
            delivery: None,
        };
        let mut runs = (0..MAX_BACKGROUND_SUBAGENT_TASKS)
            .map(|index| BackgroundSubagentSnapshot {
                task_id: format!("finished-{index}"),
                parent_session_id: Some(session_id.to_string()),
                kind: BackgroundSubagentKind::Single,
                status: BackgroundSubagentStatus::Completed,
                steps: Vec::new(),
                output: None,
                error: None,
                started_at_ms: 2,
                ended_at_ms: Some(3),
                origin: None,
            })
            .collect::<Vec<_>>();
        runs.push(BackgroundSubagentSnapshot {
            task_id: "subagent-host-00000001".into(),
            parent_session_id: Some(session_id.to_string()),
            kind: BackgroundSubagentKind::Parallel,
            status: BackgroundSubagentStatus::Running,
            steps: vec![step; MAX_SUBAGENT_TASKS + 1],
            output: Some(long.clone()),
            error: None,
            started_at_ms: 1,
            ended_at_ms: None,
            origin: Some(long),
        });

        let bounded = bounded_subagent_runs(&runs, session_id);
        assert_eq!(bounded.len(), MAX_BACKGROUND_SUBAGENT_TASKS);
        let current = &bounded[0];
        assert_eq!(current.task_id, "subagent-host-00000001");
        assert_eq!(current.steps.len(), MAX_SUBAGENT_TASKS);
        assert_eq!(current.steps[0].prompt.len(), SUBAGENT_DETAIL_BYTES - 1);
        // What the agents wrote keeps more, for the detail view.
        assert_eq!(
            current.output.as_deref().map(str::len),
            Some(SUBAGENT_OUTPUT_BYTES - 1)
        );
        assert_eq!(
            current.steps[0].output.as_deref(),
            current.output.as_deref()
        );
        // Progress fields are bounded like the other metadata.
        assert_eq!(
            current.steps[0].activity.as_deref().map(str::len),
            Some(SUBAGENT_METADATA_BYTES - 1)
        );
        assert_eq!(current.steps[0].log[0].len(), SUBAGENT_METADATA_BYTES - 1);
        assert_eq!(current.steps[0].owns[0].len(), SUBAGENT_METADATA_BYTES - 1);
        assert_eq!(
            (
                current.steps[0].turns,
                current.steps[0].tool_calls,
                current.steps[0].tokens,
                current.steps[0].history_revision
            ),
            (2, 3, 400, 9)
        );
        assert_eq!(
            current.origin.as_deref().map(str::len),
            Some(SUBAGENT_METADATA_BYTES - 1)
        );
    }
}
