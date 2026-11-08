import { describe, expect, it } from "vitest";
import { canLand, type MergeCandidate, mergeOrder } from "../src/core/merges.ts";

const candidate = (overrides: Partial<MergeCandidate> = {}): MergeCandidate => ({
	pullRequestId: "pr1",
	taskId: "t1",
	priority: 0,
	checkedAt: 1,
	state: "checked",
	...overrides,
});

describe("mergeOrder", () => {
	it("lands higher priority first, then earlier checks", () => {
		const order = mergeOrder([
			candidate({ pullRequestId: "late", checkedAt: 9 }),
			candidate({ pullRequestId: "urgent", priority: 5, checkedAt: 20 }),
			candidate({ pullRequestId: "early", checkedAt: 2 }),
		]);
		expect(order.map((item) => item.pullRequestId)).toEqual(["urgent", "early", "late"]);
	});

	it("skips pull requests that are not checked or already landed", () => {
		const order = mergeOrder([
			candidate({ pullRequestId: "unchecked", checkedAt: 0 }),
			candidate({ pullRequestId: "done", state: "merged" }),
			candidate({ pullRequestId: "ready" }),
		]);
		expect(order.map((item) => item.pullRequestId)).toEqual(["ready"]);
	});
});

describe("canLand", () => {
	it("refuses an unknown, unchecked, landing or landed pull request", () => {
		expect(canLand(undefined).reason).toBe("Unknown pull request");
		expect(canLand(candidate({ checkedAt: 0 })).reason).toContain("Not checked");
		expect(canLand(candidate({ state: "merging" })).reason).toBe("Already landing");
		expect(canLand(candidate({ state: "merged" })).reason).toBe("Already merged");
	});

	it("admits a checked pull request", () => {
		expect(canLand(candidate())).toEqual({ admitted: true });
	});
});
