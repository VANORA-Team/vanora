/** Branches waiting to land on the mainline, and the rules for landing them. */
/**
 * Where a branch stands: reviewed in place, admitted to land, rebased onto the mainline, checked
 * again on that tree, landing, landed. The two human gates are `requested` and `landed`.
 */
export type MergeState = "checked" | "requested" | "rebased" | "merging" | "merged";

export interface MergeCandidate {
	landingId: string;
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
		.sort((a, b) => b.priority - a.priority || a.checkedAt - b.checkedAt || a.landingId.localeCompare(b.landingId));
}

/** Whether this branch may land now, and why not when it may not. */
export function canLand(candidate: MergeCandidate | undefined): { admitted: boolean; reason?: string } {
	if (!candidate) return { admitted: false, reason: "Unknown branch" };
	if (candidate.state === "merged") return { admitted: false, reason: "Already landed" };
	if (candidate.state === "merging") return { admitted: false, reason: "Already landing" };
	if (candidate.state === "requested") return { admitted: false, reason: "Approved to land but not rebased yet" };
	if (candidate.state === "rebased")
		return { admitted: false, reason: "Rebased; it needs a review on the new mainline before landing" };
	if (candidate.checkedAt === 0) return { admitted: false, reason: "Not checked on the current mainline yet" };
	return { admitted: true };
}

/** The first gate: the user agrees to enter the landing flow for this branch. */
export function canRequest(candidate: MergeCandidate | undefined): { admitted: boolean; reason?: string } {
	if (!candidate) return { admitted: false, reason: "Unknown branch" };
	if (candidate.state === "merged") return { admitted: false, reason: "Already landed" };
	if (candidate.state !== "checked")
		return { admitted: false, reason: `Not reviewed in place; it is ${candidate.state}` };
	if (candidate.checkedAt === 0) return { admitted: false, reason: "Not checked yet" };
	return { admitted: true };
}

/** Moving to the mainline requires the first gate; the result still needs its own review. */
export function canRebase(candidate: MergeCandidate | undefined): { admitted: boolean; reason?: string } {
	if (!candidate) return { admitted: false, reason: "Unknown branch" };
	if (candidate.state === "merged") return { admitted: false, reason: "Already landed" };
	if (candidate.state !== "requested") return { admitted: false, reason: "Not approved to land yet" };
	return { admitted: true };
}
