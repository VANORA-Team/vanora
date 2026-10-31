import { describe, expect, test } from "vitest";
import type { ExtensionToolContext } from "../src/core/extensions/types.ts";
import type { SessionEntry } from "../src/core/session-manager.ts";
import type { TodoItem } from "../src/core/todo.ts";
import { todoRenderers } from "../src/core/tools/renderers/todo.ts";
import { createTodoToolDefinition } from "../src/core/tools/todo.ts";
import { initTheme, theme } from "../src/modes/interactive/theme/theme.ts";

initTheme("dark");

function todoResultEntry(todos: TodoItem[]): SessionEntry {
	return {
		type: "message",
		id: `entry-${Math.random().toString(36).slice(2)}`,
		parentId: null,
		timestamp: "2024-01-01T00:00:00.000Z",
		message: {
			role: "toolResult",
			toolCallId: "call-1",
			toolName: "todo",
			content: [],
			details: { todos },
			isError: false,
			timestamp: 1,
		},
	} as unknown as SessionEntry;
}

function createContext(branch: SessionEntry[] = []): ExtensionToolContext {
	return { sessionManager: { getBranch: () => branch } } as unknown as ExtensionToolContext;
}

function execute(params: { todos?: TodoItem[] }, branch: SessionEntry[] = []) {
	return createTodoToolDefinition().execute("call-1", params, undefined, undefined, createContext(branch));
}

function textOf(result: { content: Array<{ type: string; text?: string }> }): string {
	const content = result.content[0];
	return content?.type === "text" ? (content.text ?? "") : "";
}

const threeTodos: TodoItem[] = [
	{ content: "Read the tool registry", status: "completed" },
	{ content: "Add the todo tool", status: "in_progress" },
	{ content: "Run the tests", status: "pending" },
];

describe("todo tool", () => {
	test("declares an optional full-list parameter and prompt metadata", () => {
		const definition = createTodoToolDefinition();
		expect(definition.name).toBe("todo");
		expect(definition.promptSnippet).toContain("todo list");
		expect(definition.promptGuidelines?.join(" ")).toContain("at most one item in_progress");
		const schema = definition.parameters as unknown as {
			properties: { todos?: { type: string; items: { properties: { status: { enum: string[] } } } } };
		};
		expect(schema.properties.todos?.type).toBe("array");
		expect(schema.properties.todos?.items.properties.status.enum).toEqual(["pending", "in_progress", "completed"]);
	});

	test("stores the list a call passes and returns it in the result", async () => {
		const result = await execute({ todos: threeTodos });

		expect(result.isError).toBeUndefined();
		expect(result.details?.todos).toEqual(threeTodos);
		expect(textOf(result)).toBe(
			["[x] Read the tool registry", "[>] Add the todo tool", "[ ] Run the tests"].join("\n"),
		);
	});

	test("trims item content before storing it", async () => {
		const result = await execute({ todos: [{ content: "  spaced  ", status: "pending" }] });
		expect(result.details?.todos).toEqual([{ content: "spaced", status: "pending" }]);
	});

	test("reads the last list on the branch when todos is omitted", async () => {
		const branch = [
			todoResultEntry([{ content: "first", status: "pending" }]),
			{
				type: "message",
				id: "x",
				parentId: null,
				timestamp: "",
				message: { role: "user", content: "hi" },
			} as unknown as SessionEntry,
			todoResultEntry(threeTodos),
		];

		const result = await execute({}, branch);

		expect(result.details?.todos).toEqual(threeTodos);
		expect(textOf(result)).toContain("[>] Add the todo tool");
	});

	test("treats a null todos argument as a read, matching strict schemas", async () => {
		const branch = [todoResultEntry(threeTodos)];
		const result = await createTodoToolDefinition().execute(
			"call-1",
			{ todos: null } as unknown as { todos?: TodoItem[] },
			undefined,
			undefined,
			createContext(branch),
		);
		expect(result.details?.todos).toEqual(threeTodos);
	});

	test("reports an empty list instead of failing when nothing is stored", async () => {
		const result = await execute({});
		expect(result.details?.todos).toEqual([]);
		expect(textOf(result)).toBe("No todos.");
	});

	test("clears the list with an empty array", async () => {
		const result = await execute({ todos: [] }, [todoResultEntry(threeTodos)]);
		expect(result.details?.todos).toEqual([]);
		expect(textOf(result)).toBe("Todo list cleared.");
	});

	test("rejects more than one in_progress item and keeps the stored list", async () => {
		const stored: TodoItem[] = [{ content: "stored", status: "pending" }];
		const result = await execute(
			{
				todos: [
					{ content: "a", status: "in_progress" },
					{ content: "b", status: "in_progress" },
				],
			},
			[todoResultEntry(stored)],
		);

		expect(result.isError).toBe(true);
		expect(textOf(result)).toContain("At most one todo can be in_progress");
		expect(result.details?.todos).toEqual(stored);
	});

	test("rejects an empty item", async () => {
		const result = await execute({ todos: [{ content: "   ", status: "pending" }] });
		expect(result.isError).toBe(true);
		expect(textOf(result)).toContain("has no content");
	});

	test("rejects items over the content limit", async () => {
		const result = await execute({ todos: [{ content: "x".repeat(201), status: "pending" }] });
		expect(result.isError).toBe(true);
		expect(textOf(result)).toContain("keep each todo under 200");
	});

	test("rejects lists over the item limit", async () => {
		const todos = Array.from({ length: 51 }, (_, index) => ({
			content: `step ${index}`,
			status: "pending" as const,
		}));
		const result = await execute({ todos });
		expect(result.isError).toBe(true);
		expect(textOf(result)).toContain("At most 50 todos are allowed");
	});

	test("renders the call summary and the collapsed result", () => {
		const call = todoRenderers.renderCall?.({ todos: threeTodos }, theme, {} as never) as unknown as {
			render(width: number): string[];
		};
		expect(call.render(80).join("\n")).toContain("1/3");

		const result = todoRenderers.renderResult?.(
			{
				content: [{ type: "text", text: "" }],
				details: {
					todos: Array.from({ length: 7 }, (_, index) => ({
						content: `step ${index}`,
						status: "pending" as const,
					})),
				},
			},
			{ expanded: false, isPartial: false },
			theme,
			{} as never,
		) as unknown as { render(width: number): string[] };
		const rendered = result.render(80).join("\n");
		expect(rendered).toContain("0/7 completed");
		expect(rendered).toContain("step 4");
		expect(rendered).not.toContain("step 5");
		expect(rendered).toContain("... 2 more");
	});

	test("renders validation errors instead of the stored list", () => {
		const result = todoRenderers.renderResult?.(
			{
				content: [{ type: "text", text: "At most one todo can be in_progress" }],
				details: { todos: threeTodos },
				isError: true,
			},
			{ expanded: false, isPartial: false },
			theme,
			{} as never,
		) as unknown as { render(width: number): string[] };
		const rendered = result.render(80).join("\n");
		expect(rendered).toContain("At most one todo can be in_progress");
		expect(rendered).not.toContain("Read the tool registry");
	});
});
