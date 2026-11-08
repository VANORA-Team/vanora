import { describe, expect, it } from "vitest";
import { type Plan, planLease, readySteps, stepReady } from "../src/core/plan.ts";

const plan: Plan = {
	path: ".vanora/plans/save-button.md",
	steps: [
		{ id: "step-1", goal: "改文案", files: ["src/ui/footer.ts"], acceptance: [], dependencies: [], state: "done" },
		{
			id: "step-2",
			goal: "改测试",
			files: ["test/footer.test.ts"],
			acceptance: [],
			dependencies: ["step-1"],
			state: "pending",
		},
		{ id: "step-3", goal: "文档", files: ["docs/ui.md"], acceptance: [], dependencies: ["step-2"], state: "pending" },
		{ id: "step-4", goal: "待决定", files: [], acceptance: [], dependencies: [], state: "blocked" },
	],
};

describe("plan steps", () => {
	it("lets a step start once its dependencies are done", () => {
		expect(stepReady(plan, "step-2")).toEqual({ ready: true });
	});

	it("holds a step whose dependency is unfinished", () => {
		expect(stepReady(plan, "step-3")).toEqual({ ready: false, reason: "Step step-3 waits on step-2" });
	});

	it("refuses unknown and blocked steps", () => {
		expect(stepReady(plan, "nope").reason).toBe("Unknown step: nope");
		expect(stepReady(plan, "step-4").reason).toContain("needs a root decision");
	});

	it("lists the steps that may start now", () => {
		expect(readySteps(plan).map((step) => step.id)).toEqual(["step-2"]);
	});

	it("collects the files the plan writes", () => {
		expect(planLease(plan)).toEqual(["src/ui/footer.ts", "test/footer.test.ts", "docs/ui.md"]);
	});
});
