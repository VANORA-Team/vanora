/** Pull requests waiting to land on the mainline, and the rules for landing them. */
export type MergeState = "checked" | "merging" | "merged";

export interface MergeCandidate {
	pullRequestId: string;
	taskId: string;
	/** Higher lands first. */
	priority: number;
	/** When its check on the rebased tree finished; 0 while unchecked. */
	checkedAt: number;
	state: MergeState;
}

/** Landing order: task priority first, then whoever finished checking earlier. */
export function mergeOrder(candidates: readonly MergeCandidate[]): MergeCandidate[] {
	return [...candidates]
		.filter((candidate) => candidate.state === "checked" && candidate.checkedAt > 0)
		.sort(
			(a, b) =>
				b.priority - a.priority || a.checkedAt - b.checkedAt || a.pullRequestId.localeCompare(b.pullRequestId),
		);
}

/** Whether this pull request may land now, and why not when it may not. */
export function canLand(candidate: MergeCandidate | undefined): { admitted: boolean; reason?: string } {
	if (!candidate) return { admitted: false, reason: "Unknown pull request" };
	if (candidate.state === "merged") return { admitted: false, reason: "Already merged" };
	if (candidate.state === "merging") return { admitted: false, reason: "Already landing" };
	if (candidate.checkedAt === 0) return { admitted: false, reason: "Not checked on the current mainline yet" };
	return { admitted: true };
}
