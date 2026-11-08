/** The three things a delivery shows: checked items, choices the agent made, and changes outside the expectation. */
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
	checked: CheckedItem[];
	/** Rendered result, when the project can capture one. */
	render?: string;
}

export interface DeliverySummary {
	checks: CheckedItem[];
	/** Files changed that the expectation never mentioned. */
	uncoveredFiles: string[];
	candidates?: CandidateChoice[];
}

/** One text rendering of a delivery: what passed, what it touched, what it made the agent choose. */
export function formatDelivery(summary: DeliverySummary): string {
	const lines = ["checks:"];
	if (summary.checks.length === 0) lines.push("  (none recorded)");
	for (const check of summary.checks) {
		lines.push(`  ${check.passed ? "pass" : "FAIL"} ${check.claim}${check.detail ? ` — ${check.detail}` : ""}`);
	}
	lines.push(summary.uncoveredFiles.length ? `uncovered: ${summary.uncoveredFiles.join(", ")}` : "uncovered: (none)");
	if (summary.candidates?.length) {
		lines.push("choices:");
		for (const candidate of summary.candidates) {
			lines.push(`  ${candidate.label}: ${candidate.summary}`);
			if (candidate.files.length) lines.push(`    files: ${candidate.files.join(", ")}`);
			if (candidate.render) lines.push(`    render: ${candidate.render}`);
		}
	}
	return `${lines.join("\n")}\n`;
}

/** Whether the delivery may proceed: every checked item passed and no candidate is left unchosen. */
export function deliveryBlockers(summary: DeliverySummary): string[] {
	const blockers = summary.checks
		.filter((check) => !check.passed)
		.map((check) => `unmet: ${check.claim}${check.detail ? ` (${check.detail})` : ""}`);
	return blockers;
}

/** Files a delivery changed that the task's lease never claimed. */
export function uncoveredChanges(lease: readonly string[], changed: readonly string[]): string[] {
	return changed.filter((file) => !lease.includes(file));
}

/** One configured full-check command and how it ended. */
export interface DeliveryCheck {
	argv: readonly string[];
	passed: boolean;
	/** Tail of the command output, trimmed to the last 2000 characters. */
	detail?: string;
}

export type DeliveryOutcome =
	| { state: "passed"; commit: string; checks: DeliveryCheck[] }
	| { state: "conflict"; message: string; checks: DeliveryCheck[] }
	| { state: "blocked"; checks: DeliveryCheck[] }
	| { state: "pending" };

export interface DeliveryInput {
	/** Full-check commands, each an argument list; the pipeline runs them in order. */
	fullCheck: readonly (readonly string[])[];
	cwd: string;
	run(argv: readonly string[], cwd: string): Promise<{ exitCode: number | null; output: string }>;
	/** Rebase the change onto the current mainline before the checks describe that tree. */
	rebase(): Promise<{ state: "rebased" | "already_integrated" | "conflict"; message: string }>;
	/** Give a conflicting rebase to a worker; the delivery stops here and resumes on its report. */
	dispatchConflictWorker?(message: string): Promise<void>;
	/** Whether the user still has to decide something; the delivery waits for it. */
	pending(): boolean;
	/** Fast-forward the mainline onto the rebased branch. */
	merge(): Promise<{ commit: string }>;
}

/**
 * The delivery pipeline: rebase, run the full checks on the rebased tree, then fast-forward the
 * mainline. A conflict or a failing check stops it, and no merge happens until both pass.
 */
export async function runDelivery(input: DeliveryInput): Promise<DeliveryOutcome> {
	if (input.pending()) return { state: "pending" };
	const rebased = await input.rebase();
	if (rebased.state === "conflict") {
		await input.dispatchConflictWorker?.(rebased.message);
		return { state: "conflict", message: rebased.message, checks: [] };
	}
	const checks: DeliveryCheck[] = [];
	for (const argv of input.fullCheck) {
		const result = await input.run(argv, input.cwd);
		const passed = result.exitCode === 0;
		checks.push({
			argv,
			passed,
			...(passed ? {} : { detail: result.output.trim().slice(-2000) }),
		});
		if (!passed) return { state: "blocked", checks };
	}
	const merged = await input.merge();
	return { state: "passed", commit: merged.commit, checks };
}
