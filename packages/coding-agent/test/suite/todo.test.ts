import type { JsonObject } from "vanora/ai";
import { fauxAssistantMessage, fauxToolCall } from "vanora/ai";
import { afterEach, describe, expect, it } from "vitest";
import { latestTodos, todoProgressLine } from "../../src/core/todo.ts";
import { createHarness, getToolResult, type Harness } from "./harness.ts";

const list = [
	{ content: "Read the tool registry", status: "completed" },
	{ content: "Add the todo tool", status: "in_progress" },
	{ content: "Run the tests", status: "pending" },
] as const;

function todoCall(arguments_: JsonObject) {
	return fauxAssistantMessage(fauxToolCall("todo", arguments_), { stopReason: "toolUse" });
}

describe("todo tool in a session", () => {
	const harnesses: Harness[] = [];

	afterEach(() => {
		while (harnesses.length > 0) harnesses.pop()?.cleanup();
	});

	it("is enabled by default and declared in the system prompt", async () => {
		const harness = await createHarness();
		harnesses.push(harness);

		expect(harness.session.getActiveToolNames()).toContain("todo");
		expect(harness.session.systemPrompt).toContain("- todo: Track multi-step task progress in a todo list");
		expect(harness.session.systemPrompt).toContain("Keep at most one item in_progress");
	});

	it("stores the list a call passes and updates the footer progress", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		harness.setResponses([todoCall({ todos: list }), fauxAssistantMessage("done")]);

		await harness.session.prompt("work through the steps");

		const result = getToolResult(harness, "todo");
		expect(result.isError).toBe(false);
		expect(result.details).toEqual({ todos: list });
		expect((result.content[0] as { text: string }).text).toBe(
			["[x] Read the tool registry", "[>] Add the todo tool", "[ ] Run the tests"].join("\n"),
		);

		const branch = harness.sessionManager.getBranch();
		expect(latestTodos(branch)).toEqual(list);
		expect(todoProgressLine(latestTodos(branch))).toBe("1/3 todos · Add the todo tool");
	});

	it("reads the stored list when todos is omitted", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		harness.setResponses([todoCall({ todos: list }), todoCall({}), fauxAssistantMessage("done")]);

		await harness.session.prompt("work through the steps");

		const result = getToolResult(harness, "todo");
		expect(result.isError).toBe(false);
		expect(result.details).toEqual({ todos: list });
		expect((result.content[0] as { text: string }).text).toContain("[>] Add the todo tool");
	});

	it("rejects a second in_progress item and keeps the previous list", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		harness.setResponses([
			todoCall({ todos: list }),
			todoCall({
				todos: [
					{ content: "one", status: "in_progress" },
					{ content: "two", status: "in_progress" },
				],
			}),
			fauxAssistantMessage("done"),
		]);

		await harness.session.prompt("work through the steps");

		const result = getToolResult(harness, "todo");
		expect(result.isError).toBe(true);
		expect((result.content[0] as { text: string }).text).toContain("At most one todo can be in_progress");
		expect(result.details).toEqual({ todos: list });
		expect(latestTodos(harness.sessionManager.getBranch())).toEqual(list);
	});

	it("clears the list with an empty array", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		harness.setResponses([todoCall({ todos: list }), todoCall({ todos: [] }), fauxAssistantMessage("done")]);

		await harness.session.prompt("work through the steps");

		expect(getToolResult(harness, "todo").details).toEqual({ todos: [] });
		expect(latestTodos(harness.sessionManager.getBranch())).toEqual([]);
		expect(todoProgressLine(latestTodos(harness.sessionManager.getBranch()))).toBeUndefined();
	});
});
