/**
 * Questions for the two user-facing main-task decisions: approving a proposed plan and accepting a
 * submitted result. They feed the same `ask` prompt as the `ask` tool, so keyboard handling, focus,
 * and the editor slot stay in one place. The runtime still owns every state transition.
 */

import type { AskQuestion } from "../../core/extensions/types.ts";
import { t } from "../../core/i18n/index.ts";
import type { MainTask } from "../../core/main-task.ts";

const MAX_PLAN_CHARS = 4000;
const MAX_RESULT_CHARS = 2000;
const MAX_EVIDENCE_LINES = 12;

/** Custom entry that carries a plan rejection back to the root conversation. */
export const MAIN_TASK_DECISION = "vanora.main-task.decision";

function clip(text: string, max: number): string {
	const trimmed = text.trim();
	return trimmed.length > max ? `${trimmed.slice(0, max - 1)}…` : trimmed;
}

/** Evidence is a flat list of lines, so it reads as a short bullet block in the question body. */
function evidenceLines(lines: readonly string[] | undefined): string {
	if (!lines || lines.length === 0) return t("common.none");
	const visible = lines.slice(0, MAX_EVIDENCE_LINES).map((line) => `• ${clip(line, MAX_RESULT_CHARS)}`);
	if (lines.length > visible.length)
		visible.push(t("orchestrator.mainTask.moreEvidence", { count: lines.length - visible.length }));
	return visible.join("\n");
}

export function buildPlanApprovalQuestion(task: MainTask): AskQuestion {
	return {
		question: t("orchestrator.mainTask.planQuestion", {
			goal: task.goal,
			plan: task.plan ? clip(task.plan, MAX_PLAN_CHARS) : t("common.none"),
			evidence: evidenceLines(task.planEvidence),
		}),
		options: [
			{
				label: t("orchestrator.mainTask.planApprove"),
				description: t("orchestrator.mainTask.planApproveDescription"),
			},
			{
				label: t("orchestrator.mainTask.planReject"),
				description: t("orchestrator.mainTask.planRejectDescription"),
			},
		],
	};
}

export function buildAcceptanceQuestion(task: MainTask): AskQuestion {
	return {
		question: t("orchestrator.mainTask.acceptQuestion", {
			goal: task.goal,
			summary: task.result?.summary ? clip(task.result.summary, MAX_RESULT_CHARS) : t("common.none"),
			evidence: evidenceLines(task.result?.evidence),
			open: evidenceLines(task.result?.open),
		}),
		options: [
			{ label: t("orchestrator.mainTask.accept"), description: t("orchestrator.mainTask.acceptDescription") },
			{ label: t("orchestrator.mainTask.rework"), description: t("orchestrator.mainTask.reworkDescription") },
			{ label: t("orchestrator.mainTask.abandon"), description: t("orchestrator.mainTask.abandonDescription") },
		],
	};
}

export type PlanApprovalDecision = { kind: "approve" } | { kind: "reject"; reason?: string };

export type AcceptanceDecision = { kind: "accept" } | { kind: "rework"; feedback?: string } | { kind: "abandon" };

/**
 * The prompt resolves with the chosen labels, and a custom answer arrives as typed text that
 * matches no option. A dismissed prompt resolves with `undefined` and changes nothing.
 */
export function decidePlanApproval(
	question: AskQuestion,
	answers: string[][] | undefined,
): PlanApprovalDecision | undefined {
	const answer = answers?.[0]?.[0]?.trim();
	if (!answer) return undefined;
	if (answer === question.options[0]?.label) return { kind: "approve" };
	if (answer === question.options[1]?.label) return { kind: "reject" };
	return { kind: "reject", reason: answer };
}

/** A custom answer to the acceptance question means rework with that text as the feedback. */
export function decideAcceptance(
	question: AskQuestion,
	answers: string[][] | undefined,
): AcceptanceDecision | undefined {
	const answer = answers?.[0]?.[0]?.trim();
	if (!answer) return undefined;
	if (answer === question.options[0]?.label) return { kind: "accept" };
	if (answer === question.options[1]?.label) return { kind: "rework" };
	if (answer === question.options[2]?.label) return { kind: "abandon" };
	return { kind: "rework", feedback: answer };
}
