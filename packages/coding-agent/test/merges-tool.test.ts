import { describe, expect, it } from "vitest";
import type { MergeCandidate } from "../src/core/merges.ts";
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

const checked: MergeCandidate = { landingId: "pr1", taskId: "t1", priority: 0, checkedAt: 1, state: "checked" };

describe("orchestrator_merges", () => {
	it("lists what may land", async () => {
		const { value } = queue([checked, { ...checked, landingId: "unchecked", checkedAt: 0 }]);
		const tool = createOrchestratorMergesTool(value);
		const result = (await tool.execute("call", { action: "list" }, undefined, undefined, undefined as never)) as {
			details: { items: MergeCandidate[] };
		};
		expect(result.details.items.map((item) => item.landingId)).toEqual(["pr1"]);
	});

	it("lands a checked branch", async () => {
		const { value, landed } = queue([checked]);
		const tool = createOrchestratorMergesTool(value);
		const result = (await tool.execute(
			"call",
			{ action: "approve", landingId: "pr1" },
			undefined,
			undefined,
			undefined as never,
		)) as { details: { commit: string } };
		expect(result.details.commit).toBe("commit-pr1");
		expect(landed).toEqual(["pr1"]);
	});

	it("refuses an unchecked branch and one that does not exist", async () => {
		const { value, landed } = queue([{ ...checked, checkedAt: 0 }]);
		const tool = createOrchestratorMergesTool(value);
		await expect(
			tool.execute("call", { action: "approve", landingId: "pr1" }, undefined, undefined, undefined as never),
		).rejects.toThrow("Not checked");
		await expect(
			tool.execute("call", { action: "approve", landingId: "nope" }, undefined, undefined, undefined as never),
		).rejects.toThrow("Unknown branch");
		expect(landed).toEqual([]);
	});

	it("admits a reviewed branch and then moves it onto the mainline", async () => {
		const admitted: MergeCandidate = { ...checked, state: "requested" };
		const { value, requested, rebased } = queue([checked]);
		const tool = createOrchestratorMergesTool(value);

		await tool.execute(
			"call",
			{ action: "approve", landingId: "pr1", gate: "request" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(requested).toEqual(["pr1"]);

		(value.candidates as () => MergeCandidate[]) = () => [admitted];
		await tool.execute(
			"call",
			{ action: "approve", landingId: "pr1", gate: "rebase" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(rebased).toEqual(["pr1"]);
	});

	it("refuses to land a branch that was only rebased", async () => {
		const { value, landed } = queue([{ ...checked, state: "rebased" }]);
		const tool = createOrchestratorMergesTool(value);
		await expect(
			tool.execute(
				"call",
				{ action: "approve", landingId: "pr1", gate: "land" },
				undefined,
				undefined,
				undefined as never,
			),
		).rejects.toThrow(/needs a review/);
		expect(landed).toEqual([]);
	});
});
