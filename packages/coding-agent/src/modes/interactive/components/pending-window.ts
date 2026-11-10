/**
 * Pending-decision window: tasks on the left, the open question on the right, one answer field under
 * both. Decisions wait for the user instead of blocking the agents that asked them.
 */

import {
	type Component,
	type Focusable,
	Input,
	matchesKey,
	type TUI,
	visibleWidth,
	wrapTextWithAnsi,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import type { Theme } from "../theme/theme.ts";
import { keyHint } from "./keybinding-hints.ts";

export interface PendingWindowDecision {
	id: string;
	question: string;
	options: string[];
}

export interface PendingWindowTask {
	/** Stable identity of the task; two leads can own tasks with the same local id. */
	key: string;
	title: string;
	/** Highest blocking level among this task's decisions. */
	blocking?: "global" | "task" | "none";
	decisions: PendingWindowDecision[];
}

export interface PendingWindowAnswer {
	id: string;
	answer: string;
}

export type PendingWindowResult = PendingWindowAnswer[] | undefined;

const LEFT_MIN_WIDTH = 16;
const LEFT_MAX_WIDTH = 28;
const GUTTER = " │ ";
const SAME_AS_PREVIOUS = t("orchestrator.pending.sameAsPrevious");

/** Build the window's data from the decisions the orchestrator reports. */
export function groupPendingDecisions(
	items: readonly {
		ownerId: string;
		item: {
			id: string;
			taskId?: string;
			question: string;
			blocking?: "global" | "task" | "none";
			createdAt?: number;
			options: { label: string }[];
		};
	}[],
	titles: ReadonlyMap<string, string>,
): PendingWindowTask[] {
	const rank = { global: 0, task: 1, none: 2 } as const;
	const tasks = new Map<string, PendingWindowTask>();
	const oldest = new Map<string, number>();
	for (const { ownerId, item } of items) {
		// Decisions that belong to no single task wait at the top, outside every task group.
		const key = item.taskId === undefined ? "__cross__" : `${ownerId}/${item.taskId}`;
		const task = tasks.get(key) ?? {
			key,
			title:
				item.taskId === undefined
					? t("orchestrator.pending.crossTask")
					: (titles.get(item.taskId) ?? t("orchestrator.pending.untitled")),
			blocking: "none" as const,
			decisions: [],
		};
		const blocking = item.blocking ?? "task";
		if (rank[blocking] < rank[task.blocking ?? "none"]) task.blocking = blocking;
		task.decisions.push({
			id: item.id,
			question: item.question,
			options: item.options.map((option) => option.label),
		});
		tasks.set(key, task);
		oldest.set(key, Math.min(oldest.get(key) ?? Number.POSITIVE_INFINITY, item.createdAt ?? 0));
	}
	return [...tasks.values()].sort((left, right) => {
		if (left.key === "__cross__" || right.key === "__cross__") return left.key === "__cross__" ? -1 : 1;
		const byRank = rank[left.blocking ?? "none"] - rank[right.blocking ?? "none"];
		if (byRank !== 0) return byRank;
		return (oldest.get(left.key) ?? 0) - (oldest.get(right.key) ?? 0);
	});
}

/**
 * Renders the window in the editor slot and resolves with one answer per decision, or `undefined`
 * when the user closes it before answering everything.
 */
export function createPendingWindow(
	tui: TUI,
	theme: Theme,
	tasks: PendingWindowTask[],
	done: (answers: PendingWindowResult) => void,
): Component & Focusable & { dispose(): void } {
	const answers: PendingWindowAnswer[] = [];
	const remaining = tasks.map((task) => task.decisions.length);
	let taskIndex = firstTaskWithDecisions(0);
	let focus: "tasks" | "conversation" | "input" = "tasks";
	/** Question and answer pairs already settled in this window, per task. */
	const history = new Map<string, { question: string; answer: string }[]>();
	let optionIndex = -1;
	let focused = false;
	let finished = false;
	let cachedLines: string[] | undefined;
	let cachedWidth: number | undefined;
	const input = new Input({ placeholder: t("orchestrator.pending.placeholder") });

	function firstTaskWithDecisions(from: number): number {
		for (let index = from; index < tasks.length; index += 1) {
			if ((remaining[index] ?? 0) > 0) return index;
		}
		return -1;
	}

	function currentDecision(): PendingWindowDecision | undefined {
		const task = tasks[taskIndex];
		if (!task) return undefined;
		const answered = task.decisions.length - (remaining[taskIndex] ?? 0);
		return task.decisions[answered];
	}

	function previousAnswer(): string | undefined {
		return answers.at(-1)?.answer;
	}

	function finish(result: PendingWindowResult): void {
		if (finished) return;
		finished = true;
		done(result);
	}

	function refresh(): void {
		input.focused = focused && focus === "input";
		cachedLines = undefined;
		tui.requestRender();
	}

	function advance(): void {
		optionIndex = -1;
		input.setValue("");
		// The next question takes the answer field straight away; the list stays one Tab behind.
		focus = "input";
		const next = firstTaskWithDecisions(taskIndex);
		if (next !== -1) {
			taskIndex = next;
			refresh();
			return;
		}
		const earlier = firstTaskWithDecisions(0);
		if (earlier !== -1) {
			taskIndex = earlier;
			refresh();
			return;
		}
		finish([...answers]);
	}

	function submit(value: string): void {
		const decision = currentDecision();
		if (!decision) return;
		const text = value.trim();
		if (!text) return;
		const numeric = Number(text);
		const picked =
			Number.isInteger(numeric) && numeric >= 1 && numeric <= decision.options.length
				? (decision.options[numeric - 1] ?? text)
				: text === SAME_AS_PREVIOUS && previousAnswer()
					? previousAnswer()!
					: text;
		answers.push({ id: decision.id, answer: picked });
		const task = tasks[taskIndex];
		if (task) {
			history.set(task.key, [...(history.get(task.key) ?? []), { question: decision.question, answer: picked }]);
		}
		remaining[taskIndex] = (remaining[taskIndex] ?? 1) - 1;
		advance();
	}

	input.onSubmit = (value) => submit(value);
	input.onEscape = () => finish(undefined);

	function moveTask(delta: number): void {
		if (tasks.length === 0) return;
		// Every task is reachable, including answered ones: their conversation stays readable.
		taskIndex = (taskIndex + delta + tasks.length) % tasks.length;
		optionIndex = -1;
		refresh();
	}

	function leftWidth(width: number): number {
		return Math.max(LEFT_MIN_WIDTH, Math.min(LEFT_MAX_WIDTH, Math.floor(width / 3)));
	}

	function renderLeft(width: number): string[] {
		return tasks.map((task, index) => {
			const marker = index === taskIndex && focus === "tasks" ? "▌" : " ";
			const count = remaining[index] ?? 0;
			const blocked = count > 0 ? ` (${count})` : "";
			const blocking = task.blocking === "global" ? " ●" : task.blocking === "task" ? " ◐" : "";
			const label = `${marker} ${task.title}${blocked}${blocking}`;
			const clipped = visibleWidth(label) > width ? label.slice(0, Math.max(0, width - 1)) : label;
			if (index === taskIndex) return theme.fg("accent", clipped);
			return count > 0 ? clipped : theme.fg("muted", clipped);
		});
	}

	function renderRight(width: number): string[] {
		const task = tasks[taskIndex];
		const lines: string[] = [];
		for (const entry of task ? (history.get(task.key) ?? []) : []) {
			lines.push(theme.fg("muted", `Q: ${entry.question}`));
			lines.push(theme.fg("accent", `A: ${entry.answer}`));
		}
		const decision = currentDecision();
		if (!decision) {
			if (lines.length === 0) lines.push(theme.fg("muted", t("orchestrator.pending.noneForTask")));
			return lines;
		}
		lines.push(...wrapTextWithAnsi(decision.question, Math.max(1, width)));
		for (const [index, option] of decision.options.entries()) {
			const selected = focus === "tasks" && optionIndex === index;
			const label = `${selected ? "›" : " "} ${index + 1}) ${option}`;
			lines.push(selected ? theme.fg("accent", label) : label);
		}
		if (answers.length > 0) {
			const index = decision.options.length;
			const selected = focus === "tasks" && optionIndex === index;
			const label = `${selected ? "›" : " "} ${SAME_AS_PREVIOUS}`;
			lines.push(selected ? theme.fg("accent", label) : theme.fg("muted", label));
		}
		return lines;
	}

	function renderBody(width: number): string[] {
		const left = leftWidth(width);
		const right = Math.max(1, width - left - visibleWidth(GUTTER));
		const leftRows = renderLeft(left);
		const rightRows = renderRight(right);
		const lines: string[] = [];
		const rows = Math.max(leftRows.length, rightRows.length);
		for (let index = 0; index < rows; index += 1) {
			const leftText = leftRows[index] ?? "";
			const pad = " ".repeat(Math.max(0, left - visibleWidth(leftText)));
			lines.push(`${leftText}${pad}${theme.fg("border", GUTTER)}${rightRows[index] ?? ""}`);
		}
		lines.push(theme.fg("border", "─".repeat(Math.max(1, width))));
		const hint =
			focus === "tasks"
				? `${t("orchestrator.pending.focusTasks")} · ${keyHint("tui.select.confirm", t("orchestrator.pending.toInput"))}`
				: focus === "conversation"
					? t("orchestrator.pending.focusConversation")
					: t("orchestrator.pending.focusInput");
		lines.push(theme.fg("muted", `${hint} · ${t("orchestrator.pending.hint")}`));
		return lines;
	}

	return {
		get focused(): boolean {
			return focused;
		},
		set focused(value: boolean) {
			focused = value;
			refresh();
		},
		render(width: number): string[] {
			if (cachedLines && cachedWidth === width) return cachedLines;
			cachedWidth = width;
			const lines = renderBody(Math.max(1, width));
			lines.push(...input.render(width));
			cachedLines = lines;
			return lines;
		},
		handleInput(data: string): void {
			if (finished) return;
			if (matchesKey(data, "escape")) {
				finish(undefined);
				return;
			}
			if (matchesKey(data, "tab")) {
				// Three states: the task list, the conversation it belongs to, then the answer field.
				focus = focus === "tasks" ? "conversation" : focus === "conversation" ? "input" : "tasks";
				refresh();
				return;
			}
			if (focus === "input") {
				input.handleInput(data);
				return;
			}
			if (focus === "conversation" && !matchesKey(data, "up") && !matchesKey(data, "down")) {
				// The conversation pane reads; up and down still switch tasks.
				return;
			}
			if (matchesKey(data, "up")) {
				moveTask(-1);
				return;
			}
			if (matchesKey(data, "down")) {
				moveTask(1);
				return;
			}
			const decision = currentDecision();
			const optionCount = (decision?.options.length ?? 0) + (answers.length > 0 ? 1 : 0);
			if (optionCount > 0 && (matchesKey(data, "return") || matchesKey(data, "enter"))) {
				if (optionIndex >= 0) {
					// The pseudo row past the options repeats the previous answer; the digit-guard in
					// submit only accepts rows 1..options.length, so it cannot be reached by number.
					if (decision && optionIndex === decision.options.length) submit(SAME_AS_PREVIOUS);
					else submit(`${optionIndex + 1}`);
				}
				return;
			}
			if (data.length === 1 && data >= "1" && data <= "9") {
				const index = Number(data) - 1;
				if (index < optionCount) optionIndex = index;
				refresh();
			}
		},
		invalidate(): void {
			cachedLines = undefined;
			input.invalidate();
		},
		dispose(): void {
			finished = true;
		},
	};
}
