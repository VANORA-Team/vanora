import { describe, expect, it } from "vitest";
import { createMergeQueue } from "../src/core/merge-queue.ts";
import { TaskStore } from "../src/core/task-store.ts";

/** The worktree operations a test does not exercise; they must not be reached. */
const untouched = {
	async abortRebase(): Promise<void> {
		throw new Error("unexpected abortRebase");
	},
	async reapplyOnto(): Promise<{ conflicts: string[] }> {
		throw new Error("unexpected reapplyOnto");
	},
	async commitAll(): Promise<string | undefined> {
		throw new Error("unexpected commitAll");
	},
};

function setup() {
	const store = new TaskStore();
	const request = store.addRequest("land two changes");
	const task = store.addTask({ requestId: request.id, title: "骨架" });
	const first = store.addLanding({ taskId: task.id, worktreeId: "root" });
	const second = store.addLanding({ taskId: task.id, worktreeId: "feature" });
	store.updateLanding(first.id, { checkedAt: 10 });
	store.updateLanding(second.id, { checkedAt: 20 });
	const calls: string[] = [];
	const queue = createMergeQueue({
		store,
		mainlineId: "root",
		worktrees: {
			...untouched,
			async integrate(sourceId, targetId) {
				calls.push(`${sourceId}->${targetId}`);
				return { state: "rebased", sourceSha: "main-sha", message: "rebased" };
			},
			async headCommit() {
				return "abc123";
			},
		},
	});
	return { store, queue, first, second, calls };
}

describe("merge queue", () => {
	it("lists checked pull requests in landing order", () => {
		const { queue, first, second } = setup();
		expect(queue.candidates().map((candidate) => candidate.landingId)).toEqual([first.id, second.id]);
	});

	it("lands the branch and reports the new mainline commit", async () => {
		const { queue, first, calls } = setup();
		expect(await queue.land(first.id)).toEqual({ commit: "abc123" });
		expect(calls).toEqual(["root->root"]);
	});

	it("records the mainline commit a rebased branch sits on", async () => {
		const { store, queue, second } = setup();
		await queue.rebase(second.id);
		expect(store.requireLanding(second.id)).toMatchObject({ state: "rebased", baseSha: "main-sha" });
	});

	it("requires every other check to be redone once the mainline moves", async () => {
		const { store, queue, first, second } = setup();
		await queue.land(first.id);
		expect(store.requireLanding(second.id).checkedAt).toBe(0);
	});

	it("refuses to land a pull request that was never checked", async () => {
		const { store, queue, second } = setup();
		store.updateLanding(second.id, { checkedAt: 0 });
		await expect(queue.land(second.id)).rejects.toThrow(/Not checked/);
	});

	it("abandons a conflicted rebase and retreats past both gates", async () => {
		const { store, first } = setup();
		// The approval was recorded when the branch first entered the flow; the rebase and re-check
		// that followed kept it, and it must not survive a conflict.
		store.updateLanding(first.id, { requestedAt: 5 });
		const aborted: string[] = [];
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			worktrees: {
				...untouched,
				async integrate() {
					return { state: "conflict", sourceSha: "main-sha", message: "Rebase conflict in main: a.ts" };
				},
				async headCommit() {
					return "unused";
				},
				async abortRebase(id) {
					aborted.push(id);
				},
			},
		});
		await expect(queue.land(first.id)).rejects.toThrow(/Rebase conflict/);
		// The half-done rebase on the mainline is dropped, and the stale approval is gone so the
		// next cycle re-raises the user's gate instead of landing on its strength.
		expect(aborted).toEqual(["root"]);
		const retreated = store.requireLanding(first.id);
		expect(retreated.state).toBe("checked");
		expect(retreated.checkedAt).toBe(0);
		expect(retreated.requestedAt).toBe(0);
	});

	it("un-sticks a landing whose attempt fails outside the handled retreats", async () => {
		const { store, first } = setup();
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			worktrees: {
				...untouched,
				async integrate() {
					throw new Error("git exploded");
				},
				async headCommit() {
					return "abc123";
				},
			},
		});
		await expect(queue.land(first.id)).rejects.toThrow(/git exploded/);
		// The landing is back to checked with its check time intact, so the fast-forward can be
		// retried instead of leaving it stranded in "merging".
		expect(store.requireLanding(first.id).state).toBe("checked");
		expect(store.requireLanding(first.id).checkedAt).toBe(10);
	});

	it("runs the configured full checks on the rebased mainline", async () => {
		const { store, first } = setup();
		const ran: string[] = [];
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			fullCheck: [["npm", "run", "check"]],
			run: async (argv) => {
				ran.push(argv.join(" "));
				return { exitCode: 0, output: "" };
			},
			cwdOf: async () => "/repo",
			worktrees: {
				...untouched,
				async integrate() {
					return { state: "rebased", sourceSha: "main-sha", message: "rebased" };
				},
				async headCommit() {
					return "abc123";
				},
			},
		});
		expect(await queue.land(first.id)).toEqual({ commit: "abc123" });
		expect(ran).toEqual(["npm run check"]);
	});

	it("blocks the merge when a full check fails", async () => {
		const { store, first } = setup();
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			fullCheck: [["npm", "run", "check"]],
			run: async () => ({ exitCode: 1, output: "1 failing test" }),
			cwdOf: async () => "/repo",
			worktrees: {
				...untouched,
				async integrate() {
					return { state: "rebased", sourceSha: "main-sha", message: "rebased" };
				},
				async headCommit() {
					return "abc123";
				},
			},
		});
		await expect(queue.land(first.id)).rejects.toThrow(/Full check failed/);
		expect(store.requireLanding(first.id).state).toBe("checked");
		expect(store.requireLanding(first.id).checkedAt).toBe(0);
	});

	it("admits a branch, moves it onto the mainline and clears the old check", async () => {
		const { store, queue, first } = setup();
		await queue.request(first.id);
		expect(store.requireLanding(first.id).state).toBe("requested");

		await queue.rebase(first.id);
		const rebased = store.requireLanding(first.id);
		expect(rebased.state).toBe("rebased");
		expect(rebased.checkedAt).toBe(0);
	});

	it("refuses to land a branch that was not reviewed after its rebase", async () => {
		const { store, queue, first } = setup();
		await queue.request(first.id);
		await queue.rebase(first.id);
		await expect(queue.land(first.id)).rejects.toThrow(/needs a review/);
		store.updateLanding(first.id, { state: "checked", checkedAt: 30 });
		expect(await queue.land(first.id)).toEqual({ commit: "abc123" });
	});

	it("never leaves a conflicted rebase in the task worktree: it is aborted and the branch reapplied as edits", async () => {
		const { store, second } = setup();
		const calls: string[] = [];
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			worktrees: {
				...untouched,
				async integrate() {
					return { state: "conflict", sourceSha: "main-sha", message: "Rebase conflict in wt: a.ts" };
				},
				async headCommit() {
					return "unused";
				},
				async abortRebase(id) {
					calls.push(`abort ${id}`);
				},
				async reapplyOnto(id, onto) {
					calls.push(`reapply ${id} ${onto}`);
					return { conflicts: ["a.ts"] };
				},
			},
		});
		await queue.request(second.id);
		const outcome = await queue.rebase(second.id);
		expect(calls).toEqual(["abort feature", "reapply feature main-sha"]);
		expect(outcome).toMatchObject({ state: "conflict", conflicts: ["a.ts"] });
		// No `git rebase --continue` is asked of anyone: what is left are files with markers.
		expect(outcome.message).not.toContain("rebase --continue");
		expect(store.requireLanding(second.id)).toMatchObject({
			state: "checked",
			checkedAt: 0,
			requestedAt: 0,
			baseSha: "main-sha",
		});
	});

	it("commits a reapplied branch whose combined change applies cleanly and counts it as rebased", async () => {
		const { store, second } = setup();
		const committed: string[] = [];
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			worktrees: {
				...untouched,
				async integrate() {
					return { state: "conflict", sourceSha: "main-sha", message: "Rebase conflict in wt: a.ts" };
				},
				async headCommit() {
					return "unused";
				},
				async abortRebase() {},
				async reapplyOnto() {
					return { conflicts: [] };
				},
				async commitAll(id, message) {
					committed.push(`${id}: ${message.split("\n")[0]}`);
					return "new-sha";
				},
			},
		});
		await queue.request(second.id);
		expect(await queue.rebase(second.id)).toMatchObject({ state: "rebased" });
		expect(committed).toEqual(["feature: chore(task): reapply 骨架 onto main-sha"]);
		expect(store.requireLanding(second.id)).toMatchObject({ state: "rebased", checkedAt: 0, baseSha: "main-sha" });
	});
});
