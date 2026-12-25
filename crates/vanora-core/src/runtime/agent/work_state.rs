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
    model::ToolCall,
    subagent_runtime::{
        BackgroundSubagentKind, MAX_ACTIVE_SUBAGENT_THREADS, SubagentDeliveryState, subagent_target,
    },
    tools,
    workflow::{self, WorkflowRegistry, WorkflowRunSnapshot},
};
use serde_json::{Value, json};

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

const PROPOSED_PLAN_OPEN: &str = "<proposed_plan>";
const PROPOSED_PLAN_CLOSE: &str = "</proposed_plan>";

const STOP_GUIDANCE: &str = "The turn ended with these steps open. Continue with them now, or update the checklist if they are done \
     or no longer needed. If you are waiting for the user's answer or approval, do not go ahead without it: \
     end the turn again.";

/// An unsettled subagent worktree delivery awaiting `agent_workspaces`.
type UnsettledDelivery = (String, SubagentDeliveryState, String, Option<String>);

/// Return the trimmed body of the last non-empty, closed
/// `<proposed_plan>...</proposed_plan>` block outside fenced code blocks and
/// inline code spans.
pub(crate) fn extract_proposed_plan(text: &str) -> Option<String> {
    let mut fence: Option<(u8, usize)> = None;
    let mut open_start: Option<usize> = None;
    let mut last_plan: Option<String> = None;
    let mut line_offset = 0;

    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        let bytes = content.as_bytes();

        if let Some((fence_byte, fence_len)) = fence {
            if is_closing_fence(bytes, fence_byte, fence_len) {
                fence = None;
            }
            line_offset += line.len();
            continue;
        }
        if let Some(opening) = opening_fence(bytes) {
            fence = Some(opening);
            line_offset += line.len();
            continue;
        }

        let mut pos = 0;
        while pos < bytes.len() {
            if bytes[pos] == b'`' {
                let run_len = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
                if let Some(end) = find_closing_backticks(bytes, pos + run_len, run_len) {
                    pos = end;
                    continue;
                }
                pos += run_len;
                continue;
            }
            if open_start.is_none() && content[pos..].starts_with(PROPOSED_PLAN_OPEN) {
                open_start = Some(line_offset + pos + PROPOSED_PLAN_OPEN.len());
                pos += PROPOSED_PLAN_OPEN.len();
                continue;
            }
            if let Some(start) = open_start
                && content[pos..].starts_with(PROPOSED_PLAN_CLOSE)
            {
                let candidate = text[start..line_offset + pos].trim();
                if !candidate.is_empty() {
                    last_plan = Some(candidate.to_owned());
                }
                open_start = None;
                pos += PROPOSED_PLAN_CLOSE.len();
                continue;
            }
            pos += content[pos..].chars().next().map_or(1, char::len_utf8);
        }

        line_offset += line.len();
    }

    last_plan
}

fn skip_fence_indent(bytes: &[u8]) -> &[u8] {
    let spaces = bytes.iter().take(3).take_while(|&&b| b == b' ').count();
    &bytes[spaces..]
}

fn opening_fence(bytes: &[u8]) -> Option<(u8, usize)> {
    let rest = skip_fence_indent(bytes);
    let &first = rest.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.iter().take_while(|&&b| b == first).count();
    if len < 3 {
        return None;
    }
    // CommonMark forbids backticks in the info string of a backtick fence.
    if first == b'`' && rest[len..].contains(&b'`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(bytes: &[u8], fence_byte: u8, min_len: usize) -> bool {
    let rest = skip_fence_indent(bytes);
    let len = rest.iter().take_while(|&&b| b == fence_byte).count();
    len >= min_len && rest[len..].iter().all(|b| b.is_ascii_whitespace())
}

fn find_closing_backticks(bytes: &[u8], start: usize, run_len: usize) -> Option<usize> {
    let mut pos = start;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let len = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
            if len == run_len {
                return Some(pos + len);
            }
            pos += len;
        } else {
            pos += 1;
        }
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PollTarget {
    Workflow(String),
    Task(String),
    Shell(String),
}

/// Short-circuits the second consecutive no-progress poll on the same watched
/// active background target so completion notifications drive wakeup instead.
#[derive(Default)]
pub(crate) struct PollGuard {
    last: Option<(PollTarget, String)>,
}

impl PollGuard {
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }

    pub(crate) fn check(
        &mut self,
        call: &ToolCall,
        workflows: &WorkflowRegistry,
        background_subagents: Option<&BackgroundSubagentManager>,
        executor: &dyn ToolCommandExecutor,
    ) -> Option<tools::ToolResult> {
        self.check_inner(call, Some(workflows), background_subagents, executor)
    }

    pub(crate) fn check_shell(
        &mut self,
        call: &ToolCall,
        executor: &dyn ToolCommandExecutor,
    ) -> Option<tools::ToolResult> {
        self.check_inner(call, None, None, executor)
    }

    fn check_inner(
        &mut self,
        call: &ToolCall,
        workflows: Option<&WorkflowRegistry>,
        background_subagents: Option<&BackgroundSubagentManager>,
        executor: &dyn ToolCommandExecutor,
    ) -> Option<tools::ToolResult> {
        let Some((target, fingerprint)) =
            poll_target_and_fingerprint(call, workflows, background_subagents, executor)
        else {
            self.reset();
            return None;
        };
        if self
            .last
            .as_ref()
            .is_some_and(|(prev_target, prev_fp)| prev_target == &target && prev_fp == &fingerprint)
        {
            return Some(poll_short_circuit_result(&target));
        }
        self.last = Some((target, fingerprint));
        None
    }
}

fn poll_target_and_fingerprint(
    call: &ToolCall,
    workflows: Option<&WorkflowRegistry>,
    background_subagents: Option<&BackgroundSubagentManager>,
    executor: &dyn ToolCommandExecutor,
) -> Option<(PollTarget, String)> {
    match call.name.as_str() {
        "workflow" => {
            let action = call.input.get("action").and_then(Value::as_str)?;
            if !matches!(action, "status" | "result") {
                return None;
            }
            let run_id = call
                .input
                .get("runId")
                .or_else(|| call.input.get("run_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            let fingerprint = workflow::poll_fingerprint(workflows?, run_id)?;
            Some((PollTarget::Workflow(run_id.to_owned()), fingerprint))
        }
        "task_get" => {
            let task_id = call
                .input
                .get("task_id")
                .or_else(|| call.input.get("taskId"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            let (dispatch, child) = subagent_target(task_id).ok()?;
            let run = background_subagents?
                .runs()
                .into_iter()
                .find(|run| run.task_id == dispatch)?
                .into_subagent(child)
                .ok()?;
            if run.status.is_terminal() || run.origin.is_some() {
                return None;
            }
            Some((
                PollTarget::Task(task_id.to_owned()),
                task_poll_fingerprint(&run),
            ))
        }
        "write_stdin" => {
            if call.input.get("terminate").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            if call
                .input
                .get("chars")
                .and_then(Value::as_str)
                .is_some_and(|chars| !chars.is_empty())
            {
                return None;
            }
            let session_id = call
                .input
                .get("sessionId")
                .or_else(|| call.input.get("session_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            if !executor.has_completion_watcher(session_id) {
                return None;
            }
            let process = executor
                .background_processes()
                .into_iter()
                .find(|process| process.session_id == session_id && process.is_running())?;
            Some((
                PollTarget::Shell(session_id.to_owned()),
                shell_poll_fingerprint(&process),
            ))
        }
        _ => None,
    }
}

fn task_poll_fingerprint(run: &BackgroundSubagentSnapshot) -> String {
    let finished = run
        .steps
        .iter()
        .filter(|step| step.status.is_terminal())
        .count();
    let mut fingerprint = format!("status={:?};finished={finished}", run.status);
    for step in &run.steps {
        let activity = step.activity.as_deref().unwrap_or("");
        let output_len = step.output.as_ref().map_or(0, String::len);
        let _ = write!(
            fingerprint,
            "|{}:{:?}:{}:{output_len}",
            step.id, step.status, activity
        );
    }
    fingerprint
}

fn shell_poll_fingerprint(process: &BackgroundProcessSnapshot) -> String {
    format!(
        "status={:?};timed_out={};exit={:?};preview_len={};preview={}",
        process.status,
        process.timed_out,
        process.exit_code,
        process.output_preview.len(),
        process.output_preview
    )
}

fn poll_short_circuit_result(target: &PollTarget) -> tools::ToolResult {
    let subject = match target {
        PollTarget::Workflow(id) => format!("workflow {id}"),
        PollTarget::Task(id) => format!("agent run {id}"),
        PollTarget::Shell(id) => format!("shell session {id}"),
    };
    let mut result = tools::ToolResult::text(
        format!(
            "No new progress on {subject} since the previous poll. Its completion will be delivered automatically when it finishes; do not keep polling it in a loop."
        ),
        false,
    );
    result.details = Some(json!({
        "completionNotification": true,
        "pollShortCircuited": true,
    }));
    result
}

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
        let all_runs = manager
            .map(BackgroundSubagentManager::runs)
            .unwrap_or_default();
        let active_threads = all_runs
            .iter()
            .filter(|run| run.parent_session_id.as_deref() == Some(session))
            .flat_map(|run| &run.steps)
            .filter(|step| !step.status.is_terminal())
            .count();
        let free_slots = MAX_ACTIVE_SUBAGENT_THREADS.saturating_sub(active_threads);
        let unsettled = all_runs
            .iter()
            .filter(|run| run.parent_session_id.as_deref() == Some(session))
            .flat_map(|run| {
                run.steps.iter().enumerate().filter_map(|(index, step)| {
                    let delivery = step.delivery?;
                    matches!(
                        delivery,
                        SubagentDeliveryState::Pending | SubagentDeliveryState::Resumable
                    )
                    .then(|| {
                        let reference = if run.kind == BackgroundSubagentKind::Single {
                            run.task_id.clone()
                        } else {
                            run.subagent_ref(index)
                        };
                        (reference, delivery, step.agent.clone(), step.branch.clone())
                    })
                })
            })
            .collect::<Vec<_>>();
        let runs = all_runs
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
        Self::new(
            todos, goal, &runs, &workflows, &processes, &unsettled, free_slots, delegates,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        todos: &TodoState,
        goal: &GoalState,
        runs: &[BackgroundSubagentSnapshot],
        workflows: &[WorkflowRunSnapshot],
        processes: &[BackgroundProcessSnapshot],
        unsettled: &[UnsettledDelivery],
        free_slots: usize,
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
                    "\nUp to {MAX_ACTIVE_SUBAGENT_THREADS} agents can run at once ({free_slots} of {MAX_ACTIVE_SUBAGENT_THREADS} subagent slots free)."
                );
            }
        }
        if !unsettled.is_empty() {
            body.push_str("\nUnsettled worktree changes (settle with agent_workspaces):");
            for (reference, state, agent, branch) in unsettled.iter().take(MAX_LISTED) {
                let _ = write!(body, "\n- {reference} ({agent}, {})", state.as_str());
                if let Some(branch) = branch {
                    let _ = write!(body, " on {}", label(branch));
                }
            }
            if unsettled.len() > MAX_LISTED {
                let _ = write!(body, "\n- and {} more", unsettled.len() - MAX_LISTED);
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
        if matches!(
            messages.last(),
            Some(Message::Notification { text, .. })
                if text.contains("Subagent changes that are not integrated")
                    || text.contains(STOP_GUIDANCE)
        ) {
            return None;
        }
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
        WorkState::new(
            todos,
            &GoalState::default(),
            &[],
            workflows,
            &[],
            &[],
            MAX_ACTIVE_SUBAGENT_THREADS,
            true,
        )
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
        assert!(
            text(&notice).contains(&format!(
                "{MAX_ACTIVE_SUBAGENT_THREADS} of {MAX_ACTIVE_SUBAGENT_THREADS} subagent slots free"
            )),
            "{notice:?}"
        );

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
            &[],
            MAX_ACTIVE_SUBAGENT_THREADS,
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
        let on_hold = WorkState::new(
            &started,
            &paused,
            &[],
            &[],
            &[],
            &[],
            MAX_ACTIVE_SUBAGENT_THREADS,
            true,
        );
        assert!(on_hold.stop_reminder(&[turn()]).is_none());
        let notice = on_hold.notice(&[turn()], true).expect("work ended");
        assert!(!text(&notice).contains(NEXT_GUIDANCE), "{notice:?}");
    }

    #[test]
    fn extract_proposed_plan_respects_code_and_returns_last_non_empty_block() {
        assert_eq!(extract_proposed_plan("Just a plain reply."), None);
        assert_eq!(
            extract_proposed_plan("<proposed_plan>  \n </proposed_plan>"),
            None
        );
        assert_eq!(extract_proposed_plan("<proposed_plan>unclosed"), None);
        assert_eq!(
            extract_proposed_plan(
                "```md\n<proposed_plan>ignored fence</proposed_plan>\n```\n\
                 ~~~\n<proposed_plan>ignored tilde</proposed_plan>\n~~~\n\
                 `<proposed_plan>ignored inline</proposed_plan>`\n\
                 `` `<proposed_plan>ignored double</proposed_plan>` ``"
            ),
            None
        );
        assert_eq!(
            extract_proposed_plan(
                "````\n```\n<proposed_plan>inside longer fence</proposed_plan>\n```\n````"
            ),
            None
        );
        assert_eq!(
            extract_proposed_plan(
                "<proposed_plan>\nFirst plan\n</proposed_plan>\n\
                 <proposed_plan>\nSecond plan\n```xml\n</proposed_plan>\n```\nEnd\n</proposed_plan>\n\
                 <proposed_plan>   </proposed_plan>"
            ),
            Some("Second plan\n```xml\n</proposed_plan>\n```\nEnd".to_owned())
        );
        assert_eq!(
            extract_proposed_plan("Unclosed ` tick then <proposed_plan>café</proposed_plan>"),
            Some("café".to_owned())
        );
    }

    #[test]
    fn unsettled_deliveries_use_distinct_heading_and_notice_defers_to_existing_reminders() {
        let unsettled = vec![(
            "task-7".to_owned(),
            SubagentDeliveryState::Pending,
            "worker".to_owned(),
            Some("vanora/subagent/task-7".to_owned()),
        )];
        let work = WorkState::new(
            &TodoState::default(),
            &GoalState::default(),
            &[],
            &[],
            &[],
            &unsettled,
            6,
            true,
        );
        let notice = work.notice(&[], true).expect("unsettled delivery");
        let notice_text = text(&notice);
        assert!(
            notice_text.contains("\nUnsettled worktree changes (settle with agent_workspaces):"),
            "{notice_text}"
        );
        assert!(
            !notice_text.contains("Subagent changes that are not integrated"),
            "{notice_text}"
        );
        assert!(
            notice_text.contains("task-7 (worker, pending) on vanora/subagent/task-7"),
            "{notice_text}"
        );

        for existing in [
            "Subagent changes that are not integrated:\n- task-7",
            STOP_GUIDANCE,
        ] {
            let messages = vec![Message::Notification {
                text: existing.to_owned(),
                timestamp: 0,
                display: true,
            }];
            assert!(work.notice(&messages, true).is_none(), "{existing}");
        }
    }

    #[test]
    fn poll_guard_short_circuits_only_second_consecutive_no_progress_poll() {
        use std::sync::Mutex;

        struct FakeExecutor {
            watched: bool,
            process: Mutex<Option<BackgroundProcessSnapshot>>,
        }

        impl crate::runtime::ToolCommandExecutor for FakeExecutor {
            fn execute<'a>(
                &'a self,
                _: crate::runtime::tool_command::ToolCommandRequest,
            ) -> crate::runtime::tool_command::ToolCommandFuture<
                'a,
                crate::runtime::tool_command::ToolCommandOutput,
            > {
                unreachable!()
            }

            fn has_completion_watcher(&self, id: &str) -> bool {
                self.watched && id == "cmd-1"
            }

            fn background_processes(&self) -> Vec<BackgroundProcessSnapshot> {
                self.process.lock().unwrap().clone().into_iter().collect()
            }
        }

        let executor = FakeExecutor {
            watched: true,
            process: Mutex::new(Some(BackgroundProcessSnapshot {
                session_id: "cmd-1".to_owned(),
                command: "sleep 10".to_owned(),
                working_directory: "/repo".to_owned(),
                status: crate::protocol::BackgroundProcessStatus::Running,
                exit_code: None,
                timed_out: false,
                started_at_ms: 1,
                ended_at_ms: None,
                output_preview: "line 1".to_owned(),
            })),
        };
        let workflows = WorkflowRegistry::default();
        let poll = ToolCall {
            id: "p1".to_owned(),
            name: "write_stdin".to_owned(),
            input: json!({"sessionId": "cmd-1"}),
            arguments_error: None,
        };
        let non_poll = ToolCall {
            id: "r1".to_owned(),
            name: "read".to_owned(),
            input: json!({"path": "a.rs"}),
            arguments_error: None,
        };
        let mut guard = PollGuard::default();

        // 1st poll runs normally.
        assert!(guard.check(&poll, &workflows, None, &executor).is_none());
        // 2nd consecutive no-progress poll short-circuits.
        let short = guard
            .check(&poll, &workflows, None, &executor)
            .expect("second no-progress poll should short-circuit");
        assert!(!short.is_error);
        assert_eq!(
            short.details,
            Some(json!({"completionNotification": true, "pollShortCircuited": true}))
        );

        // Progress resets short-circuiting.
        executor
            .process
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .output_preview = "line 2".to_owned();
        assert!(guard.check(&poll, &workflows, None, &executor).is_none());
        assert!(guard.check(&poll, &workflows, None, &executor).is_some());

        // Non-poll tool call resets guard.
        assert!(
            guard
                .check(&non_poll, &workflows, None, &executor)
                .is_none()
        );
        assert!(guard.check(&poll, &workflows, None, &executor).is_none());

        // Writing chars or terminating is not a poll and resets guard.
        let write_chars = ToolCall {
            id: "w1".to_owned(),
            name: "write_stdin".to_owned(),
            input: json!({"sessionId": "cmd-1", "chars": "hi\n"}),
            arguments_error: None,
        };
        assert!(
            guard
                .check(&write_chars, &workflows, None, &executor)
                .is_none()
        );
        assert!(guard.check(&poll, &workflows, None, &executor).is_none());

        // Terminated / unwatched sessions never short-circuit.
        let unwatched = FakeExecutor {
            watched: false,
            process: Mutex::new(executor.process.lock().unwrap().clone()),
        };
        assert!(guard.check(&poll, &workflows, None, &unwatched).is_none());
        assert!(guard.check(&poll, &workflows, None, &unwatched).is_none());

        // Workflow with no fingerprint never short-circuits.
        let wf_poll = ToolCall {
            id: "wf1".to_owned(),
            name: "workflow".to_owned(),
            input: json!({"action": "status", "runId": "missing"}),
            arguments_error: None,
        };
        assert!(guard.check(&wf_poll, &workflows, None, &executor).is_none());
        assert!(guard.check(&wf_poll, &workflows, None, &executor).is_none());

        // Background subagent task_get short-circuits on 2nd consecutive no-progress poll.
        let manager = BackgroundSubagentManager::new();
        let invocation = crate::runtime::subagent_request::parse_subagent_invocation(
            &json!({"agent": "worker", "isolation": "direct", "task": "work"}),
        )
        .unwrap()
        .invocation;
        let start = crate::runtime::subagent_runtime::BackgroundSubagentStart::from_invocation(
            &invocation,
            None,
        );
        let registration = manager.begin_run(start, true).unwrap();
        let task_id = registration.run.task_id().to_owned();
        registration.run.step(0).started();
        let task_poll = ToolCall {
            id: "t1".to_owned(),
            name: "task_get".to_owned(),
            input: json!({"task_id": task_id}),
            arguments_error: None,
        };
        assert!(
            guard
                .check(&task_poll, &workflows, Some(&manager), &executor)
                .is_none()
        );
        assert!(
            guard
                .check(&task_poll, &workflows, Some(&manager), &executor)
                .is_some()
        );
        let _keep = registration;
    }
}
