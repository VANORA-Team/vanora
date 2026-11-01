import { fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { describe, expect, test } from "vitest";
import { createGoalState, GOAL_ENTRY_TYPE, GOAL_EVENT_TYPE, latestGoal } from "../src/core/goal.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { createHarness } from "./suite/harness.ts";

describe("native goal session", () => {
	test("pursues a goal, persists state, and stops when the model completes it", async () => {
		const harness = await createHarness();
		try {
			expect(harness.session.getActiveToolNames()).not.toContain("get_goal");

			harness.setResponses([
				fauxAssistantMessage(fauxToolCall("update_goal", { status: "complete" })),
				fauxAssistantMessage("done"),
			]);

			await harness.session.setGoal("ship the feature", 100_000);

			expect(harness.session.getGoalState()?.status).toBe("complete");
			expect(harness.session.getActiveToolNames()).not.toContain("update_goal");
			expect(latestGoal(harness.sessionManager.getBranch()).goal?.objective).toBe("ship the feature");
			expect(
				harness.sessionManager
					.getEntries()
					.some((entry) => entry.type === "custom" && entry.customType === GOAL_ENTRY_TYPE),
			).toBe(true);
			const goalEvent = harness.sessionManager
				.getEntries()
				.find((entry) => entry.type === "custom_message" && entry.customType === GOAL_EVENT_TYPE);
			const goalEventContent = goalEvent?.type === "custom_message" ? goalEvent.content : "";
			expect(typeof goalEventContent === "string" ? goalEventContent : JSON.stringify(goalEventContent)).toContain(
				"<untrusted_objective>\nship the feature\n</untrusted_objective>",
			);
		} finally {
			harness.cleanup();
		}
	});

	test("restores goal state from the active branch", async () => {
		const sessionManager = SessionManager.inMemory();
		const goal = { ...createGoalState("restored goal", 2_000), tokensUsed: 500 };
		sessionManager.appendCustomEntry(GOAL_ENTRY_TYPE, { goal, statusBarEnabled: true });

		const harness = await createHarness({ sessionManager });
		try {
			expect(harness.session.getGoalState()).toMatchObject({ id: goal.id, status: "active", tokensUsed: 500 });
			expect(harness.session.getGoalStatusLine()).toBe("Pursuing goal (500 / 2K)");
			expect(harness.session.getActiveToolNames()).toEqual(
				expect.arrayContaining(["create_goal", "get_goal", "update_goal"]),
			);
		} finally {
			harness.cleanup();
		}
	});
});
