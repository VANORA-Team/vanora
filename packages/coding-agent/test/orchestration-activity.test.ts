import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { setLocale, t } from "../src/core/i18n/index.ts";
import {
	formatOrchestrationActivityCall,
	formatOrchestrationActivityError,
	formatOrchestrationActivityOutcome,
	setWorktreeNameResolver,
} from "../src/modes/interactive/orchestration-activity.ts";

beforeEach(() => {
	setLocale("en");
	setWorktreeNameResolver((id) => (id === "wt-0a1b2c3d" ? "save-button" : undefined));
});
afterEach(() => setWorktreeNameResolver(undefined));

describe("orchestration activity lines", () => {
	test("name worktrees instead of showing their ids", () => {
		const call = formatOrchestrationActivityCall("worktree", { action: "remove", id: "wt-0a1b2c3d" });
		expect(call).toBe("Remove worktree · worktree save-button");
		const created = formatOrchestrationActivityOutcome(
			"worktree",
			{ action: "create", name: "save-button" },
			{ worktree: { id: "wt-0a1b2c3d", name: "save-button" } },
			"",
		);
		expect(created).toBe("created save-button");
		const removed = formatOrchestrationActivityOutcome(
			"worktree",
			{ action: "remove", id: "wt-0a1b2c3d" },
			{ id: "wt-0a1b2c3d", name: "save-button", removed: true },
			"",
		);
		expect(removed).toBe("worktree save-button removed");
	});

	test("replace an unknown worktree id in error text with a neutral placeholder", () => {
		const error = formatOrchestrationActivityError(undefined, "Unknown or missing worktree: wt-99999999");
		expect(error).toBe(`Unknown or missing worktree: ${t("orchestrator.worktree.unnamed")}`);
		expect(formatOrchestrationActivityError(undefined, "Worktree wt-0a1b2c3d is busy")).toBe(
			"Worktree save-button is busy",
		);
	});
});
