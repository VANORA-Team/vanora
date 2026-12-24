//! What the model is told about the work in progress without asking: the open
//! steps of its checklist, and the subagents and workflows that run for it.
//!
//! The model otherwise knows these only from the results of its own calls. A
//! compaction removes those results, and background work ends long after them,
//! so a plan was easily forgotten once its first part was done.

use std::fmt::Write as _;

use super::{Message, compaction::is_checkpoint_message, unix_timestamp_ms};
use crate::protocol::BackgroundProcessSnapshot;
use crate::runtime::{
    BackgroundSubagentManager, BackgroundSubagentSnapshot, GoalState, TodoState, TodoStatus,
    ToolCommandExecutor,
    subagent_runtime::MAX_ACTIVE_SUBAGENT_THREADS,
    workflow::{self, WorkflowRegistry, WorkflowRunSnapshot},
};

/// What every text of this module contains, which is how a later one finds it.
const HEADER: &str = "Work in progress in this session:";

/// Model turns with tool calls after which an untouched checklist is shown again.
const STALE_TURNS: usize = 12;

/// Most checklist steps and most runs one text lists.
const MAX_LISTED: usize = 20;

/// Most characters of a step, a task or a title that a text repeats.
const MAX_LABEL_CHARS: usize = 160;

const UPDATE_GUIDANCE: &str = "Keep the checklist current with the todo tool (tool_search finds it with select:todo): \
     mark steps as they start and finish, add the ones you discover, and drop the ones no longer needed.";

const NEXT_GUIDANCE: &str = "Then start every step whose inputs are ready.";

const PARALLEL_GUIDANCE: &str = " Steps that do not depend on each other can run at the same time, as one agent tasks batch or \
     another workflow, while you continue with something else.";

const STOP_GUIDANCE: &str = "The turn ended with these steps open. Continue with them now, or update the checklist if they are done \
     or no longer needed. If you are waiting for the user's answer or approval, do not go ahead without it: \
     end the turn again.";

/// The state of a session's work at one moment.
pub(crate) struct WorkState {
    /// The checklist and the runs, or `None` while nothing is open or running.
    body: Option<String>,
    /// Whether the checklist has steps that are neither done nor blocked.
    open_steps: bool,
    /// Whether any step was started, unlike in a plan that waits for approval.
    started: bool,
    /// The user paused the session's goal, or it waits for them. Nothing may
    /// push the work on until they act.
    on_hold: bool,
    delegates: bool,
}

/// Running background shell sessions whose exit will be delivered to this session.
pub(crate) fn watched_running_processes(
    executor: &dyn ToolCommandExecutor,
) -> Vec<BackgroundProcessSnapshot> {
    executor
        .background_processes()
        .into_iter()
        .filter(|process| {
            process.is_running() && executor.has_completion_watcher(&process.session_id)
        })
        .collect()
}

impl WorkState {
    /// Read the state of `session`. `delegates` tells whether it can start
    /// agents or workflows.
    pub(crate) fn read(
        todos: &TodoState,
        goal: &GoalState,
        manager: Option<&BackgroundSubagentManager>,
        workflows: &WorkflowRegistry,
        executor: Option<&dyn ToolCommandExecutor>,
        session: &str,
        delegates: bool,
    ) -> Self {
        let runs = manager
            .map(BackgroundSubagentManager::runs)
            .unwrap_or_default()
            .into_iter()
            .filter(|run| {
                !run.status.is_terminal()
                    && run.parent_session_id.as_deref() == Some(session)
                    // The workflow that started a run is listed for it.
                    && run.origin.is_none()
            })
            .collect::<Vec<_>>();
        let workflows = workflow::workflow_runs(workflows)
            .into_iter()
            .filter(WorkflowRunSnapshot::is_active)
            .collect::<Vec<_>>();
        let processes = executor.map(watched_running_processes).unwrap_or_default();
        Self::new(todos, goal, &runs, &workflows, &processes, delegates)
    }

    fn new(
        todos: &TodoState,
        goal: &GoalState,
        runs: &[BackgroundSubagentSnapshot],
        workflows: &[WorkflowRunSnapshot],
        processes: &[BackgroundProcessSnapshot],
        delegates: bool,
    ) -> Self {
        let items = todos.items();
        let open = items
            .iter()
            .filter(|item| item.status != TodoStatus::Completed)
            .collect::<Vec<_>>();
        let open_steps = open.iter().any(|item| item.status != TodoStatus::Blocked);
        let mut body = String::new();
        if open_steps {
            let done = items.len() - open.len();
            let _ = write!(body, "\nChecklist, {done} of {} steps done:", items.len());
            for item in open.iter().take(MAX_LISTED) {
                let status = match item.status {
                    TodoStatus::InProgress => "in progress",
                    TodoStatus::Blocked => "blocked",
                    TodoStatus::Pending | TodoStatus::Completed => "pending",
                };
                let _ = write!(body, "\n- [{status}] {}", label(&item.title));
            }
            if open.len() > MAX_LISTED {
                let _ = write!(body, "\n- and {} more", open.len() - MAX_LISTED);
            }
        }
        let processes = processes
            .iter()
            .filter(|process| process.is_running())
            .collect::<Vec<_>>();
        if !runs.is_empty() || !workflows.is_empty() || !processes.is_empty() {
            body.push_str("\nRunning in the background, with results delivered on completion:");
            for run in runs.iter().take(MAX_LISTED) {
                let finished = run
                    .steps
                    .iter()
                    .filter(|step| step.status.is_terminal())
                    .count();
                let _ = write!(body, "\n- agent run {}", run.task_id);
                if run.steps.len() > 1 {
                    let _ = write!(body, ", {finished} of {} agents done", run.steps.len());
                }
                if let Some(step) = run.steps.iter().find(|step| !step.status.is_terminal()) {
                    let _ = write!(body, " ({}: {})", step.agent, label(&step.prompt));
                }
            }
            for run in workflows.iter().take(MAX_LISTED) {
                let _ = write!(body, "\n- workflow {}", run.id);
                if let Some(title) = &run.title {
                    let _ = write!(body, " ({})", label(title));
                }
                if run.queued {
                    body.push_str(", queued");
                }
            }
            for process in processes.iter().take(MAX_LISTED) {
                let _ = write!(
                    body,
                    "\n- shell session {} ({})",
                    process.session_id,
                    label(&process.command)
                );
            }
            if !runs.is_empty() || !workflows.is_empty() {
                let _ = write!(
                    body,
                    "\nUp to {MAX_ACTIVE_SUBAGENT_THREADS} agents can run at once."
                );
            }
        }
        Self {
            body: (!body.is_empty()).then_some(body),
            open_steps,
            started: items
                .iter()
                .any(|item| matches!(item.status, TodoStatus::InProgress | TodoStatus::Completed)),
            on_hold: goal
                .current()
                .is_some_and(|goal| goal.status.waits_for_user()),
            delegates,
        }
    }

    /// The notice the next request needs, if any: after a compaction, when
    /// background work `ended`, and when the checklist was left alone for long.
    pub(crate) fn notice(&self, messages: &[Message], ended: bool) -> Option<Message> {
        let body = self.body.as_deref()?;
        let due = match last_seen(messages) {
            Seen::Told(text) => ended && !text.contains(body),
            Seen::Compacted => true,
            Seen::Turns(turns) => {
                ended || (self.open_steps && !self.on_hold && turns >= STALE_TURNS)
            }
        };
        due.then(|| {
            let mut text = format!("{HEADER}{body}");
            if self.open_steps && !self.on_hold {
                let parallel = if self.delegates {
                    PARALLEL_GUIDANCE
                } else {
                    ""
                };
                let _ = write!(text, "\n{UPDATE_GUIDANCE} {NEXT_GUIDANCE}{parallel}");
            }
            Message::Notification {
                text,
                timestamp: unix_timestamp_ms(),
                display: false,
            }
        })
    }

    /// The reminder for a model that is about to stop with steps open. It is
    /// given once for a state of the checklist.
    pub(crate) fn stop_reminder(&self, messages: &[Message]) -> Option<String> {
        if !self.open_steps || !self.started || self.on_hold {
            return None;
        }
        let body = self.body.as_deref()?;
        let reminded = messages.iter().rev().any(|message| {
            matches!(message, Message::Notification { text, .. }
                if text.contains(STOP_GUIDANCE) && text.contains(body))
        });
        (!reminded).then(|| format!("{HEADER}{body}\n{STOP_GUIDANCE}"))
    }
}

/// When the model last had the state of its work in front of it.
enum Seen<'a> {
    /// A text of this module is the latest account, and no compaction came after it.
    Told(&'a str),
    /// A compaction summarized everything the model knew.
    Compacted,
    /// The checklist was written this many model turns ago, or never.
    Turns(usize),
}

fn last_seen(messages: &[Message]) -> Seen<'_> {
    let mut turns = 0;
    for message in messages.iter().rev() {
        if is_checkpoint_message(message) {
            return Seen::Compacted;
        }
        match message {
            // A text that is old by now counts like an old checklist call.
            Message::Notification { text, .. } if text.contains(HEADER) => {
                return if turns >= STALE_TURNS {
                    Seen::Turns(turns)
                } else {
                    Seen::Told(text)
                };
            }
            Message::ToolResult {
                is_error: false,
                replay: Some(result),
                ..
            } if result.tool_name == "todo" => return Seen::Turns(turns),
            Message::Assistant { tool_calls, .. } if !tool_calls.is_empty() => turns += 1,
            _ => {}
        }
    }
    Seen::Turns(turns)
}

/// `text` on one line, cut to a readable length.
fn label(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_LABEL_CHARS {
        return line;
    }
    let mut cut = line.chars().take(MAX_LABEL_CHARS).collect::<String>();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::model::ToolCall;

    fn checklist(steps: &[(&str, &str)]) -> TodoState {
        let mut todos = TodoState::default();
        let steps = steps
            .iter()
            .map(|(title, status)| json!({"title": title, "status": status}))
            .collect::<Vec<_>>();
        todos.execute(&json!({ "todos": steps })).unwrap();
        todos
    }

    fn state(todos: &TodoState, workflows: &[WorkflowRunSnapshot]) -> WorkState {
        WorkState::new(todos, &GoalState::default(), &[], workflows, &[], true)
    }

    fn turn() -> Message {
        Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "read".to_owned(),
                name: "read".to_owned(),
                input: json!({}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: None,
            response_id: None,
            replay: None,
        }
    }

    fn text(message: &Message) -> &str {
        match message {
            Message::Notification { text, .. } => text,
            _ => panic!("the state is a notification"),
        }
    }

    #[test]
    fn the_model_hears_about_open_work_when_its_picture_is_out_of_date() {
        let todos = checklist(&[
            ("Map the modules", "completed"),
            ("Fix the parser", "in_progress"),
            ("Fix the printer", "pending"),
        ]);
        let work = state(&todos, &[]);

        // Nothing is repeated while the checklist is fresh.
        let mut messages = vec![turn()];
        assert!(work.notice(&messages, false).is_none());

        // The end of background work is when the next step has to be chosen.
        let notice = work.notice(&messages, true).expect("work ended");
        assert!(text(&notice).contains("1 of 3 steps done"), "{notice:?}");
        assert!(text(&notice).contains("[in progress] Fix the parser"));
        assert!(text(&notice).contains("[pending] Fix the printer"));
        assert!(!text(&notice).contains("Map the modules"));

        // The same state is not told twice in a row, and a changed one is.
        messages.push(notice);
        assert!(work.notice(&messages, true).is_none());
        let moved = checklist(&[
            ("Map the modules", "completed"),
            ("Fix the parser", "completed"),
            ("Fix the printer", "pending"),
        ]);
        assert!(state(&moved, &[]).notice(&messages, true).is_some());

        // A checklist nobody touched for many turns comes back.
        messages.extend(std::iter::repeat_with(turn).take(STALE_TURNS));
        assert!(work.notice(&messages, false).is_some());

        // A finished checklist never does.
        let done = checklist(&[("Fix the parser", "completed")]);
        assert!(state(&done, &[]).notice(&messages, true).is_none());
    }

    #[test]
    fn running_workflows_are_listed_without_a_checklist() {
        let running = WorkflowRunSnapshot {
            id: "wf-1".to_owned(),
            title: Some("Review the change".to_owned()),
            running: true,
            ..WorkflowRunSnapshot::default()
        };
        let notice = state(&TodoState::default(), std::slice::from_ref(&running))
            .notice(&[], true)
            .expect("a workflow runs");
        assert!(text(&notice).contains("workflow wf-1 (Review the change)"));

        let processes = [
            BackgroundProcessSnapshot {
                session_id: "cmd-1-0".to_owned(),
                command: "cargo test -p vanora-core".to_owned(),
                working_directory: "/repo".to_owned(),
                status: crate::protocol::BackgroundProcessStatus::Running,
                exit_code: None,
                timed_out: false,
                started_at_ms: 1,
                ended_at_ms: None,
                output_preview: String::new(),
            },
            BackgroundProcessSnapshot {
                session_id: "cmd-2-0".to_owned(),
                command: "cargo test -p vanora-tui".to_owned(),
                working_directory: "/repo".to_owned(),
                status: crate::protocol::BackgroundProcessStatus::Exited,
                exit_code: Some(0),
                timed_out: false,
                started_at_ms: 2,
                ended_at_ms: Some(3),
                output_preview: String::new(),
            },
        ];
        let process_notice = WorkState::new(
            &TodoState::default(),
            &GoalState::default(),
            &[],
            &[],
            &processes,
            true,
        )
        .notice(&[], true)
        .expect("a background shell session runs");
        assert!(
            text(&process_notice).contains("shell session cmd-1-0 (cargo test -p vanora-core)"),
            "{process_notice:?}"
        );
        assert!(
            !text(&process_notice).contains("cmd-2-0"),
            "{process_notice:?}"
        );
    }

    #[test]
    fn stopping_with_started_steps_is_questioned_once() {
        let started = checklist(&[("Write", "completed"), ("Test", "pending")]);
        let mut messages = vec![turn()];
        let reminder = state(&started, &[])
            .stop_reminder(&messages)
            .expect("a step is open");
        messages.push(Message::Notification {
            text: reminder,
            timestamp: 0,
            display: true,
        });
        assert!(
            state(&started, &[]).stop_reminder(&messages).is_none(),
            "the model already answered for this checklist"
        );

        // A plan nobody started may wait for the user's approval, and a blocked
        // step waits for something else.
        for steps in [
            [("Write", "pending"), ("Test", "pending")],
            [("Write", "completed"), ("Test", "blocked")],
        ] {
            assert!(state(&checklist(&steps), &[]).stop_reminder(&[]).is_none());
        }

        // The user paused the work, so nothing may push it on.
        let mut paused = GoalState::default();
        paused
            .execute(&json!({"action": "set", "title": "Ship it"}))
            .unwrap();
        paused.pause().unwrap();
        let on_hold = WorkState::new(&started, &paused, &[], &[], &[], true);
        assert!(on_hold.stop_reminder(&[turn()]).is_none());
        let notice = on_hold.notice(&[turn()], true).expect("work ended");
        assert!(!text(&notice).contains(NEXT_GUIDANCE), "{notice:?}");
    }
}
