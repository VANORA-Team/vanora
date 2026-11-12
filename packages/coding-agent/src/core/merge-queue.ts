/** Lands checked branchs on the mainline, one rebase at a time. */

import { canLand, canRequest, type MergeCandidate } from "./merges.ts";
import type { TaskStore } from "./task-store.ts";
import type { PendingItem } from "./task-tree.ts";

/** What rebasing an admitted branch onto the mainline did. */
export type RebaseOutcome =
	| { state: "rebased" | "already_integrated"; message: string }
	| { state: "conflict"; message: string; conflicts: string[] };

export interface MergeQueue {
	candidates(): MergeCandidate[];
	/** First gate: admit the branch to the landing flow. */
	request(landingId: string): Promise<void>;
	/**
	 * Rebase the admitted branch onto the current mainline; it then needs its own review. A rebase
	 * that conflicts never stays half-done: it is aborted and the branch's changes are laid onto the
	 * mainline as plain edits. When they apply cleanly the harness commits them and the branch counts
	 * as rebased; otherwise the conflicted files keep their markers, uncommitted, and the landing
	 * retreats past the first gate.
	 */
	rebase(landingId: string): Promise<RebaseOutcome>;
	/** Second gate: land a branch reviewed on the current mainline; returns the new commit. */
	land(landingId: string): Promise<{ commit: string }>;
}

/** The candidate view of one landing, as the ordering and gate rules read it. */
export function landingCandidate(store: TaskStore, landingId: string): MergeCandidate {
	const landing = store.requireLanding(landingId);
	return {
		landingId: landing.id,
		taskId: landing.taskId,
		priority: store.requireTask(landing.taskId).priority,
		checkedAt: landing.checkedAt,
		state: landing.state,
	};
}

/**
 * Ask the user to approve a landing's next gate; nothing executes until they answer. Which gate
 * follows is decided by the landing, not the caller: a branch the user never admitted asks for
 * `landing_request`, a branch that re-checked after its rebase asks for `landing_land`.
 */
export function raiseLandingApproval(store: TaskStore, landingId: string): PendingItem {
	const landing = store.requireLanding(landingId);
	for (const open of store.openPending()) {
		if (open.landingId === landingId && (open.kind === "landing_request" || open.kind === "landing_land"))
			throw new Error(`Landing ${landingId} is already waiting for the user's approval`);
	}
	const kind = landing.requestedAt ? "landing_land" : "landing_request";
	const candidate = landingCandidate(store, landingId);
	const admission = kind === "landing_request" ? canRequest(candidate) : canLand(candidate);
	if (!admission.admitted) throw new Error(admission.reason);
	const task = store.requireTask(landing.taskId);
	return store.addPending({
		taskId: landing.taskId,
		category: "acceptance",
		kind,
		landingId: landing.id,
		question:
			kind === "landing_request"
				? `第一道合并闸门：批准把任务「${task.title}」的分支（landing ${landing.id}）纳入合并流程？批准后会自动 rebase 并派 reviewer 复查。`
				: `第二道合并闸门：任务「${task.title}」的分支（landing ${landing.id}）复查已通过，批准合并进主线？`,
		options: [
			{
				id: "o1",
				label: "批准",
				effect:
					kind === "landing_request" ? "rebase 主线到分支并派 reviewer 复查改动部分" : "快进合入主线，任务完成",
			},
			{ id: "o2", label: "修改", effect: "退回 lead，按你的回答修改后重新请求" },
		],
		blocking: "task",
		blocksWhat: ["合入主线"],
	});
}

/**
 * Recover a rebase that conflicted: end the half-done rebase and lay the branch's own changes
 * onto `ontoSha` as plain edits. When they apply cleanly the harness commits them under
 * `commitTitle` (a task title or fallback) and the branch counts as rebased; otherwise the
 * conflicted files keep their markers, uncommitted, for a worker to resolve.
 */
export async function reapplyConflictedBranch(
	worktrees: Pick<MergeWorktrees, "abortRebase" | "reapplyOnto" | "commitAll">,
	worktreeId: string,
	ontoSha: string,
	commitTitle?: string,
): Promise<{ state: "rebased" | "conflict"; conflicts: string[]; message: string }> {
	await worktrees.abortRebase(worktreeId);
	const { conflicts } = await worktrees.reapplyOnto(worktreeId, ontoSha);
	const onto = ontoSha.slice(0, 12);
	if (conflicts.length === 0) {
		const title = (commitTitle ?? "branch").split("\n")[0]!.trim();
		await worktrees.commitAll(
			worktreeId,
			`chore(task): reapply ${title.length > 60 ? `${title.slice(0, 59)}…` : title} onto ${onto}\n\nThe rebase onto the mainline conflicted commit by commit; the branch's combined change applied cleanly.`,
		);
		return { state: "rebased", conflicts: [], message: `Reapplied the branch's changes onto ${onto} as one commit` };
	}
	return {
		state: "conflict",
		conflicts,
		message: `The branch's changes were laid onto ${onto} as uncommitted edits; conflict markers remain in ${conflicts.join(", ")}`,
	};
}

/** The worktree operations landing needs; the real WorktreeManager satisfies it. */
export interface MergeWorktrees {
	integrate(
		sourceId: string,
		targetId: string,
	): Promise<{
		state: "rebased" | "already_integrated" | "conflict";
		/** The source commit the target now contains. */
		sourceSha: string;
		message: string;
	}>;
	headCommit(id: string): Promise<string>;
	/** Ends a half-done rebase in the worktree. */
	abortRebase(worktreeId: string): Promise<void>;
	/** Lays the worktree branch's own changes onto `ontoSha` as uncommitted edits; returns the conflicted paths. */
	reapplyOnto(worktreeId: string, ontoSha: string): Promise<{ conflicts: string[] }>;
	/** Commits every change in the worktree on its branch; undefined when nothing changed. */
	commitAll(worktreeId: string, message: string): Promise<string | undefined>;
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
			if (integrated.state === "conflict") {
				// No agent may run `git rebase`, so a rebase left in progress could only be finished by
				// hand, and a commit made inside it would land on a detached HEAD. Drop it, and lay the
				// branch's changes onto the mainline as plain edits instead.
				const outcome = await reapplyConflictedBranch(
					worktrees,
					landing.worktreeId,
					integrated.sourceSha,
					store.requireTask(landing.taskId).title,
				);
				if (outcome.state === "rebased") {
					store.updateLanding(landingId, { state: "rebased", checkedAt: 0, baseSha: integrated.sourceSha });
					return { state: "rebased", message: outcome.message };
				}
				// The branch now sits on the mainline with its conflicts uncommitted; the approval was for
				// a tree that no longer exists, so the landing retreats past the first gate.
				store.updateLanding(landingId, {
					state: "checked",
					checkedAt: 0,
					requestedAt: 0,
					baseSha: integrated.sourceSha,
				});
				return { state: "conflict", conflicts: outcome.conflicts, message: outcome.message };
			}
			// The tree moved, so the previous review no longer describes it; the branch now sits on
			// the mainline commit it was rebased onto.
			store.updateLanding(landingId, {
				state: "rebased",
				checkedAt: 0,
				baseSha: integrated.sourceSha,
			});
			return { state: integrated.state, message: integrated.message };
		},
		candidates() {
			return store.listLandings().map((landing) => landingCandidate(store, landing.id));
		},
		async land(landingId) {
			const landing = store.requireLanding(landingId);
			const admission = canLand(landingCandidate(store, landingId));
			if (!admission.admitted) throw new Error(admission.reason);
			store.updateLanding(landingId, { state: "merging" });
			try {
				// The branch already carries the mainline, so this move is a fast-forward.
				const integrated = await worktrees.integrate(landing.worktreeId, mainlineId);
				if (integrated.state === "conflict") {
					// The mainline moved past the branch since admission. Drop the half-done rebase,
					// retreat past both gates, and let the next cycle redo the whole admit flow.
					await worktrees.abortRebase(mainlineId);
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
