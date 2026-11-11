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
	/** The branch holding this variant, when the lead built it separately. */
	branch?: string;
	/** Every done item graded on this variant, like the main checks. */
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
			if (candidate.branch) lines.push(`    branch: ${candidate.branch}`);
			if (candidate.files.length) lines.push(`    files: ${candidate.files.join(", ")}`);
			for (const check of candidate.checked) {
				lines.push(
					`    ${check.passed ? "pass" : "FAIL"} ${check.claim}${check.detail ? ` — ${check.detail}` : ""}`,
				);
			}
			if (candidate.render) lines.push(`    render: ${candidate.render}`);
		}
	}
	return `${lines.join("\n")}\n`;
}

/** Files a delivery changed that the task's lease never claimed. */
export function uncoveredChanges(lease: readonly string[], changed: readonly string[]): string[] {
	return changed.filter((file) => !lease.includes(file));
}
