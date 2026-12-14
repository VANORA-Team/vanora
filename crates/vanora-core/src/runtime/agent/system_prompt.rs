//! System prompt construction and instructions for the visible tools.

use std::sync::OnceLock;

use super::RequestTools;
use crate::runtime::{permissions::SessionPermissions, provider::ProviderClient};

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

/// Persistent turns can use additional time without changing scope or permissions.
pub(crate) const PERSISTENT_INSTRUCTIONS: &str = concat!(
    "In Persistent mode, work through the user's request to a verified result. ",
    "Use the available time to test assumptions, try alternatives after failures, and make meaningful improvements within scope. ",
    "Address steering messages and return to unfinished work. Respect the user's time limits, approvals, and stop requests. ",
    "Finish when the requested outcome is verified or further progress requires the user. Do not spend time just to fill the budget."
);

const NO_IDLE_WAITING: &str = concat!(
    "Use tools for work that advances the request. Do not issue sleep commands, timed wait ",
    "actions, or repeated status queries just to pass time. If you have no useful action ",
    "this turn, return control.",
);

/// Render the selected identity at request time. A shared base prompt can outlive
/// model switches or be inherited by a subagent with a different provider.
pub(crate) fn append_model_identity(prompt: &mut String, provider: &ProviderClient) {
    let (provider_id, _, model_id) = provider.history_identity();
    prompt.push_str("\n\n<model provider=\"");
    prompt.push_str(&escape_xml_attribute(provider_id));
    prompt.push_str("\" id=\"");
    prompt.push_str(&escape_xml_attribute(model_id));
    prompt.push_str("\" />");
}

pub(crate) fn model_system_prompt(
    base: &str,
    visible_tools: &mut RequestTools,
    provider: &ProviderClient,
) -> String {
    let agent = visible_tools.offers_coordination("agent");
    let workflow = visible_tools.offers_coordination("workflow");
    let board = visible_tools.offers_coordination("team_task_create");
    let link = visible_tools.offers_coordination("team_task_update");
    let claim = visible_tools.offers_coordination("team_task_claim");
    let tools = &mut visible_tools.specs;
    let search = tools.iter().any(|tool| tool.name == "tool_search");
    let deferred = search && provider.supports_responses_search();
    // Tool-specific guidance belongs to the first declaration that can use it.
    // Rebuilding it from the current catalog also respects revocation on resume.
    let delegation = tools
        .iter_mut()
        .find(|t| matches!(t.name.as_str(), "agent" | "workflow" | "list_agents"));
    let mut prompt = match delegation {
        Some(_) if !search => base.to_owned(),
        tool => {
            if let Some(tool) = tool {
                append_roles(&mut tool.description, base);
            }
            crate::runtime::subagents::strip_subagent_catalog(base)
        }
    };
    if base.starts_with(default_system_prompt()) {
        if tools.iter().any(|tool| tool.name == "tool_call") {
            prompt.push_str("\n\nUse tool_search to get deferred tool schemas, then tool_call with name and arguments. Reuse schemas already in context.");
        } else if search {
            prompt.push_str("\n\nUse tool_search to discover capabilities. Matches become callable on the next request.");
        }
        if board || agent || workflow {
            prompt.push_str("\n\nWork directly on focused tasks.");
            if board {
                prompt.push_str(" For substantial cross-repository work or shared ownership, prefer Team. Set up the board, interfaces, owners, dependencies and acceptance checks before dispatch, even without peers.");
            }
            if agent {
                prompt.push_str(
                    " Delegate bounded, independent work to agents, in parallel when useful.",
                );
            }
            if workflow {
                prompt.push_str(
                    " Use workflow for dependent stages, branches and shared verification.",
                );
            }
            if board && link && agent {
                if claim {
                    prompt.push_str(" Use team_task_claim for unowned tasks you take on.");
                }
                prompt.push_str(" Link delegated work to Team tasks you own.");
            }
            prompt.push_str(" Integrate and verify the user's full objective yourself.");
        }
    }
    for tool in tools {
        append_coordination(tool, board, link);
        let target = if deferred {
            &mut tool.description
        } else {
            &mut prompt
        };
        append_tool_guidance(&tool.name, target, &visible_tools.codemode_prompt);
    }
    prompt.push_str("\n\n");
    prompt.push_str(NO_IDLE_WAITING);
    append_model_identity(&mut prompt, provider);
    prompt
}

pub(super) fn append_roles(description: &mut String, base: &str) {
    if let Some((_, rest)) = base.split_once("<available_subagents>")
        && let Some((catalog, _)) = rest.split_once("</available_subagents>")
    {
        description.push_str("\n\n<available_subagents>");
        description.push_str(catalog);
        description.push_str("</available_subagents>");
    }
}

pub(super) fn append_coordination(tool: &mut super::ToolSpec, board: bool, link: bool) {
    if !board {
        return;
    }
    match tool.name.as_str() {
        "agent" => {
            tool.description.push_str("\nFor shared ownership across workstreams or repositories, organize Team tasks first. Children do not become Team members.");
            if link {
                tool.description.push_str(" Owners can link runs with team_task_update.dispatch.");
            }
        }
        "workflow" if link => tool.description.push_str("\nUpdate Team tasks outside the script. Link saved child references from workflow results via team_task_update.dispatch. A workflow run_id is ineligible."),
        "team_session_list" => tool.description.push_str("\nEven with no peers, team_task_create starts a shared board and registers this session."),
        _ => {}
    }
}

pub(super) fn append_tool_guidance(name: &str, target: &mut String, codemode_prompt: &str) {
    if name == "codemode" && !codemode_prompt.is_empty() {
        target.push_str("\n\n<codemode>\n");
        target.push_str(codemode_prompt);
        target.push_str("\n</codemode>");
    } else if name == crate::runtime::html_preview::TOOL_NAME {
        target.push_str("\n\n");
        target.push_str(crate::runtime::html_preview::VISUALIZE_SKILL);
    }
}

/// Keep the model's permissions in sync with the shell schema. The snapshot
/// contains capability flags, not the host's lists of private paths.
pub(crate) fn append_sandbox_capabilities(
    prompt: &mut String,
    permissions: &SessionPermissions,
    interactive: bool,
) {
    let Some(snapshot) = permissions.sandbox_capabilities(interactive) else {
        return;
    };
    prompt.push_str("\n\n<sandbox_capabilities>");
    prompt.push_str(&snapshot.to_string());
    prompt.push_str("</sandbox_capabilities>");
    if snapshot["requestable"]
        .as_object()
        .is_some_and(|flags| flags.values().any(|enabled| enabled == true))
    {
        prompt.push_str(
            "\nFor ordinary workspace commands omit the permission fields. \
             For a one-time sandboxed grant, set `sandboxPermissions` to \
             `with_additional_permissions`, give a non-empty `justification`, and list only the \
             required requestable resources in `additionalPermissions`. Omit `prefixRule` and \
             `desktopSessionId` or set both to null. An existing parent directory can be requested \
             to access siblings. Never escalate after a denial.",
        );
    }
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

fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('\"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
