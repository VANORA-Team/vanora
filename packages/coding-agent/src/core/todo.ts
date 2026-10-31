/**
 * Todo list state for the `todo` tool.
 *
 * The list has no session entry of its own. Every `todo` call returns the complete list in its
 * result details, and results are persisted like any other message, so resuming, branching, and
 * compaction keep the list correct without extra persistence or restore hooks.
 */

import type { SessionEntry } from "./session-manager.ts";

export const TODO_MAX_ITEMS = 50;
export const TODO_MAX_CONTENT_LENGTH = 200;

export const TODO_STATUSES = ["pending", "in_progress", "completed"] as const;

export type TodoStatus = (typeof TODO_STATUSES)[number];

export interface TodoItem {
	content: string;
	status: TodoStatus;
}

export interface TodoDetails {
	todos: TodoItem[];
}

export function isTodoStatus(value: unknown): value is TodoStatus {
	return typeof value === "string" && (TODO_STATUSES as readonly string[]).includes(value);
}

/** Trim item content. The status is already constrained by the parameter schema. */
export function normalizeTodos(todos: readonly TodoItem[]): TodoItem[] {
	return todos.map((todo) => ({ content: todo.content.trim(), status: todo.status }));
}

/** Return why a list cannot be stored, or undefined when it is valid. */
export function validateTodos(todos: readonly TodoItem[]): string | undefined {
	if (todos.length > TODO_MAX_ITEMS) {
		return `At most ${TODO_MAX_ITEMS} todos are allowed, got ${todos.length}. Shorten the list.`;
	}
	const inProgress = todos.filter((todo) => todo.status === "in_progress").length;
	if (inProgress > 1) {
		return `At most one todo can be in_progress, got ${inProgress}. Finish one before starting another.`;
	}
	for (const [index, todo] of todos.entries()) {
		const content = todo.content.trim();
		if (!content) return `Todo ${index + 1} has no content.`;
		if (content.length > TODO_MAX_CONTENT_LENGTH) {
			return `Todo ${index + 1} is ${content.length} characters; keep each todo under ${TODO_MAX_CONTENT_LENGTH}.`;
		}
	}
	return undefined;
}

/** Parse todo details read back from a persisted tool result. */
export function parseTodoDetails(value: unknown): TodoItem[] | undefined {
	if (!value || typeof value !== "object") return undefined;
	const todos = (value as { todos?: unknown }).todos;
	if (!Array.isArray(todos)) return undefined;
	const parsed: TodoItem[] = [];
	for (const item of todos) {
		if (!item || typeof item !== "object") return undefined;
		const { content, status } = item as { content?: unknown; status?: unknown };
		if (typeof content !== "string" || !isTodoStatus(status)) return undefined;
		parsed.push({ content, status });
	}
	return parsed;
}

/** The list from the last `todo` tool result on the branch, or an empty list. */
export function latestTodos(entries: readonly SessionEntry[]): TodoItem[] {
	for (let index = entries.length - 1; index >= 0; index--) {
		const entry = entries[index];
		if (entry.type !== "message") continue;
		const message = entry.message;
		if (message.role !== "toolResult" || message.toolName !== "todo") continue;
		const todos = parseTodoDetails(message.details);
		if (todos) return todos;
	}
	return [];
}

export function todoMarker(status: TodoStatus): string {
	if (status === "completed") return "[x]";
	if (status === "in_progress") return "[>]";
	return "[ ]";
}

export function formatTodoList(todos: readonly TodoItem[]): string {
	return todos.map((todo) => `${todoMarker(todo.status)} ${todo.content}`).join("\n");
}

/** One-line progress for the footer; undefined when the list is empty. */
export function todoProgressLine(todos: readonly TodoItem[], maxContent = 48): string | undefined {
	if (todos.length === 0) return undefined;
	const done = todos.filter((todo) => todo.status === "completed").length;
	const current = todos.find((todo) => todo.status === "in_progress");
	const summary = `${done}/${todos.length} todos`;
	if (!current) return summary;
	const content =
		current.content.length > maxContent ? `${current.content.slice(0, maxContent - 1)}…` : current.content;
	return `${summary} · ${content}`;
}
