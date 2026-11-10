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
	/** Ends a half-done rebase in the worktree; optional so test queues need not fake it. */
	abortRebase?(worktreeId: string): Promise<void>;
}

export function createMergeQueue(options: {
	store: TaskStore;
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
	const { store } = options;
	const { worktrees, mainlineId } = options;
	return {
		async request(landingId) {
			store.updateLanding(landingId, { state: "requested", requestedAt: Date.now() });
		},
		async rebase(landingId) {
			const landing = store.requireLanding(landingId);
			// Bring the mainline's new commits into the branch. The mainline itself does not move, so a
			// slow review never blocks it.
			const integrated = await worktrees.integrate(mainlineId, landing.worktreeId);
			if (integrated.state === "conflict") throw new Error(integrated.message);
			// The tree moved, so the previous review no longer describes it.
			store.updateLanding(landingId, {
				state: "rebased",
				checkedAt: 0,
			});
			return { state: integrated.state, message: integrated.message };
		},
		candidates() {
			return store.listLandings().map((landing) => ({
				landingId: landing.id,
				taskId: landing.taskId,
				priority: store.requireTask(landing.taskId).priority,
				checkedAt: landing.checkedAt,
				state: landing.state,
			}));
		},
		async land(landingId) {
			const landing = store.requireLanding(landingId);
			const admission = canLand({
				landingId: landing.id,
				taskId: landing.taskId,
				priority: store.requireTask(landing.taskId).priority,
				checkedAt: landing.checkedAt,
				state: landing.state,
			});
			if (!admission.admitted) throw new Error(admission.reason);
			store.updateLanding(landingId, { state: "merging" });
			try {
				// The branch already carries the mainline, so this move is a fast-forward.
				const integrated = await worktrees.integrate(landing.worktreeId, mainlineId);
				if (integrated.state === "conflict") {
					// The mainline moved past the branch since admission. Drop the half-done rebase,
					// retreat past both gates, and let the next cycle redo the whole admit flow.
					await worktrees.abortRebase?.(mainlineId);
					store.updateLanding(landingId, { state: "checked", checkedAt: 0, requestedAt: 0 });
					throw new Error(integrated.message);
				}
				if ((options.fullCheck?.length ?? 0) > 0 && options.run && options.cwdOf) {
					const cwd = await options.cwdOf(mainlineId);
					for (const argv of options.fullCheck ?? []) {
						const result = await options.run(argv, cwd);
						if (result.exitCode === 0) continue;
						// The tree has to be checked again after the fix, so this check does not count;
						// the stale approval does not survive either — the next answer re-raises gate one.
						store.updateLanding(landingId, { state: "checked", checkedAt: 0, requestedAt: 0 });
						const detail = result.output.trim().slice(-2000);
						throw new Error(`Full check failed: ${argv.join(" ")}${detail ? `\n${detail}` : ""}`);
					}
				}
				store.updateLanding(landingId, { state: "merged" });
				// The mainline moved, so every other check now describes an older tree.
				for (const other of store.listLandings()) {
					if (other.id !== landingId && other.state === "checked") {
						store.updateLanding(other.id, { checkedAt: 0 });
					}
				}
				return { commit: await worktrees.headCommit(mainlineId) };
			} catch (error) {
				// Only the handled retreats above change the tree; any other failure leaves the
				// mainline as it was. Without this the landing would sit in "merging" forever,
				// un-completable and un-deletable; since the fast-forward is idempotent the
				// next attempt picks up where this one stopped.
				const failed = store.requireLanding(landingId);
				if (failed.state === "merging") store.updateLanding(landingId, { state: "checked" });
				throw error;
			}
		},
	};
}
