import { describe, expect, test } from "vitest";
import {
	createGoalState,
	goalEventContent,
	goalEventStatus,
	latestGoal,
	parsePersistedGoalData,
	statusLine,
	truncateObjective,
} from "../src/core/goal.ts";

describe("goal state", () => {
	test("persists objective and lifecycle without usage accounting", () => {
		const goal = createGoalState("ship it", 42, 0.5);
		expect(goal).toEqual({
			version: 2,
			id: "42-8",
			objective: "ship it",
			status: "active",
			createdAt: 42,
			updatedAt: 42,
		});
		expect(statusLine(null)).toBeUndefined();
		expect(statusLine(goal)).toBe("Pursuing goal");
		expect(statusLine({ ...goal, status: "paused" })).toBe("Goal paused (/goal resume)");
		expect(statusLine({ ...goal, status: "complete" })).toBe("Goal achieved");
		expect(goalEventStatus("complete")).toBe("achieved");
		expect(goalEventContent("complete", goal)).not.toContain("Usage:");
		expect(truncateObjective("  one\n two\tthree  ")).toBe("one two three");
	});

	test("validates snapshots and migrates legacy active goals to paused", () => {
		const legacy = {
			version: 1,
			id: "legacy-id",
			objective: "continue the migration",
			status: "active",
			tokenBudget: 100,
			tokensUsed: 100,
			timeUsedSeconds: 30,
			createdAt: 10,
			updatedAt: 20,
		};
		expect(parsePersistedGoalData({ goal: legacy, statusBarEnabled: false })).toEqual({
			goal: {
				version: 2,
				id: "legacy-id",
				objective: "continue the migration",
				status: "paused",
				createdAt: 10,
				updatedAt: 20,
			},
			statusBarEnabled: false,
		});
		expect(
			parsePersistedGoalData({ goal: { ...legacy, status: "budget_limited" }, statusBarEnabled: true })?.goal,
		).toMatchObject({ status: "paused" });
		expect(
			parsePersistedGoalData({ goal: { ...legacy, status: "invalid" }, statusBarEnabled: true }),
		).toBeUndefined();
		expect(parsePersistedGoalData({ goal: null, statusBarEnabled: true })).toEqual({
			goal: null,
			statusBarEnabled: true,
		});
		expect(latestGoal([])).toEqual({ goal: null, statusBarEnabled: true });
	});
});
