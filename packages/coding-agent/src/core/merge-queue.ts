/** Lands checked pull requests on the mainline, one rebase at a time. */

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
	return {
		candidates() {
			return store.listPullRequests().map((pullRequest) => ({
				pullRequestId: pullRequest.id,
				taskId: pullRequest.taskId,
				priority: store.requireTask(pullRequest.taskId).priority,
				checkedAt: pullRequest.checkedAt,
				state: pullRequest.state,
			}));
		},
		async land(pullRequestId) {
			const pullRequest = store.requirePullRequest(pullRequestId);
			const admission = canLand({
				pullRequestId: pullRequest.id,
				taskId: pullRequest.taskId,
				priority: store.requireTask(pullRequest.taskId).priority,
				checkedAt: pullRequest.checkedAt,
				state: pullRequest.state,
			});
			if (!admission.admitted) throw new Error(admission.reason);
			store.updatePullRequest(pullRequestId, { state: "merging" });
			const integrated = await worktrees.integrate(pullRequest.worktreeId, mainlineId);
			if (integrated.state === "conflict") {
				store.updatePullRequest(pullRequestId, { state: "checked" });
				throw new Error(integrated.message);
			}
			if ((options.fullCheck?.length ?? 0) > 0 && options.run && options.cwdOf) {
				const cwd = await options.cwdOf(mainlineId);
				for (const argv of options.fullCheck ?? []) {
					const result = await options.run(argv, cwd);
					if (result.exitCode === 0) continue;
					// The tree has to be checked again after the fix, so this check does not count.
					store.updatePullRequest(pullRequestId, { state: "checked", checkedAt: 0 });
					const detail = result.output.trim().slice(-2000);
					throw new Error(`Full check failed: ${argv.join(" ")}${detail ? `\n${detail}` : ""}`);
				}
			}
			store.updatePullRequest(pullRequestId, { state: "merged" });
			// The mainline moved, so every other check now describes an older tree.
			for (const other of store.listPullRequests()) {
				if (other.id !== pullRequestId && other.state === "checked") {
					store.updatePullRequest(other.id, { checkedAt: 0 });
				}
			}
			return { commit: await worktrees.headCommit(mainlineId) };
		},
	};
}
