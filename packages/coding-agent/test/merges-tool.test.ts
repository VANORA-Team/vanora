import { describe, expect, it } from "vitest";
import type { MergeCandidate } from "../src/core/merges.ts";
import { TaskStore } from "../src/core/task-store.ts";
import { createOrchestratorMergesTool, type MergeQueue } from "../src/core/tools/merges.ts";

function queue(candidates: MergeCandidate[]) {
	const landed: string[] = [];
	const requested: string[] = [];
	const rebased: string[] = [];
	const value: MergeQueue = {
		candidates: () => candidates,
		request: async (landingId) => {
			requested.push(landingId);
		},
		rebase: async (landingId) => {
			rebased.push(landingId);
			return { state: "rebased", message: "rebased" } as const;
		},
		land: async (landingId) => {
			landed.push(landingId);
			return { commit: `commit-${landingId}` };
		},
	};
	return { value, landed, requested, rebased };
}

/** A task with one checked landing; the user has not admitted it to the merge flow yet. */
function storeWithLanding(state: "checked" | "requested" | "rebased" = "checked") {
	const store = new TaskStore();
	const request = store.addRequest("导出功能");
	const task = store.addTask({ requestId: request.id, title: "导出" });
	const landing = store.addLanding({ taskId: task.id, worktreeId: task.worktreeId ?? "wt1" });
	store.updateLanding(landing.id, {
		state,
		...(state === "checked" ? { checkedAt: 1 } : {}),
		...(state === "requested" ? { requestedAt: 2 } : {}),
	});
	return { store, task, landing };
}

const checked: MergeCandidate = { landingId: "pr1", taskId: "t1", priority: 0, checkedAt: 1, state: "checked" };

describe("orchestrator_merges", () => {
	it("lists what may land", async () => {
		const { value } = queue([checked, { ...checked, landingId: "unchecked", checkedAt: 0 }]);
		const tool = createOrchestratorMergesTool(value, new TaskStore());
		const result = (await tool.execute("call", { action: "list" }, undefined, undefined, undefined as never)) as {
			details: { items: MergeCandidate[] };
		};
		expect(result.details.items.map((item) => item.landingId)).toEqual(["pr1"]);
	});

	it("asks the user to admit a checked branch instead of executing", async () => {
		const { value, requested, landed } = queue([checked]);
		const { store, landing } = storeWithLanding();
		const tool = createOrchestratorMergesTool(value, store);
		const result = (await tool.execute(
			"call",
			{ action: "approve", landingId: landing.id },
			undefined,
			undefined,
			undefined as never,
		)) as { details: { gate: string; pendingId: string } };
		expect(result.details.gate).toBe("landing_request");
		// The tool raises the decision; the queue does not move until the user answers it.
		expect(requested).toEqual([]);
		expect(landed).toEqual([]);
		const pending = store.openPending().find((item) => item.id === result.details.pendingId);
		expect(pending).toMatchObject({ kind: "landing_request", landingId: landing.id, blocking: "task" });
	});

	it("asks the user to land a branch the flow already re-checked", async () => {
		const { value, landed } = queue([checked]);
		const { store, landing } = storeWithLanding();
		store.updateLanding(landing.id, { requestedAt: Date.now() });
		const tool = createOrchestratorMergesTool(value, store);
		const result = (await tool.execute(
			"call",
			{ action: "approve", landingId: landing.id },
			undefined,
			undefined,
			undefined as never,
		)) as { details: { gate: string; pendingId: string } };
		expect(result.details.gate).toBe("landing_land");
		expect(landed).toEqual([]);
		const pending = store.openPending().find((item) => item.id === result.details.pendingId);
		expect(pending).toMatchObject({ kind: "landing_land", landingId: landing.id });
	});

	it("refuses a second approval while one already waits", async () => {
		const { value } = queue([checked]);
		const { store, landing } = storeWithLanding();
		const tool = createOrchestratorMergesTool(value, store);
		await tool.execute(
			"call",
			{ action: "approve", landingId: landing.id },
			undefined,
			undefined,
			undefined as never,
		);
		await expect(
			tool.execute("call", { action: "approve", landingId: landing.id }, undefined, undefined, undefined as never),
		).rejects.toThrow("already waiting");
	});

	it("refuses an unchecked branch and one that does not exist", async () => {
		const { value, requested, landed } = queue([checked]);
		const { store, landing } = storeWithLanding();
		store.updateLanding(landing.id, { checkedAt: 0 });
		const tool = createOrchestratorMergesTool(value, store);
		await expect(
			tool.execute("call", { action: "approve", landingId: landing.id }, undefined, undefined, undefined as never),
		).rejects.toThrow("Not checked");
		await expect(
			tool.execute("call", { action: "approve", landingId: "nope" }, undefined, undefined, undefined as never),
		).rejects.toThrow("Unknown branch");
		expect(requested).toEqual([]);
		expect(landed).toEqual([]);
	});

	it("refuses to ask again while the branch still waits for its rebase", async () => {
		const { value } = queue([checked]);
		const { store, landing } = storeWithLanding("requested");
		const tool = createOrchestratorMergesTool(value, store);
		await expect(
			tool.execute("call", { action: "approve", landingId: landing.id }, undefined, undefined, undefined as never),
		).rejects.toThrow("not rebased yet");
	});
});
