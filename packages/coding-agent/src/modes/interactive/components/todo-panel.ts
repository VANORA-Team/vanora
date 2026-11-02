/**
 * The pinned todo panel shown above the editor.
 *
 * The list must stay visible while the transcript scrolls, so interactive mode renders it as a
 * widget instead of only inside the tool rows.
 */

import { t } from "../../../core/i18n/index.ts";
import type { TodoItem } from "../../../core/todo.ts";
import type { Theme } from "../theme/theme.ts";

/** Lines for the panel; capped so a long list does not push the editor down. */
export function todoPanelLines(todos: readonly TodoItem[], theme: Theme, maxItems = 8): string[] {
	const done = todos.filter((todo) => todo.status === "completed").length;
	const lines = [`${theme.fg("muted", t("todo.title"))} ${theme.fg("accent", `${done}/${todos.length}`)}`];
	const visible = todos.slice(0, maxItems);
	for (const todo of visible) {
		const marker =
			todo.status === "completed"
				? theme.fg("success", "✓")
				: todo.status === "in_progress"
					? theme.fg("accent", "▸")
					: theme.fg("dim", "○");
		const text =
			todo.status === "completed"
				? theme.fg("dim", todo.content)
				: todo.status === "in_progress"
					? theme.fg("text", todo.content)
					: theme.fg("muted", todo.content);
		lines.push(`${marker} ${text}`);
	}
	if (todos.length > visible.length) {
		lines.push(theme.fg("muted", t("todo.more", { count: todos.length - visible.length })));
	}
	return lines;
}
