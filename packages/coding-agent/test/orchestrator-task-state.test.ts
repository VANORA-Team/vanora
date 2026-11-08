import { describe, expect, it } from "vitest";
import type { BeforeAgentStartEvent, ExtensionAPI, ExtensionContext } from "../src/core/extensions/types.ts";
import type { Orchestrator } from "../src/core/orchestrator.ts";
import { createOrchestratorExtension } from "../src/extensions/orchestrator/index.ts";

interface FakeTask {
	id: string;
	status: string;
	request: { role: string; task: string; dependsOn?: string[] };
}

function createHarness(tasks: FakeTask[]) {
	let handler: ((event: BeforeAgentStartEvent, ctx: ExtensionContext) => unknown) | undefined;
	const pi = {
		registerCommand: () => {},
		on: (name: string, registered: unknown) => {
			if (name === "before_agent_start") handler = registered as typeof handler;
			return () => {};
		},
		getActiveTools: () => [],
	} as unknown as ExtensionAPI;
	const scheduler = { list: () => tasks, subscribe: () => () => {}, stopAll: async () => {} };
	const orchestrator = { refreshTools: () => {}, scheduler } as unknown as Orchestrator;
	createOrchestratorExtension(() => orchestrator)(pi);
	return {
		run(supportsMidConvoSystemMessages: boolean) {
			const event = {
				type: "before_agent_start",
				messageType: "user",
				prompt: "do it",
				systemPromptOptions: { sections: {} as Record<string, string>, selectedTools: [] },
			} as unknown as BeforeAgentStartEvent;
			const ctx = { model: { compat: { supportsMidConvoSystemMessages } } } as unknown as ExtensionContext;
			const result = handler?.(event, ctx) as { message?: { customType?: string; content?: unknown } } | undefined;
			return { event, result };
		},
	};
}

const tasks: FakeTask[] = [
	{ id: "t1", status: "running", request: { role: "worker", task: "改按钮" } },
	{ id: "t2", status: "completed", request: { role: "scout", task: "查调用链" } },
];

describe("orchestrator task state", () => {
	it("keeps the task table out of the orchestration section", () => {
		const { event } = createHarness(tasks).run(true);
		expect(event.systemPromptOptions.sections.orchestration).not.toContain("Current tasks");
	});

	it("uses a task_state section when the model accepts mid-conversation system messages", () => {
		const { event, result } = createHarness(tasks).run(true);
		expect(event.systemPromptOptions.sections.task_state).toContain("Current tasks:");
		expect(result?.message).toBeUndefined();
	});

	it("appends a message when the model does not accept them", () => {
		const { event, result } = createHarness(tasks).run(false);
		expect(event.systemPromptOptions.sections.task_state).toBeUndefined();
		expect(result?.message?.customType).toBe("orchestrator.task_state");
	});

	it("lists only unfinished assignments", () => {
		const { result } = createHarness(tasks).run(false);
		const content = String(result?.message?.content);
		expect(content).toContain("t1");
		expect(content).not.toContain("t2");
	});

	it("does not repeat an unchanged task state", () => {
		const harness = createHarness(tasks);
		harness.run(false);
		expect(harness.run(false).result).toBeUndefined();
	});
});
