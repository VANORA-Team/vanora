import { describe, expect, it } from "vitest";
import { createMergeQueue } from "../src/core/merge-queue.ts";
import { TaskStore } from "../src/core/task-store.ts";

function setup() {
	const store = new TaskStore();
	const request = store.addRequest("land two changes");
	const task = store.addTask({ requestId: request.id, title: "骨架" });
	const first = store.addPullRequest({ taskId: task.id, worktreeId: "root" });
	const second = store.addPullRequest({ taskId: task.id, worktreeId: "feature" });
	store.updatePullRequest(first.id, { checkedAt: 10 });
	store.updatePullRequest(second.id, { checkedAt: 20 });
	const calls: string[] = [];
	const queue = createMergeQueue({
		store,
		mainlineId: "root",
		worktrees: {
			async integrate(sourceId, targetId) {
				calls.push(`${sourceId}->${targetId}`);
				return { state: "rebased", message: "rebased" };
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
		expect(queue.candidates().map((candidate) => candidate.pullRequestId)).toEqual([first.id, second.id]);
	});

	it("lands the branch and reports the new mainline commit", async () => {
		const { queue, first, calls } = setup();
		expect(await queue.land(first.id)).toEqual({ commit: "abc123" });
		expect(calls).toEqual(["root->root"]);
	});

	it("requires every other check to be redone once the mainline moves", async () => {
		const { store, queue, first, second } = setup();
		await queue.land(first.id);
		expect(store.requirePullRequest(second.id).checkedAt).toBe(0);
	});

	it("refuses to land a pull request that was never checked", async () => {
		const { store, queue, second } = setup();
		store.updatePullRequest(second.id, { checkedAt: 0 });
		await expect(queue.land(second.id)).rejects.toThrow(/Not checked/);
	});

	it("keeps the pull request checked when the rebase conflicts", async () => {
		const { store, first } = setup();
		const queue = createMergeQueue({
			store,
			mainlineId: "root",
			worktrees: {
				async integrate() {
					return { state: "conflict", message: "Rebase conflict in main: a.ts" };
				},
				async headCommit() {
					return "unused";
				},
			},
		});
		await expect(queue.land(first.id)).rejects.toThrow(/Rebase conflict/);
		expect(store.requirePullRequest(first.id).state).toBe("checked");
	});
});
