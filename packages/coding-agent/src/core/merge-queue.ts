/** Lands checked branchs on the mainline, one rebase at a time. */

import { canLand } from "./merges.ts";
import type { TaskStore } from "./task-store.ts";
import type { MergeQueue } from "./tools/merges.ts";

/** The worktree operations landing needs; the real WorktreeManager satisfies it. */
export interface MergeWorktrees {
	integrate(
		sourceId: string,
		targetId: string,
	): Promise<{ state: "rebased" | "already_integrated" | "conflict"; message: string }>;
	headCommit(id: string): Promise<string>;
}

export function createMergeQueue(options: {
	store: TaskStore;
	/** Every store holding landings; a lead keeps its own tree. */
	stores?: () => readonly TaskStore[];
	worktrees: MergeWorktrees;
	/** The worktree holding the mainline branch. */
	mainlineId: string;
	/** Full-check commands run on the rebased mainline before it moves; empty disables the gate. */
	fullCheck?: readonly (readonly string[])[];
	run?: (argv: readonly string[], cwd: string) => Promise<{ exitCode: number | null; output: string }>;
	cwdOf?: (worktreeId: string) => Promise<string>;
}): MergeQueue {
	if ((options.fullCheck?.length ?? 0) > 0 && (!options.run || !options.cwdOf)) {
		throw new Error("A merge queue with full checks needs a command runner and a worktree path resolver");
	}
	const { store, worktrees, mainlineId } = options;
	const stores = () => options.stores?.() ?? [store];
	/** The store that owns a landing; leads keep their own. */
	const ownerOf = (landingId: string): TaskStore | undefined => {
		for (const candidate of stores()) {
			if (candidate.listLandings().some((landing) => landing.id === landingId)) return candidate;
		}
		return undefined;
	};
	return {
		async request(landingId) {
			const owner = ownerOf(landingId);
			if (!owner) throw new Error(`Unknown branch: ${landingId}`);
			owner.updateLanding(landingId, { state: "requested" });
		},
		async rebase(landingId) {
			const owner = ownerOf(landingId);
			if (!owner) throw new Error(`Unknown branch: ${landingId}`);
			const landing = owner.requireLanding(landingId);
			// Bring the mainline's new commits into the branch. The mainline itself does not move, so a
			// slow review never blocks it.
			const integrated = await worktrees.integrate(mainlineId, landing.worktreeId);
			if (integrated.state === "conflict") throw new Error(integrated.message);
			// The tree moved, so the previous review no longer describes it.
			owner.updateLanding(landingId, {
				state: "rebased",
				checkedAt: 0,
			});
			return { state: integrated.state, message: integrated.message };
		},
		candidates() {
			return stores().flatMap((owner) =>
				owner.listLandings().map((landing) => ({
					landingId: landing.id,
					taskId: landing.taskId,
					priority: owner.requireTask(landing.taskId).priority,
					checkedAt: landing.checkedAt,
					state: landing.state,
				})),
			);
		},
		async land(landingId) {
			const owner = ownerOf(landingId);
			if (!owner) throw new Error(`Unknown branch: ${landingId}`);
			const landing = owner.requireLanding(landingId);
			const admission = canLand({
				landingId: landing.id,
				taskId: landing.taskId,
				priority: owner.requireTask(landing.taskId).priority,
				checkedAt: landing.checkedAt,
				state: landing.state,
			});
			if (!admission.admitted) throw new Error(admission.reason);
			owner.updateLanding(landingId, { state: "merging" });
			// The branch already carries the mainline, so this move is a fast-forward.
			const integrated = await worktrees.integrate(landing.worktreeId, mainlineId);
			if (integrated.state === "conflict") {
				// The branch no longer matches what was reviewed, so it goes back for another pass.
				owner.updateLanding(landingId, { state: "rebased", checkedAt: 0 });
				throw new Error(integrated.message);
			}
			if ((options.fullCheck?.length ?? 0) > 0 && options.run && options.cwdOf) {
				const cwd = await options.cwdOf(mainlineId);
				for (const argv of options.fullCheck ?? []) {
					const result = await options.run(argv, cwd);
					if (result.exitCode === 0) continue;
					// The tree has to be checked again after the fix, so this check does not count.
					owner.updateLanding(landingId, { state: "checked", checkedAt: 0 });
					const detail = result.output.trim().slice(-2000);
					throw new Error(`Full check failed: ${argv.join(" ")}${detail ? `\n${detail}` : ""}`);
				}
			}
			owner.updateLanding(landingId, { state: "merged" });
			// The mainline moved, so every other check now describes an older tree.
			for (const other of stores()) {
				for (const landing of other.listLandings()) {
					if (landing.id !== landingId && landing.state === "checked") {
						other.updateLanding(landing.id, { checkedAt: 0 });
					}
				}
			}
			return { commit: await worktrees.headCommit(mainlineId) };
		},
	};
}
