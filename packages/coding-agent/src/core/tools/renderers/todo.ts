/**
 * Presentation for the todo tool.
 *
 * Renderers live apart from the implementation so a process that only displays tool output does not
 * load the execution path or its typebox parameter schema. `todo.ts` spreads these into its
 * definition, so the tool's public shape is unchanged.
 */

import { Text } from "@vanora/tui";
import { keyHint } from "../../../modes/interactive/components/keybinding-hints.ts";
import type { Theme } from "../../../modes/interactive/theme/theme.ts";
import type { ToolDefinition, ToolRenderResultOptions } from "../../extensions/types.ts";
import type { TodoDetails, TodoItem } from "../../todo.ts";

type TodoArguments = { todos?: TodoItem[] };

type TodoResult = {
	content: Array<{ type: string; text?: string }>;
	details?: TodoDetails;
	isError?: boolean;
};

function formatTodoCall(args: TodoArguments | undefined, theme: Theme): string {
	const todos = Array.isArray(args?.todos) ? args.todos : undefined;
	let text = theme.fg("toolTitle", theme.bold("todo"));
	if (!todos) return text + theme.fg("dim", " read");
	const done = todos.filter((todo) => todo.status === "completed").length;
	text += theme.fg("muted", ` ${done}/${todos.length}`);
	const current = todos.find((todo) => todo.status === "in_progress");
	if (current) text += theme.fg("dim", ` · ${current.content}`);
	return text;
}

function formatTodoResult(result: TodoResult, options: ToolRenderResultOptions, theme: Theme): string {
	const content = result.content[0];
	const text = content?.type === "text" ? (content.text ?? "") : "";
	if (result.isError) return theme.fg("error", text);
	const todos = result.details?.todos;
	if (!todos) return text;
	if (todos.length === 0) return theme.fg("dim", "No todos");

	const done = todos.filter((todo) => todo.status === "completed").length;
	const visible = options.expanded ? todos : todos.slice(0, 5);
	const lines = [theme.fg("muted", `${done}/${todos.length} completed`)];
	for (const todo of visible) {
		const marker =
			todo.status === "completed"
				? theme.fg("success", "✓")
				: todo.status === "in_progress"
					? theme.fg("accent", "▸")
					: theme.fg("dim", "○");
		const todoText =
			todo.status === "completed"
				? theme.fg("dim", todo.content)
				: todo.status === "in_progress"
					? theme.fg("text", todo.content)
					: theme.fg("muted", todo.content);
		lines.push(`${marker} ${todoText}`);
	}
	if (todos.length > visible.length) {
		lines.push(
			`${theme.fg("dim", `... ${todos.length - visible.length} more`)} ${keyHint("app.tools.expand", "to expand")}`,
		);
	}
	return lines.join("\n");
}

export const todoRenderers: Pick<ToolDefinition<any, any>, "renderCall" | "renderResult"> = {
	renderCall(args, theme, context) {
		const text = (context.lastComponent as Text | undefined) ?? new Text("", 0, 0);
		text.setText(formatTodoCall(args as TodoArguments, theme));
		return text;
	},
	renderResult(result, options, theme, context) {
		const text = (context.lastComponent as Text | undefined) ?? new Text("", 0, 0);
		text.setText(formatTodoResult(result as unknown as TodoResult, options, theme));
		return text;
	},
};
