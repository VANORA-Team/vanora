import type { AgentTool } from "@vanora/agent";
import { StringEnum } from "@vanora/ai";
import { type Static, Type } from "typebox";
import type { ToolDefinition } from "../extensions/types.ts";
import {
	formatTodoList,
	latestTodos,
	normalizeTodos,
	TODO_STATUSES,
	type TodoDetails,
	type TodoItem,
	validateTodos,
} from "../todo.ts";
import { todoRenderers } from "./renderers/todo.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

export type { TodoDetails } from "../todo.ts";

const todoItemSchema = Type.Object(
	{
		content: Type.String({ description: "One short sentence describing the step." }),
		status: StringEnum(TODO_STATUSES, { description: "pending, in_progress (at most one), or completed." }),
	},
	{ additionalProperties: false },
);

export const todoSchema = Type.Object(
	{
		todos: Type.Optional(
			Type.Array(todoItemSchema, {
				description:
					"The complete list in execution order. It replaces the previous list, so keep finished items. Pass [] to clear; omit to read.",
			}),
		),
	},
	{ additionalProperties: false },
);

export type TodoParameters = Static<typeof todoSchema>;

function todoResult(text: string, details: TodoDetails) {
	return { content: [{ type: "text" as const, text }], details };
}

export function createTodoToolDefinition(): ToolDefinition<typeof todoSchema, TodoDetails> {
	return {
		name: "todo",
		label: "Todo",
		description:
			"Maintain the task list for multi-step work. Each call replaces the whole list; pass [] to clear it and omit todos to read it.",
		promptSnippet: "Track multi-step task progress in a todo list",
		promptGuidelines: [
			"Use todo for tasks with three or more steps or several files.",
			"Pass the complete list every call; it replaces the previous list.",
			"Keep at most one item in_progress and mark items completed as soon as they are done.",
		],
		parameters: todoSchema,
		async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
			const branch = ctx?.sessionManager.getBranch() ?? [];

			// Strict schemas represent omitted optional arguments as null.
			if (params.todos == null) {
				const todos = latestTodos(branch);
				return todoResult(todos.length > 0 ? formatTodoList(todos) : "No todos.", { todos });
			}

			const todos: TodoItem[] = normalizeTodos(params.todos);
			const error = validateTodos(todos);
			if (error) {
				return {
					content: [{ type: "text" as const, text: error }],
					details: { todos: latestTodos(branch) } satisfies TodoDetails,
					isError: true,
				};
			}

			return todoResult(todos.length > 0 ? formatTodoList(todos) : "Todo list cleared.", { todos });
		},
		...todoRenderers,
	};
}

export function createTodoTool(): AgentTool<typeof todoSchema, TodoDetails> {
	return wrapToolDefinition(createTodoToolDefinition());
}
