//! Goal updates that run while the foreground turn owns the session.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{AgentEvent, AgentSession, GoalState, TodoState};

/// Result returned after a frontend (not model) goal mutation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalActionResult {
    /// User-facing message produced by the goal state machine.
    pub message: String,
    /// Complete goal state after the mutation.
    pub goal: GoalState,
    /// Full editable text returned by an explicit objective read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective_text: Option<String>,
}

impl GoalActionResult {
    /// An editor read only returns the text. Later progress updates can grow the
    /// goal snapshot without reducing the size of the objective the editor can open.
    pub fn into_rpc_data(self) -> Value {
        match self.objective_text {
            Some(text) => serde_json::json!({ "objectiveText": text }),
            None => serde_json::json!(self),
        }
    }
}

/// Goal actions that can start automatic work when their resulting goal is active.
pub fn goal_action_starts_run(input: &Value) -> bool {
    matches!(
        input.get("action").and_then(Value::as_str),
        Some("set" | "replace" | "edit" | "resume")
    )
}

impl GoalState {
    pub(super) fn apply_session_action(
        &mut self,
        input: &Value,
        files: Option<&crate::runtime::goal_files::GoalFiles>,
        plan_active: bool,
        persist: &mut dyn FnMut(&GoalState) -> Result<()>,
    ) -> Result<GoalActionResult> {
        if plan_active && input["action"] == "resume" {
            anyhow::bail!("Exit plan mode with /plan off before resuming the goal.");
        }
        let mut result = self.apply_user_action(input, files, persist)?;
        if plan_active && goal_action_starts_run(input) && self.active().is_some() {
            result.message.push_str(" Automatic work waits for plan mode to end. Run /plan off and /goal resume to continue.");
        }
        Ok(result)
    }
}

type GoalReply = Box<dyn FnOnce(Result<GoalActionResult>) -> Result<()> + Send>;

/// Goal commands serviced by the foreground run while it waits for model or tool work.
#[derive(Default)]
pub struct SessionGoalControl {
    files: Option<crate::runtime::goal_files::GoalFiles>,
    plan_active: bool,
    pending: Mutex<std::collections::VecDeque<(Value, GoalReply)>>,
    ready: tokio::sync::Notify,
    revision: std::sync::atomic::AtomicU64,
    stopped_automatic: AtomicBool,
    request: Mutex<Option<(u64, Option<u64>)>>,
    objective_update: Mutex<Option<(u64, String)>>,
}

impl SessionGoalControl {
    /// Reply after the session has applied the action, or when the run ends early.
    pub fn submit(
        &self,
        input: Value,
        reply: impl FnOnce(Result<GoalActionResult>) -> Result<()> + Send + 'static,
    ) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((input, Box::new(reply)));
        self.ready.notify_one();
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub(crate) fn begin_request(&self, goal: &GoalState) {
        *self
            .request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((self.revision(), goal.active().map(|goal| goal.id)));
    }

    pub(crate) fn current_request(&self) -> bool {
        self.request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none_or(|(revision, _)| revision == self.revision())
    }

    pub(crate) fn request_goal_id(&self) -> Option<Option<u64>> {
        self.request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|(_, id)| id)
    }

    pub(crate) fn stopped_automatic(&self, goal: &GoalState) -> bool {
        self.stopped_automatic.load(Ordering::Relaxed) && goal.active().is_none()
    }

    pub(crate) fn take_objective_update(&self, goal: &GoalState) -> Option<String> {
        let (id, title) = self
            .objective_update
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        let current = goal
            .active()
            .filter(|current| current.id == id && current.title == title)?;
        Some(format!(
            "The user updated the current goal objective. Use the revised objective for the remaining work.\n{}",
            crate::runtime::goal::goal_context(current)
        ))
    }

    pub(crate) async fn while_running<T>(
        control: Option<&Self>,
        mut work: futures_util::future::BoxFuture<'_, T>,
        mut handle: impl FnMut(&Self) -> Result<()>,
    ) -> Result<T> {
        let Some(control) = control else {
            return Ok(work.await);
        };
        loop {
            tokio::select! {
                biased;
                () = control.ready.notified() => handle(control)?,
                output = &mut work => return Ok(output),
            }
        }
    }

    pub(crate) fn apply_pending(
        &self,
        goal: &mut GoalState,
        todos: &TodoState,
        persist: &mut dyn FnMut(&GoalState) -> Result<()>,
        sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
        pending_retry: Option<(u64, &tokio::sync::Notify)>,
    ) -> Result<()> {
        loop {
            let next = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            let Some((input, reply)) = next else {
                return Ok(());
            };
            let previous = goal.current().cloned();
            let mut result =
                goal.apply_session_action(&input, self.files.as_ref(), self.plan_active, persist);
            // An active goal can be waiting for a retry. Resume wakes that request
            // even when there is no goal state change to persist.
            if let Some((id, wake)) = pending_retry
                && input["action"] == "resume"
                && let Ok(updated) = &mut result
                && updated.goal.active().is_some_and(|active| active.id == id)
            {
                updated.message = format!("Retrying goal #{id} now.");
                wake.notify_one();
            }
            let current = goal.current();
            if result.is_ok() && previous.as_ref() != current {
                self.revision.fetch_add(1, Ordering::Relaxed);
                self.stopped_automatic
                    .store(goal.active().is_none(), Ordering::Relaxed);
                if let (Some(previous), Some(current)) = (previous, goal.active())
                    && previous.id == current.id
                    && previous.title != current.title
                {
                    *self
                        .objective_update
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((current.id, current.title.clone()));
                }
            }
            let published = match &result {
                Ok(updated) if updated.objective_text.is_none() => {
                    sink(AgentEvent::GoalTodoStateChanged {
                        goal: updated.goal.clone(),
                        todos: todos.clone(),
                    })
                }
                _ => Ok(()),
            };
            reply(result)?;
            published?;
        }
    }
}

impl Drop for SessionGoalControl {
    fn drop(&mut self) {
        // A cancelled or failed run may exit before its next model boundary.
        for (_, reply) in self
            .pending
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            let _ = reply(Err(anyhow::anyhow!(
                "turn ended before the goal command was applied"
            )));
        }
    }
}

impl AgentSession {
    /// Accept goal commands for the lifetime of this foreground run.
    pub fn begin_live_goals(&mut self) -> Arc<SessionGoalControl> {
        let control = Arc::new(SessionGoalControl {
            plan_active: self.permission.plan.is_active(),
            files: self
                .tool_workspace
                .local_root()
                .map(crate::runtime::goal_files::GoalFiles::new),
            pending: Default::default(),
            ready: Default::default(),
            revision: Default::default(),
            objective_update: Default::default(),
            stopped_automatic: Default::default(),
            request: Default::default(),
        });
        self.live_goals = Arc::downgrade(&control);
        control
    }
}
