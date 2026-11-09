import { describe, expect, it } from "vitest";
import { canLand, type MergeCandidate, mergeOrder } from "../src/core/merges.ts";

const candidate = (overrides: Partial<MergeCandidate> = {}): MergeCandidate => ({
	landingId: "pr1",
	taskId: "t1",
	priority: 0,
	checkedAt: 1,
	state: "checked",
	...overrides,
});

describe("mergeOrder", () => {
	it("lands higher priority first, then earlier checks", () => {
		const order = mergeOrder([
			candidate({ landingId: "late", checkedAt: 9 }),
			candidate({ landingId: "urgent", priority: 5, checkedAt: 20 }),
			candidate({ landingId: "early", checkedAt: 2 }),
		]);
		expect(order.map((item) => item.landingId)).toEqual(["urgent", "early", "late"]);
	});

	it("skips pull requests that are not checked or already landed", () => {
		const order = mergeOrder([
			candidate({ landingId: "unchecked", checkedAt: 0 }),
			candidate({ landingId: "done", state: "merged" }),
			candidate({ landingId: "ready" }),
		]);
		expect(order.map((item) => item.landingId)).toEqual(["ready"]);
	});
});

describe("canLand", () => {
	it("refuses an unknown, unchecked, landing or landed branch", () => {
		expect(canLand(undefined).reason).toBe("Unknown branch");
		expect(canLand(candidate({ checkedAt: 0 })).reason).toContain("Not checked");
		expect(canLand(candidate({ state: "merging" })).reason).toBe("Already landing");
		expect(canLand(candidate({ state: "merged" })).reason).toBe("Already landed");
	});

	it("admits a checked branch", () => {
		expect(canLand(candidate())).toEqual({ admitted: true });
	});
});
