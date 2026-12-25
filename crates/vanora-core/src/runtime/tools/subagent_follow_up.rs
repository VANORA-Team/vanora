//! What a session tells the parent about its subagents without being asked:
//! changes nobody has settled, before the parent stops or after it may have
//! lost sight of them, and background agents that seem to be stuck. A parent
//! that stops also hears about the steps its checklist still has open.

use super::*;
use crate::runtime::{
    agent::WorkState,
    subagent_runtime::{SubagentStepStatus, now_ms},
    subagent_workspace::delivery::{self, OpenDeliveries, SETTLE_GUIDANCE},
    workflow::{self, WorkflowRegistry},
};

/// Asks for a complete answer where only the last reply of a run is its result.
const FINAL_REPLY_GUIDANCE: &str =
    "The reply that ends this run is its result, so make it complete.";

/// Read the open deliveries of the session with `query`, and show their states
/// to its frontends. Returns one line for each that the parent has to know.
async fn open_deliveries(
    config: &SubagentConfig,
    manager: &BackgroundSubagentManager,
    query: impl FnOnce(&Path, &str) -> OpenDeliveries + Send + 'static,
) -> Vec<String> {
    let (Some(managed_root), Some(session)) = (
        config.worktree_directory(),
        config
            .request_options
            .session_id
            .clone()
            .filter(|session| !session.is_empty()),
    ) else {
        return Vec::new();
    };
    let open = match tokio::task::spawn_blocking(move || query(&managed_root, &session)).await {
        Ok(open) => open,
        Err(error) => {
            log::warn!("vanora: could not check the changes of subagents: {error}");
            return Vec::new();
        }
    };
    for (reference, state) in open.states {
        manager.set_delivery(&reference, state);
    }
    open.lines
}

/// The changes the parent has to know about after its conversation was
/// compacted, or when its session `reopened`.
pub(crate) async fn list_open_changes(
    config: &SubagentConfig,
    manager: &BackgroundSubagentManager,
    reopened: bool,
) -> Option<String> {
    let lines = open_deliveries(config, manager, move |managed_root, session| {
        delivery::list_open(managed_root, session, reopened)
    })
    .await;
    (!lines.is_empty()).then(|| {
        format!(
            "Subagent changes that are not integrated:\n{}\n{SETTLE_GUIDANCE}",
            lines.join("\n")
        )
    })
}

/// Results of background agents that this session was promised and that ended
/// while it was closed.
pub(super) async fn list_missed_results(
    manager: &BackgroundSubagentManager,
    session: &str,
) -> Option<String> {
    let store = manager.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || store.reconcile_store()).await {
        log::warn!("vanora: could not check for interrupted subagents: {error}");
    }
    let results = manager
        .unreported_runs(session)
        .iter()
        .map(|run| limit_output(format_background_snapshot(run, true)))
        .collect::<Vec<_>>();
    (!results.is_empty()).then(|| {
        format!(
            "Subagents that ended while this session was closed:\n\n{}",
            results.join("\n\n")
        )
    })
}

/// The parts of the session that a follow-up reads.
pub(crate) struct FollowUpContext<'a> {
    pub(crate) config: &'a SubagentConfig,
    pub(crate) manager: &'a BackgroundSubagentManager,
    pub(crate) workflows: &'a WorkflowRegistry,
    pub(crate) executor: &'a dyn crate::runtime::ToolCommandExecutor,
    pub(crate) session_allowed_tools: &'a mut HashSet<String>,
    /// Whether the parent may change files. Otherwise it cannot integrate
    /// anything, and is not asked to.
    pub(crate) can_integrate: bool,
    pub(crate) todos: &'a TodoState,
    pub(crate) goal: &'a GoalState,
    pub(crate) messages: &'a [crate::runtime::model::Message],
    pub(crate) cancellation: &'a CancellationToken,
}

/// What one run of the parent was told before it stopped.
#[derive(Default)]
pub(crate) struct FollowUp {
    wait_until: Option<tokio::time::Instant>,
    reported: HashSet<String>,
    told_overdue: bool,
}

impl FollowUp {
    /// The input for one more turn, or `None` if the parent can stop.
    ///
    /// A session that gets the results of background work in later turns is
    /// only reminded of changes and open steps, once nothing runs that would
    /// start such a turn. A session without later turns waits for the results
    /// here.
    pub(crate) async fn next(
        &mut self,
        context: FollowUpContext<'_>,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Option<String> {
        let FollowUpContext {
            config,
            manager,
            workflows,
            executor,
            session_allowed_tools,
            can_integrate,
            todos,
            goal,
            messages,
            cancellation,
        } = context;
        let active_workflows = || {
            workflow::workflow_runs(workflows)
                .into_iter()
                .filter(|run| run.is_active())
                .map(|run| run.id)
                .collect::<Vec<_>>()
        };
        let mut sections = Vec::new();
        let waits = manager.completion_wait();
        if let Some(limit) = waits {
            let awaited = active_workflows();
            let deadline = *self
                .wait_until
                .get_or_insert_with(|| tokio::time::Instant::now() + limit);
            let finished = async {
                for run_id in &awaited {
                    workflows.wait_for_run(run_id).await;
                }
                manager
                    .wait_until_idle(
                        deadline.saturating_duration_since(tokio::time::Instant::now()),
                    )
                    .await;
            };
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return None,
                () = finished => {}
                () = tokio::time::sleep_until(deadline) => {}
            }
            for run_id in &awaited {
                sections.extend(workflow::collect_completion(
                    workflows,
                    run_id,
                    session_allowed_tools,
                    &mut *emit_event,
                ));
            }
            if let Some(session) = config.request_options.session_id.as_deref() {
                for run in manager.unreported_runs(session) {
                    if self.reported.insert(run.task_id.clone()) {
                        sections.push(limit_output(format_background_snapshot(&run, true)));
                    }
                }
            }
            let session = config.request_options.session_id.as_deref();
            let overdue = manager
                .runs()
                .into_iter()
                .filter(|run| {
                    !run.status.is_terminal() && run.parent_session_id.as_deref() == session
                })
                .map(|run| run.task_id)
                .chain(active_workflows())
                .collect::<Vec<_>>();
            if !overdue.is_empty() && !std::mem::replace(&mut self.told_overdue, true) {
                sections.push(format!(
                    "Still running after {} minutes: {}. They are stopped when this run ends. Their work is saved, and a later run of this session can resume it.",
                    limit.as_secs() / 60,
                    overdue.join(", ")
                ));
            }
        } else if manager.active_count() > 0
            || !active_workflows().is_empty()
            || !crate::runtime::agent::watched_running_processes(executor).is_empty()
        {
            return None;
        }

        let session = config.request_options.session_id.as_deref();
        if session.is_some_and(|session| manager.has_open_deliveries(session)) {
            let lines = if can_integrate && config.lifecycle.prompt_integration {
                let active = active_workflows();
                open_deliveries(config, manager, move |managed_root, session| {
                    delivery::take_reminders(managed_root, session, &active)
                })
                .await
            } else {
                Vec::new()
            };
            if lines.is_empty() {
                // The parent may have integrated older ones by hand. Comparing
                // the files takes a moment, which this run need not wait for.
                let (config, manager) = (config.clone(), manager.clone());
                tokio::spawn(async move {
                    open_deliveries(&config, &manager, delivery::settle_integrated).await
                });
            } else {
                sections.push(format!(
                    "Subagent changes that are not integrated:\n{}\n{SETTLE_GUIDANCE}\nSettle them now, unless the user has to decide. They stay available otherwise, and this reminder is not repeated.",
                    lines.join("\n")
                ));
            }
        }
        sections.extend(
            WorkState::read(
                todos,
                goal,
                Some(manager),
                workflows,
                Some(executor),
                session.unwrap_or_default(),
                false,
            )
            .stop_reminder(messages),
        );
        if sections.is_empty() {
            return None;
        }
        if waits.is_some() {
            sections.push(FINAL_REPLY_GUIDANCE.to_owned());
        }
        Some(sections.join("\n\n"))
    }
}

/// Wait until an agent of `task_id` has made no progress for `limit`, and
/// describe it. Returns `None` if the run ends before that. Waiting for the
/// user's approval is not being stuck.
pub(super) async fn stall_notice(
    mut runs: tokio::sync::watch::Receiver<Vec<BackgroundSubagentSnapshot>>,
    task_id: String,
    limit: Duration,
) -> Option<String> {
    let (dispatch, child) = subagent_target(&task_id).ok()?;
    let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    loop {
        let next_check = {
            let snapshots = runs.borrow_and_update();
            let run = snapshots.iter().find(|run| run.task_id == dispatch)?;
            let ended = match child {
                Some(index) => run.steps.get(index)?.status.is_terminal(),
                None => run.status.is_terminal(),
            };
            if ended {
                return None;
            }
            let now = now_ms();
            let mut next_check = None;
            for (index, step) in run.steps.iter().enumerate() {
                let activity = step.activity.as_deref().unwrap_or("no activity");
                if child.is_some_and(|child| child != index)
                    || step.status != SubagentStepStatus::Running
                    || activity.starts_with("waiting for approval")
                {
                    continue;
                }
                let Some(progress) = step.last_progress_at_ms else {
                    continue;
                };
                let due = progress.saturating_add(limit_ms);
                if due <= now {
                    let reference = if run.kind == BackgroundSubagentKind::Single {
                        run.task_id.clone()
                    } else {
                        run.subagent_ref(index)
                    };
                    return Some(format!(
                        "Subagent {reference} ({}) has made no progress for {} minutes. Its last activity: {activity}. It still runs, and nothing was stopped. task_get shows its state, send_message can redirect it, and task_stop ends it.",
                        step.agent,
                        now.saturating_sub(progress) / 60_000
                    ));
                }
                next_check = Some(next_check.map_or(due - now, |next: u64| next.min(due - now)));
            }
            next_check
        };
        let wait = async {
            match next_check {
                Some(wait) => tokio::time::sleep(Duration::from_millis(wait)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = runs.changed() => changed.ok()?,
            () = wait => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_is_reported_as_stuck_unless_it_waits_for_the_user() {
        let manager = BackgroundSubagentManager::new();
        let invocation = parse_subagent_invocation(
            &json!({"agent": "worker", "isolation": "direct", "task": "work"}),
        )
        .unwrap()
        .invocation;
        let start = BackgroundSubagentStart::from_invocation(&invocation, None);
        let registration = manager.begin_run(start, true).unwrap();
        let task_id = registration.run.task_id().to_owned();
        let step = registration.run.step(0);
        step.started();

        // Any time at all without progress is too long here.
        let approval = step.awaiting_approval("bash");
        let notice = stall_notice(manager.subscribe(), task_id.clone(), Duration::ZERO);
        tokio::pin!(notice);
        assert!(futures_util::poll!(&mut notice).is_pending());
        drop(approval);
        let notice = notice.await.expect("the agent has made no progress");
        assert!(
            notice.contains(&task_id) && notice.contains("no progress"),
            "{notice}"
        );

        registration
            .run
            .settle(BackgroundSubagentStatus::Completed, None, None);
        assert_eq!(
            stall_notice(manager.subscribe(), task_id, Duration::ZERO).await,
            None
        );
    }
}
