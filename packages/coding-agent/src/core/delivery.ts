/** The three things a delivery shows: checked items, choices the agent made, and changes outside the expectation. */
import type { BoundViolation, VisualVerification } from "./task-tree.ts";
import { normalizeGolden, sideBySide } from "./ui-capture.ts";

export interface CheckedItem {
	claim: string;
	passed: boolean;
	/** Why it did not pass, or the evidence that it did. */
	detail?: string;
}

export interface CandidateChoice {
	label: string;
	summary: string;
	files: string[];
	/** The branch holding this variant, when the lead built it separately. */
	branch?: string;
	/** Every done item graded on this variant, like the main checks. */
	checked: CheckedItem[];
	/** Rendered result, when the project can capture one. */
	render?: string;
	/** The confirmed draft the render is shown beside. */
	draft?: string;
}

/** One expectation visual at delivery: the confirmed draft beside the actual render, or the `capture: none` verification. */
export interface DeliveryVisual {
	claim: string;
	capture?: string;
	draft?: string;
	draftPath?: string;
	render?: string;
	verification?: VisualVerification;
}

/** A recorded scope note, with the subtask that made the change. */
export interface ScopeNote extends BoundViolation {
	subtaskId: string;
}

/** A message delivered to one of the task's agents that never entered its model context. */
export interface UnreadMessage {
	/** `lead`, or the subtaskId whose agent received it. */
	recipient: string;
	kind: string;
	text: string;
	deliveredAt: string;
	/** It stayed unread across more than one of the recipient's turns. */
	possiblyStale: boolean;
}

export interface DeliverySummary {
	checks: CheckedItem[];
	/** Files changed outside the optional lease hint: allowed, only disclosed. */
	uncoveredFiles: string[];
	/** Changes to paths the user explicitly prohibited; older records may include lease overlap notes. */
	scopeNotes?: ScopeNote[];
	candidates?: CandidateChoice[];
	visuals?: DeliveryVisual[];
	/** Delivered to the task's agents but never read: what they may not have acted on. */
	unreadMessages?: UnreadMessage[];
}

const SUGGESTION_LABEL: Readonly<Record<VisualVerification["suggestion"], string>> = {
	achieved: "达成",
	doubtful: "存疑",
	not_achieved: "未达成",
};

const indent = (text: string, prefix: string): string[] => text.split("\n").map((line) => `${prefix}${line}`);

/** A render beside its confirmed draft when both exist; the render alone otherwise. */
function renderLines(render: string | undefined, draft: string | undefined, prefix: string): string[] {
	if (render === undefined) return [];
	if (draft !== undefined) return indent(sideBySide(draft, render), prefix);
	return [`${prefix}render:`, ...indent(normalizeGolden(render), `${prefix}  `)];
}

/** One text rendering of a delivery: what passed, what it touched, what it made the agent choose. */
export function formatDelivery(summary: DeliverySummary): string {
	const lines = ["checks:"];
	if (summary.checks.length === 0) lines.push("  (none recorded)");
	for (const check of summary.checks) {
		lines.push(`  ${check.passed ? "pass" : "FAIL"} ${check.claim}${check.detail ? ` — ${check.detail}` : ""}`);
	}
	lines.push(
		summary.uncoveredFiles.length
			? `outside suggested scope: ${summary.uncoveredFiles.join(", ")}`
			: "outside suggested scope: (none)",
	);
	if (summary.scopeNotes?.length) {
		lines.push("scope notes:");
		for (const item of summary.scopeNotes) {
			const why =
				item.criterion === "lease"
					? `与任务 ${item.taskId} 的建议写入范围重叠`
					: `涉及用户原话「${item.quote}」中提到的路径`;
			lines.push(`  ${item.subtaskId} 改动 ${item.files.join(", ")} — ${why}`);
		}
	}
	if (summary.candidates?.length) {
		lines.push("choices:");
		for (const candidate of summary.candidates) {
			lines.push(`  ${candidate.label}: ${candidate.summary}`);
			if (candidate.branch) lines.push(`    branch: ${candidate.branch}`);
			if (candidate.files.length) lines.push(`    files: ${candidate.files.join(", ")}`);
			for (const check of candidate.checked) {
				lines.push(
					`    ${check.passed ? "pass" : "FAIL"} ${check.claim}${check.detail ? ` — ${check.detail}` : ""}`,
				);
			}
			lines.push(...renderLines(candidate.render, candidate.draft, "    "));
		}
	}
	if (summary.visuals?.length) {
		lines.push("visuals:");
		summary.visuals.forEach((visual, index) => {
			lines.push(`  [${index}] ${visual.claim}${visual.capture ? `（采集：${visual.capture}）` : ""}`);
			if (visual.draftPath) lines.push(`    draft: ${visual.draftPath}`);
			lines.push(...renderLines(visual.render, visual.draft, "    "));
			const verification = visual.verification;
			if (!verification) return;
			lines.push(`    建议：${SUGGESTION_LABEL[verification.suggestion]} — ${verification.rationale}`);
			lines.push("    事实：");
			if (verification.facts.length === 0) lines.push("      (none)");
			for (const fact of verification.facts) lines.push(`      - ${fact.text}（${fact.file}:${fact.line}）`);
			lines.push("    未核实：");
			for (const item of verification.unverified) lines.push(`      - ${item}`);
		});
	}
	if (summary.unreadMessages?.length) {
		lines.push("unread messages:");
		for (const message of summary.unreadMessages) {
			const text = message.text.replace(/\s+/g, " ").trim();
			lines.push(
				`  ${message.recipient} ${message.kind} ${message.deliveredAt}${message.possiblyStale ? "（可能已过期）" : ""}: ${text.length > 200 ? `${text.slice(0, 199)}…` : text}`,
			);
		}
	}
	return `${lines.join("\n")}\n`;
}

/** Files a delivery changed outside the task's optional lease hint. */
export function uncoveredChanges(lease: readonly string[], changed: readonly string[]): string[] {
	return changed.filter((file) => !lease.includes(file));
}
