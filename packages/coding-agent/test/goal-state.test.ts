import { describe, expect, test } from "vitest";
import {
	accountGoalTurn,
	createGoalState,
	formatElapsed,
	formatTokens,
	goalEventStatus,
	goalUsage,
	normalizeTokenBudget,
	parsePersistedGoalData,
	parseTokenBudget,
	statusLine,
	truncateObjective,
} from "../src/extensions/goal/goal-state.ts";
import { tokenDeltaFromUsage } from "../src/extensions/goal/usage.ts";

describe("goal state", () => {
	test("parses token budgets and removes the flag from the objective", () => {
		expect(parseTokenBudget("  finish --tokens 1.5m migration ")).toEqual({
			objective: "finish migration",
			tokenBudget: 1_500_000,
		});
		expect(parseTokenBudget("--tokens=50k finish migration")).toEqual({
			objective: "finish migration",
			tokenBudget: 50_000,
		});
		expect(parseTokenBudget("finish migration")).toEqual({ objective: "finish migration", tokenBudget: null });
	});

	test("rejects invalid explicit token budgets", () => {
		expect(parseTokenBudget("ship --tokens 0 now")).toEqual({
			objective: "ship --tokens 0 now",
			tokenBudget: null,
			error: "Token budget must be positive.",
		});
		expect(parseTokenBudget("ship --tokens soon").error).toBe("Token budget must be positive.");
		expect(normalizeTokenBudget(undefined)).toEqual({ tokenBudget: null });
		expect(normalizeTokenBudget(1500.6)).toEqual({ tokenBudget: 1501 });
		expect(normalizeTokenBudget(0)).toEqual({
			tokenBudget: null,
			error: "tokenBudget must be a positive number when provided.",
		});
	});

	test("formats usage and lifecycle status", () => {
		expect(formatTokens(12_340)).toBe("12.3K");
		expect(formatTokens(1_250_000)).toBe("1.3M");
		expect(formatElapsed(5_460)).toBe("1h 31m");
		expect(statusLine(null)).toBeUndefined();
		const active = { ...createGoalState("ship it", 1000, 42, 0.5), tokensUsed: 500, timeUsedSeconds: 10 };
		expect(statusLine(active)).toBe("Pursuing goal (500 / 1K)");
		expect(statusLine({ ...active, status: "paused" })).toBe("Goal paused (/goal resume)");
		expect(goalUsage(active)).toBe("500 / 1K tokens");
		expect(goalEventStatus("budget_limited")).toBe("budget reached");
	});

	test("accounts usage immutably and applies the budget boundary", () => {
		const goal = createGoalState("ship it", 100, 42, 0.5);
		expect(accountGoalTurn(goal, 70, 5, 50)).toEqual({ ...goal, tokensUsed: 70, timeUsedSeconds: 5, updatedAt: 50 });
		expect(accountGoalTurn(goal, 100, 5, 50).status).toBe("budget_limited");
		expect(accountGoalTurn({ ...goal, status: "complete" }, 25, 7, 55).status).toBe("complete");
		expect(accountGoalTurn(goal, -25, -7, 55)).toEqual({ ...goal, updatedAt: 55 });
	});

	test("validates persisted snapshots", () => {
		const goal = createGoalState("ship it", null, 42, 0.5);
		expect(parsePersistedGoalData({ goal, statusBarEnabled: false })).toEqual({ goal, statusBarEnabled: false });
		expect(parsePersistedGoalData({ goal: { ...goal, status: "invalid" }, statusBarEnabled: true })).toBeUndefined();
		expect(parsePersistedGoalData({ goal: null, statusBarEnabled: true })).toEqual({
			goal: null,
			statusBarEnabled: true,
		});
		expect(truncateObjective("  one\n two\tthree  ")).toBe("one two three");
	});
});

describe("goal usage", () => {
	test("prefers total tokens and falls back to token components", () => {
		expect(tokenDeltaFromUsage({ totalTokens: 12, input: 100, output: 100 })).toBe(12);
		expect(tokenDeltaFromUsage({ input: 2, output: 3, cacheRead: 4, cacheWrite: 5 })).toBe(14);
		expect(tokenDeltaFromUsage({ input: -10, output: Number.NaN, cacheRead: 2, cacheWrite: 1 })).toBe(3);
		expect(tokenDeltaFromUsage(undefined)).toBe(0);
	});
});
