import { describe, expect, test } from "vitest";
import type { CustomMessage } from "../src/core/messages.ts";
import { AGENT_MESSAGE, TASK_REPORT } from "../src/core/task-scheduler.ts";
import {
	formatAgentMessageLine,
	isHiddenOrchestrationMessage,
	isHiddenOrchestrationTool,
} from "../src/modes/interactive/orchestrator-chat.ts";

describe("orchestration chat filtering", () => {
	test("hides delegation, task, and todo tool rows", () => {
		expect(isHiddenOrchestrationTool("delegate")).toBe(true);
		expect(isHiddenOrchestrationTool("tasks")).toBe(true);
		expect(isHiddenOrchestrationTool("todo")).toBe(true);
		expect(isHiddenOrchestrationTool("read")).toBe(false);
	});

	test("hides task reports without hiding peer messages", () => {
		expect(isHiddenOrchestrationMessage(TASK_REPORT)).toBe(true);
		expect(isHiddenOrchestrationMessage(AGENT_MESSAGE)).toBe(false);
	});

	test("compresses peer messages to one readable line", () => {
		const message: CustomMessage = {
			role: "custom",
			customType: AGENT_MESSAGE,
			content: "full envelope",
			display: true,
			details: {
				from: "11111111-1111-1111-1111-111111111111",
				to: "22222222-2222-2222-2222-222222222222",
				content: "entry is src/parser.ts:80\n\nplease check it",
			},
			timestamp: 0,
		};
		const line = formatAgentMessageLine(message);
		expect(line).toBe("Agent 11111111 → 22222222: entry is src/parser.ts:80 please check it");
		expect(line).not.toContain("\n");
	});
});
