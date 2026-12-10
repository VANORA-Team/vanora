//! System prompt construction and instructions for the visible tools.

use std::sync::OnceLock;

use crate::runtime::{model::ToolSpec, tools};

/// The default system prompt before its sentence about the shell.
const SYSTEM_PROMPT_BEFORE_SHELL: &str = concat!(
    "You are Vanora, a coding agent. Inspect the working tree to understand the requested outcome. ",
    "For a bug fix, identify the condition valid behavior requires and the earliest point where the program can violate it. ",
    "A complete fix restores that condition across affected paths and preserves valid behavior. Its scope follows from that condition. ",
    "Verification uses the same regression test throughout: it fails for the reported defect before the fix, passes with the fix, ",
    "and fails for the same reason when only the fix is removed. For any change, report the outcome, the evidence observed and any verification still missing. ",
    "Relative paths resolve from the working directory.",
);

/// The default system prompt after its sentence about the shell.
const SYSTEM_PROMPT_AFTER_SHELL: &str = concat!(
    "Track the user's outstanding requests across turns. Respect permission decisions ",
    "and do not retry a denied side effect through another tool.",
);

pub(crate) fn model_system_prompt(base: &str, visible_tools: &[ToolSpec]) -> String {
    let has = |name| visible_tools.iter().any(|tool| tool.name == name);
    let delegation = has("agent") || has("workflow") || has("list_agents");
    let mut prompt = if delegation {
        base.to_owned()
    } else {
        crate::runtime::subagents::strip_subagent_catalog(base)
    };
    if base.starts_with(default_system_prompt()) {
        for (show, instruction) in [
            (
                has("tool_search"),
                "Call tools directly when they are in the current tool list. If a capability you need is missing, use tool_search by exact name or action before using a generic workaround.",
            ),
            (
                has("write_stdin"),
                "Use write_stdin with the bash session ID to collect output, send input, or stop the command.",
            ),
            (
                has("bash") || has("agent") || has("workflow"),
                tools::BACKGROUND_COMPLETION_GUIDANCE,
            ),
            (
                has("ask"),
                "If part of the task needs a decision or clarification from the user, call ask before ending the turn to wait for a reply. Keep working on independent steps while waiting. Set blocking to true only when all meaningful work needs the answer.",
            ),
            (
                has("goal"),
                "Create a goal only when the user explicitly requests one. Track its objective and verification until it is complete.",
            ),
            (
                has("todo"),
                "Use todo when a checklist helps track concrete steps. Submit the full updated checklist and keep at most one item in progress.",
            ),
            (
                has("agent") || has("workflow"),
                "For substantial work, match each delegated task to its role: explorer for read-only investigation, worker for bounded edits once target files and interfaces are known, and reviewer for read-only verification. Explore unknown code paths before dispatching workers instead of bundling open-ended investigation into a worker task. Start ready independent assignments together early, with disjoint write scopes in isolated Git worktrees for edits, advance the critical path while they run, and verify their results.",
            ),
            (
                has("workflow"),
                concat!(
                    "Use workflow when earlier results guide later stages, such as parallel explorer investigation feeding scoped worker edits and reviewer checks. ",
                    "In a Git repository, workflow worker steps isolate in independent Git worktrees by default and deliver branches/diffs without modifying the parent checkout. ",
                    "Keep that isolation for parallel or staged edits and use isolation: 'direct' for intentional in-place changes. ",
                    "Assign worker agents bounded code changes with a clear deliverable, file scope, and checks. Leave assigned files to their workers. ",
                    "When a reviewer stage inspects a worker's isolated output, pass the worker's delivered worktree path as cwd with isolation: 'direct' (or pass the delivered diff). ",
                    "When review findings require changes, have the script repair and re-review the affected worktree before returning. Keep repair rounds bounded and report unresolved findings. ",
                    "While the workflow runs, advance independent work. Collect the workflow result before dispatching dependent work from the parent. ",
                    "As the main agent, coordinate dependencies, review and integrate worker branches/patches, and run final checks. ",
                    "Keep direct edits for integration and tightly coupled work that cannot be handed off safely. Start independent agent calls together with parallel and await dependent steps in order.",
                ),
            ),
            (
                has("team_session_list"),
                "Use Team tools when independent sessions need a shared mailbox or task board. Check team_session_list to see each teammate's workspace; keep parallel editing teammates on separate Git worktrees and branches (linked worktrees of the same repository share the default repository team automatically), avoid concurrent edits in the same checkout, and record the branch, worktree path, and owned files in team task details and handoff messages.",
            ),
            (
                has("codemode"),
                "Use CodeMode to combine tools or filter their output in a JavaScript sandbox.",
            ),
        ] {
            if show {
                prompt.push_str("\n\n");
                prompt.push_str(instruction);
            }
        }
    }
    if has(crate::runtime::html_preview::TOOL_NAME) {
        prompt.push_str("\n\n");
        prompt.push_str(crate::runtime::html_preview::VISUALIZE_SKILL);
    }
    prompt
}

/// The system prompt used when no custom prompt replaces it. It names the
/// shell that runs commands on this machine, as the tool descriptions do.
pub(crate) fn default_system_prompt() -> &'static str {
    static PROMPT: OnceLock<String> = OnceLock::new();
    PROMPT.get_or_init(|| system_prompt_for_shell(crate::runtime::tool_shell::tool_shell()))
}

fn system_prompt_for_shell(shell: &crate::runtime::tool_shell::ToolShell) -> String {
    format!(
        "{SYSTEM_PROMPT_BEFORE_SHELL} {} {SYSTEM_PROMPT_AFTER_SHELL}",
        shell.system_prompt_sentence()
    )
}

pub(crate) fn build_system_prompt(
    custom_prompt: Option<&str>,
    append_system_prompt: &[String],
    context_files: &[crate::runtime::context_files::ContextFile],
) -> String {
    let mut prompt = custom_prompt
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or(default_system_prompt())
        .to_owned();
    for addition in append_system_prompt.iter().filter(|text| !text.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(addition);
    }
    if context_files.is_empty() {
        return prompt;
    }

    prompt.push_str("\n\n<project_context>\nProject-specific instructions and guidelines:");
    for file in context_files {
        prompt.push_str("\n\n<project_instructions path=\"");
        prompt.push_str(&escape_xml_attribute(&file.path.to_string_lossy()));
        prompt.push_str("\">\n");
        prompt.push_str(&file.content);
        prompt.push_str("\n</project_instructions>");
    }
    prompt.push_str("\n</project_context>");
    prompt
}

#[cfg(test)]
mod permissions_prompt_tests {
    use super::*;

    #[test]
    fn static_prompts_do_not_embed_the_permissions_block() {
        // The block reflects per-turn sandbox state; baking it into the static
        // prompt would ship a stale answer after the sandbox changes.
        let built = build_system_prompt(None, &[], &[]);
        for prompt in [default_system_prompt(), built.as_str()] {
            assert!(
                !prompt.contains("<permissions instructions>"),
                "static prompt must not embed the per-turn permissions block"
            );
            assert!(!prompt.contains("<permission_profile"), "{prompt}");
        }
    }
}

fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('\"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod system_prompt_tests {
    use super::*;

    #[test]
    fn default_prompt_names_the_shell_that_runs_commands() {
        let prompt = build_system_prompt(None, &[], &[]);
        let sentence = crate::runtime::tool_shell::tool_shell().system_prompt_sentence();
        assert!(prompt.contains(&sentence), "{prompt}");
    }

    #[test]
    fn custom_prompt_replaces_the_default() {
        assert_eq!(
            build_system_prompt(Some("Be brief."), &[], &[]),
            "Be brief."
        );
    }
}
