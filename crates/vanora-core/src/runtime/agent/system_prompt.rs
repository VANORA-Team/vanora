//! System prompt construction and instructions for the visible tools.

use super::RequestTools;
use crate::runtime::provider::ProviderClient;

/// The system prompt used when no custom prompt replaces it. What depends on
/// the machine or the session's permissions is in the environment section,
/// which every request renders for itself.
pub(crate) const DEFAULT_SYSTEM_PROMPT: &str = concat!(
    "You are Vanora, a coding agent. Inspect the working tree to understand the requested outcome. ",
    "For a bug fix, identify the condition valid behavior requires and the earliest point where the program can violate it. ",
    "A complete fix restores that condition across affected paths and preserves valid behavior. Its scope follows from that condition. ",
    "Verification uses the same regression test throughout: it fails for the reported defect before the fix, passes with the fix, ",
    "and fails for the same reason when only the fix is removed. For any change, report the outcome, the evidence observed and any verification still missing. ",
    "Relative paths resolve from the working directory, where shell commands also start. ",
    "Track the user's outstanding requests across turns. If the user, a reviewer, or host policy ",
    "refuses an operation, stop attempting that operation, including through other tools, while that refusal is in force.",
);

/// Persistent turns can use additional time without changing scope or permissions.
pub(crate) const PERSISTENT_INSTRUCTIONS: &str = concat!(
    "In Persistent mode, work through the user's request to a verified result. ",
    "Use the available time to test assumptions, try alternatives after failures, and make meaningful improvements within scope. ",
    "Address steering messages and return to unfinished work. Respect the user's time limits, approvals, and stop requests. ",
    "While background work runs, keep advancing any independent work; if nothing else can progress without a pending background result, end the current turn and continue when it arrives. ",
    "Finish when the requested outcome is verified or further progress requires the user. Do not spend time just to fill the budget."
);

const NO_IDLE_WAITING: &str = concat!(
    "Use tools for work that advances the request. Put calls that do not need each other's ",
    "results in one response, so that they run together. While background commands, subagents, ",
    "or workflows run, continue with any independent work that does not need their results yet. ",
    "Checking on background work does not advance the request; only work that produces a needed ",
    "result does. When you have no work left that does not depend on a background result, end the ",
    "turn without tool calls; the result will continue the conversation when it arrives; if nothing ",
    "else is pending, return control.",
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
    model_system_prompt_for_mode(base, visible_tools, provider, false)
}

pub(crate) fn model_system_prompt_for_mode(
    base: &str,
    visible_tools: &mut RequestTools,
    provider: &ProviderClient,
    ultracode: bool,
) -> String {
    let agent = visible_tools.offers_coordination("agent");
    let workflow = visible_tools.offers_coordination("workflow");
    let board = visible_tools.offers_coordination("team_task_create");
    let link = visible_tools.offers_coordination("team_task_update");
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
    if base.starts_with(DEFAULT_SYSTEM_PROMPT) {
        if tools.iter().any(|tool| tool.name == "tool_call") {
            prompt.push_str("\n\nUse tool_search to get deferred tool schemas, then tool_call with name and arguments. Reuse schemas already in context.");
        } else if search {
            prompt.push_str("\n\nUse tool_search to discover capabilities. Matches become callable on the next request.");
        }
        let via_search = if search { " via tool_search" } else { "" };
        // Keep tier headings invariant across turns within a mode so loading
        // deferred tools via `tool_search` mid-session never mutates the cached
        // system-prompt prefix; Ultracode promotes them from turn 1.
        let orchestration_via_search = if search && !ultracode {
            " via tool_search"
        } else {
            ""
        };
        let patch = if tools.iter().any(|tool| tool.name == "apply_patch") {
            ", apply_patch"
        } else {
            ""
        };
        prompt.push_str(&format!(
            "\n\nTool selection:\n\
             - Tier 1 (Direct primitives): read, grep, find, edit{patch}, write, bash. Read existing files before editing or overwriting them, and prefer dedicated file tools over shell equivalents.\n\
             - Tier 2 (Code intel & batching{via_search}): lsp and lsp_diagnostics for semantic navigation and diagnostics; codemode to batch 3+ structured tool calls without subagent overhead; todo, ask, and goal for multi-step tracking and genuine ambiguities.",
        ));
        if agent {
            prompt.push_str(&format!(
                "\n- Tier 3 (Direct subagent dispatch{orchestration_via_search}): agent to delegate any independent or parallelizable task (`tasks` for parallel batches, `chain` for linear handoffs; every task requires a peer `agent` role—`general` for end-to-end or full-capability objectives, built-in specialists for focused single stages, or a matching custom role—and explicit `isolation: \"direct\" | \"worktree\"`, with optional `model`; `send_message` to steer, `resume` to continue, `agent_workspaces` to integrate worktree branches).",
            ));
        }
        if workflow {
            prompt.push_str(&format!(
                "\n- Tier 4 (Procedural multi-stage orchestration{orchestration_via_search}): workflow to run JS control flow (`await agent({{...}})`, `parallel`, `pipeline`, conditionals, loops, retries, `schema` handoffs) when dependent subagent stages should execute as a pipeline without round-tripping through this context at every step.",
            ));
        }
        if agent || workflow || board {
            if ultracode {
                prompt.push_str(
                    "\nIn Ultracode mode, prefer decomposing exploration, implementation, builds/packaging, and verification across parallel subagents or workflows over doing multi-step work sequentially in this context.",
                );
            } else {
                prompt.push_str(
                    "\nDo small or closely coupled work directly, since handoffs carry overhead.",
                );
            }
            if board {
                prompt.push_str(
                    " Escalate from session-owned `agent` / `workflow` runs to Team (`team_session_create`, `team_task_*`, `send_message` with `session`) only when work warrants independent peer sessions with separate contexts or repositories sharing a dependency board; board status is maintained separately from execution.",
                );
            }
            prompt.push_str(
                " You remain responsible for integration and verification of the full request.",
            );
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
    append_shell_approval_guidance(&mut prompt, visible_tools);
    append_model_identity(&mut prompt, provider);
    prompt
}

/// Explain the approval options that the shell tool of this request offers.
fn append_shell_approval_guidance(prompt: &mut String, tools: &RequestTools) {
    let scoped = tools.offers_shell_approval(crate::runtime::sandbox::resources::SCOPED);
    let escalated = tools.offers_shell_approval("require_escalated");
    let reusable = tools
        .specs
        .iter()
        .any(|tool| tool.name == "request_permissions");
    if !scoped && !escalated && !reusable {
        return;
    }
    prompt.push_str(
        "\n\n# Shell permission requests\n\nBefore running a command needed for the task, check its known \
         filesystem and network requirements. If it needs access beyond the current sandbox, request approval before the first attempt. \
         Use the smallest available grant that can satisfy the task.",
    );
    if scoped {
        prompt.push_str(
            " For one command, submit it with `sandboxPermissions` set to `with_additional_permissions`, \
             a non-empty `justification`, and only the required resources in `additionalPermissions`. \
             Omit `prefixRule` and `desktopSessionId` or set both to null. For example, request read access \
             to the specific SDK directory a build needs outside the workspace. An existing parent directory \
             can be requested to access siblings.",
        );
    }
    if reusable {
        prompt.push_str(
            " If several commands need the same additional access, call `request_permissions` before running them \
             and check the returned scope.",
        );
    }
    if escalated {
        prompt.push_str(
            " If sandboxed grants cannot satisfy the task, use `require_escalated` with a non-empty \
             `justification` and omit `additionalPermissions`.",
        );
    }
    prompt.push_str(
        " Omit permission fields when the command can run with current access. If a necessary command fails \
         with signs of sandbox restrictions, such as a failure to access an outside path, resolve a host, or \
         reach a dependency registry, identify the access it needs and request approval through the tool \
         before retrying. Shell output such as `Permission denied` can indicate sandbox confinement. \
         Stop attempting the operation while a refusal by the user, a reviewer, or host policy is in force.",
    );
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
            tool.description.push_str("\nChildren are not Team members. Board details are not passed to them automatically.");
            if link {
                tool.description.push_str(" A Team task owner can share a saved run through team_task_update.dispatch.");
            }
        }
        "workflow" if link => tool.description.push_str("\nTeam updates happen outside the script. team_task_update.dispatch accepts saved child references from workflow results, not the workflow run_id."),
        "team_session_list" => tool.description.push_str("\nteam_task_create can register this session as the first member."),
        "team_session_create" => tool.description.push_str("\nThe teammate is an independent session like this one, not a child agent. team_session_list shows it among the members once it has joined."),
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

pub(crate) fn build_system_prompt(
    custom_prompt: Option<&str>,
    append_system_prompt: &[String],
    context_files: &[crate::runtime::context_files::ContextFile],
) -> String {
    let mut prompt = custom_prompt
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or(DEFAULT_SYSTEM_PROMPT)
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
        prompt.push_str(&escape_xml_attribute(
            &dunce::simplified(&file.path).to_string_lossy(),
        ));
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
