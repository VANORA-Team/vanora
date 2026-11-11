import { t } from "../../core/i18n/index.ts";
import type { CustomMessage } from "../../core/messages.ts";
import { AGENT_MESSAGE, TASK_REPORT } from "../../core/task-scheduler.ts";

/** Todo remains a transcript implementation detail; other orchestration calls have compact rows. */
const HIDDEN_ORCHESTRATION_TOOLS = new Set(["todo"]);
const COMPACT_ORCHESTRATION_TOOLS = new Set([
	"subagents",
	"tasks",
	"child_observe",
	"findings",
	"planner_plan",
	"worktree",
	"create_goal",
	"get_goal",
	"update_goal",
	"orchestrator_read",
	"orchestrator_task_create",
	"orchestrator_task_amend",
	"orchestrator_task_cancel",
	"orchestrator_task_resume",
	"orchestrator_scout",
	"orchestrator_approve",
	"orchestrator_delete",
	"orchestrator_subtask_stop",
	"orchestrator_subtask_resume",
]);

export function isHiddenOrchestrationTool(toolName: string): boolean {
	return HIDDEN_ORCHESTRATION_TOOLS.has(toolName);
}

export function isCompactOrchestrationTool(toolName: string): boolean {
	return COMPACT_ORCHESTRATION_TOOLS.has(toolName);
}

export function isHiddenOrchestrationMessage(customType: string): boolean {
	return customType === TASK_REPORT;
}

export function isAgentMessage(customType: string): boolean {
	return customType === AGENT_MESSAGE;
}

function messageText(content: CustomMessage["content"]): string {
	if (typeof content === "string") return content;
	return content
		.filter((part): part is { type: "text"; text: string } => part.type === "text")
		.map((part) => part.text)
		.join(" ");
}

function shortId(id: string): string {
	return id.length > 8 ? id.slice(0, 8) : id;
}

function oneLine(value: string, maxLength = 180): string {
	const text = value
		.replace(/[\x00-\x1f\x7f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();
	return text.length > maxLength ? `${text.slice(0, maxLength - 1)}…` : text;
}

/** Compress peer messages to one transcript line; the full envelope is not user-facing work. */
export function formatAgentMessageLine(message: CustomMessage): string {
	const details =
		message.details && typeof message.details === "object" ? (message.details as Record<string, unknown>) : {};
	const ownerId = typeof details.ownerId === "string" ? details.ownerId : undefined;
	const participant = (id: unknown) => {
		if (typeof id !== "string") return "?";
		if (ownerId && id === ownerId) return "root";
		return shortId(id);
	};
	const from = participant(details.from);
	const to = participant(details.to);
	const content = typeof details.content === "string" ? details.content : messageText(message.content);
	return t("orchestrator.panel.agentMessage", { from, to, content: oneLine(content) });
}
