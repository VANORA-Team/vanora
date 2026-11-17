import { describe, expect, it } from "vitest";
import type { BeforeAgentStartEvent, ExtensionAPI, ExtensionContext } from "../src/core/extensions/types.ts";
import type { Orchestrator } from "../src/core/orchestrator.ts";
import { createOrchestratorExtension } from "../src/extensions/orchestrator/index.ts";

interface FakeTask {
	id: string;
	status: string;
	request: { role: string; task: string };
}

function createHarness(options: {
	tasks: FakeTask[];
	taskStates: {
		taskId: string;
		title: string;
		phase: string;
		expectationFrozen: boolean;
		done: number;
		total: number;
		leadInterrupted: boolean;
		working: boolean;
	}[];
	subtasks: { id: string; role: string; state: string; ref?: string; objective?: string }[];
	pendingDecisions: number;
	abandoned?: { taskId: string; title: string; settledAt?: number }[];
}) {
	let handler: ((event: BeforeAgentStartEvent, ctx: ExtensionContext) => unknown) | undefined;
	const commands = new Map<string, (args: string, ctx: ExtensionContext) => unknown>();
	const pi = {
		registerCommand: (name: string, definition: { handler: (args: string, ctx: ExtensionContext) => unknown }) => {
			commands.set(name, definition.handler);
		},
		on: (name: string, registered: unknown) => {
			if (name === "before_agent_start") handler = registered as typeof handler;
			return () => {};
		},
		getActiveTools: () => [],
	} as unknown as ExtensionAPI;
	const scheduler = { list: () => options.tasks, subscribe: () => () => {}, stopAll: async () => {} };
	const orchestrator = {
		refreshTools: () => {},
		scheduler,
		taskStates: () => options.taskStates,
		taskTrees: () =>
			options.taskStates.map((state) => ({
				taskId: state.taskId,
				title: state.title,
				phase: state.phase,
				worktrees: [{ worktreeId: "wt-1", subtasks: options.subtasks }],
			})),
		abandonedTasks: () => options.abandoned ?? [],
		pendingDecisions: () => options.pendingDecisions,
	} as unknown as Orchestrator;
	createOrchestratorExtension(() => orchestrator)(pi);
	return {
		/** Runs the /tasks command; returns what the UI was told. */
		async tasks() {
			const notified: string[] = [];
			await commands.get("tasks")?.("", {
				ui: { notify: (text: string) => notified.push(text) },
			} as unknown as ExtensionContext);
			return notified.join("\n");
		},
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

const harnessOptions = () => ({
	tasks: [
		{ id: "s1", status: "running", request: { role: "scout", task: "查调用链" } },
		{ id: "s2", status: "completed", request: { role: "scout", task: "已完成的侦察" } },
	],
	taskStates: [
		{
			taskId: "t1",
			title: "改按钮",
			phase: "active",
			expectationFrozen: true,
			done: 1,
			total: 2,
			leadInterrupted: false,
			working: true,
		},
	],
	subtasks: [
		{ id: "s-1", role: "worker", state: "succeeded" },
		{ id: "s-2", role: "worker", state: "succeeded" },
		{ id: "s-3", role: "reviewer", state: "running", ref: "s-2" },
	],
	pendingDecisions: 2,
});

describe("orchestrator task state", () => {
	it("keeps the task table out of the orchestration section", () => {
		const { event } = createHarness(harnessOptions()).run(true);
		expect(event.systemPromptOptions.sections.orchestration).not.toContain("Current tasks");
	});

	it("uses a task_state section when the model accepts mid-conversation system messages", () => {
		const { event, result } = createHarness(harnessOptions()).run(true);
		expect(event.systemPromptOptions.sections.task_state).toMatch(/Current state; a cancelled task/);
		expect(result?.message).toBeUndefined();
	});

	it("tells the model that ids are tool keys, never user-facing names", () => {
		const { event } = createHarness(harnessOptions()).run(true);
		expect(event.systemPromptOptions.sections.task_state).toContain("never names the user reads");
		expect(event.systemPromptOptions.sections.orchestration).toContain("Keep task IDs inside tool calls");
		expect(event.systemPromptOptions.sections.orchestration).toContain("speak to the user in plain terms");
	});

	it("appends a message when the model does not accept them", () => {
		const { event, result } = createHarness(harnessOptions()).run(false);
		expect(event.systemPromptOptions.sections.task_state).toBeUndefined();
		expect(result?.message?.customType).toBe("orchestrator.task_state");
	});

	it("summarizes tasks from the store, active scouts from the scheduler, and pending decisions", () => {
		const { result } = createHarness(harnessOptions()).run(false);
		const state = JSON.parse(String(result?.message?.content).replace(/^Internal data[^\n]*:\n/, "")) as {
			tasks: { taskId: string; phase: string }[];
			scouts: { assignmentId: string }[];
			pendingDecisions: number;
		};
		expect(state.tasks).toEqual([
			{
				taskId: "t1",
				title: "改按钮",
				phase: "active",
				expectationFrozen: true,
				done: 1,
				total: 2,
				leadInterrupted: false,
				working: true,
				// Unfinished subtasks plus the finished one a live reviewer still reviews.
				subtasks: [
					{ id: "s-2", role: "worker", state: "succeeded" },
					{ id: "s-3", role: "reviewer", state: "running" },
				],
			},
		]);
		expect(state.scouts).toEqual([{ assignmentId: "s1", status: "running", task: "查调用链" }]);
		expect(state.pendingDecisions).toBe(2);
	});

	it("lists restorable cancelled tasks under abandoned", () => {
		const { result } = createHarness({
			...harnessOptions(),
			abandoned: [{ taskId: "t9", title: "已取消任务", settledAt: 123 }],
		}).run(false);
		const state = JSON.parse(String(result?.message?.content).replace(/^Internal data[^\n]*:\n/, "")) as {
			abandoned: { id: string; title: string; settledAt?: number }[];
		};
		expect(state.abandoned).toEqual([{ id: "t9", title: "已取消任务", settledAt: 123 }]);
	});

	it("does not repeat an unchanged task state", () => {
		const harness = createHarness(harnessOptions());
		harness.run(false);
		expect(harness.run(false).result).toBeUndefined();
	});

	it("shows each subtask's one-line objective in the table and the /tasks command", async () => {
		const harness = createHarness({
			...harnessOptions(),
			subtasks: [
				{ id: "s-1", role: "worker", state: "succeeded" },
				{ id: "s-3", role: "reviewer", state: "running", ref: "s-2", objective: "复核导出改动" },
			],
		});
		const { result } = harness.run(false);
		const state = JSON.parse(String(result?.message?.content).replace(/^Internal data[^\n]*:\n/, "")) as {
			tasks: { subtasks: { id: string; objective?: string }[] }[];
		};
		// Only the live reviewer row speaks; a settled worker stays id/role/state.
		expect(state.tasks[0]?.subtasks).toEqual([
			{ id: "s-3", role: "reviewer", state: "running", objective: "复核导出改动" },
		]);
		expect(await harness.tasks()).toContain("s-3 · reviewer · running · 复核导出改动");
	});

	it("re-sets an unchanged task_state section every turn and re-emits after a capability flip", () => {
		const harness = createHarness(harnessOptions());
		const first = harness.run(true).event.systemPromptOptions.sections.task_state;
		expect(harness.run(true).event.systemPromptOptions.sections.task_state).toBe(first);
		expect(harness.run(false).result?.message?.customType).toBe("orchestrator.task_state");
		expect(harness.run(true).event.systemPromptOptions.sections.task_state).toBe(first);
		expect(harness.run(false).result?.message?.customType).toBe("orchestrator.task_state");
	});
});
