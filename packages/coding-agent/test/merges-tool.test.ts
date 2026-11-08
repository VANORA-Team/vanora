import { describe, expect, it } from "vitest";
import type { MergeCandidate } from "../src/core/merges.ts";
import { createOrchestratorMergesTool, type MergeQueue } from "../src/core/tools/merges.ts";

function queue(candidates: MergeCandidate[]) {
	const landed: string[] = [];
	const value: MergeQueue = {
		candidates: () => candidates,
		land: async (pullRequestId) => {
			landed.push(pullRequestId);
			return { commit: `commit-${pullRequestId}` };
		},
	};
	return { value, landed };
}

const checked: MergeCandidate = { pullRequestId: "pr1", taskId: "t1", priority: 0, checkedAt: 1, state: "checked" };

describe("orchestrator_merges", () => {
	it("lists what may land", async () => {
		const { value } = queue([checked, { ...checked, pullRequestId: "unchecked", checkedAt: 0 }]);
		const tool = createOrchestratorMergesTool(value);
		const result = (await tool.execute("call", { action: "list" }, undefined, undefined, undefined as never)) as {
			details: { items: MergeCandidate[] };
		};
		expect(result.details.items.map((item) => item.pullRequestId)).toEqual(["pr1"]);
	});

	it("lands a checked pull request", async () => {
		const { value, landed } = queue([checked]);
		const tool = createOrchestratorMergesTool(value);
		const result = (await tool.execute(
			"call",
			{ action: "approve", pullRequestId: "pr1" },
			undefined,
			undefined,
			undefined as never,
		)) as { details: { commit: string } };
		expect(result.details.commit).toBe("commit-pr1");
		expect(landed).toEqual(["pr1"]);
	});

	it("refuses an unchecked pull request and one that does not exist", async () => {
		const { value, landed } = queue([{ ...checked, checkedAt: 0 }]);
		const tool = createOrchestratorMergesTool(value);
		await expect(
			tool.execute("call", { action: "approve", pullRequestId: "pr1" }, undefined, undefined, undefined as never),
		).rejects.toThrow("Not checked");
		await expect(
			tool.execute("call", { action: "approve", pullRequestId: "nope" }, undefined, undefined, undefined as never),
		).rejects.toThrow("Unknown pull request");
		expect(landed).toEqual([]);
	});
});
