/**
 * Pending-decision view: tasks on the left, the selected task's conversation on the right, the
 * answer surface inside the conversation pane. It is a view of its own, not a dialog inside the
 * chat: it never blocks the orchestrator, every answer goes straight to the orchestrator item it
 * answers, and its draft, selection and "same as previous" memory live in a host-owned state
 * object, so closing the view or switching to another view loses nothing.
 *
 * The view fills the transcript viewport and keeps independent scroll positions for its two columns,
 * so scrolling one side never moves the other. The conversation pane is the sole answer surface,
 * ask-style: the cursor moves over the
 * option rows and enter submits the picked option on the spot, the arrows switch the selected task,
 * and enter on the supplement row turns the pane in place into a single-line input (the list stays,
 * enter submits, escape returns to the list). The main editor below the pane stays the root
 * conversation's input: tab hands it the keyboard to interject, which closes the view and jumps
 * back to the chat.
 */

import {
	type Component,
	Container,
	type Focusable,
	getKeybindings,
	HStack,
	Input,
	Spacer,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	truncateToWidth,
	type VirtualDocument,
	wrapTextWithAnsi,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import { CONFIRM_ANSWERS } from "../../../core/task-tree.ts";
import type { Theme } from "../theme/theme.ts";
import { keyHint, keyHints } from "./keybinding-hints.ts";
import { ThemedText } from "./themed-text.ts";

type Blocking = "global" | "task" | "none";

export interface PendingWindowOption {
	label: string;
	/** What choosing this option does, in the asker's words. */
	effect?: string;
	/** A branch where this option is already implemented and checked. */
	branch?: string;
}

/** The one open question of a task. */
export interface PendingWindowQuestion {
	id: string;
	question: string;
	kind?: string;
	category: string;
	options: PendingWindowOption[];
	blocking: Blocking;
	/** What the answer gates, e.g. "start work" or "land on mainline". */
	blocksWhat: string[];
}

/** One entry of the left column: a task, or the pinned cross-task entry. */
export interface PendingWindowTask {
	/** The task id, or {@link CROSS_TASK_KEY} for decisions that belong to no task. */
	key: string;
	title: string;
	blocking: Blocking;
	/** Answered exchanges, oldest first. */
	history: { question: string; answer: string }[];
	open?: PendingWindowQuestion;
	/** Open cross-task decisions waiting behind the shown one. */
	queued: number;
}

/**
 * View state the host keeps for the whole session. The window reads and writes it, but never owns
 * it, so a closed or hidden window resumes exactly where the user left it.
 */
export interface PendingWindowState {
	selectedKey?: string;
	focus: "conversation" | "input";
	/** Option row under the cursor in the conversation pane, or -1 when the task has no open question. */
	optionIndex: number;
	/** Typed but unsent answer per task key. */
	drafts: Map<string, string>;
	/** Last answer per question kind (category when there is no kind), for "same as previous". */
	previousAnswers: Map<string, string>;
}

export function createPendingWindowState(): PendingWindowState {
	return { focus: "conversation", optionIndex: 0, drafts: new Map(), previousAnswers: new Map() };
}

/** "Same as previous" only reuses an answer to the same kind of question. */
export function previousAnswerKey(question: Pick<PendingWindowQuestion, "kind" | "category">): string {
	return question.kind ?? question.category;
}

/** Kinds whose answer only means something against this item's own options: the delivery gate. */
const OPTION_BOUND_KINDS: Readonly<Record<string, true>> = {
	delivery: true,
};

/**
 * Whether a remembered answer can be offered for this question. A gate's answer is only reused when
 * it is one of this item's option labels or a plain confirmation; another task's "批准：方案X" would
 * otherwise read as a rejection here.
 */
export function reusableAnswer(
	question: Pick<PendingWindowQuestion, "kind" | "options">,
	previous: string | undefined,
): string | undefined {
	if (previous === undefined || !question.kind || !OPTION_BOUND_KINDS[question.kind]) return previous;
	const text = previous.trim();
	if (CONFIRM_ANSWERS.has(text.toLowerCase())) return previous;
	return question.options.some((option) => option.label === text) ? previous : undefined;
}

export const CROSS_TASK_KEY = "__cross__";

const LEFT_MIN_WIDTH = 16;
const LEFT_MAX_WIDTH = 28;
/** The vertical rule the conversation pane draws in front of its lines; the stack adds the gap. */
const GUTTER = "│ ";
const RANK: Readonly<Record<Blocking, number>> = { global: 0, task: 1, none: 2 };

interface PendingSourceItem {
	id: string;
	taskId?: string;
	category: string;
	kind?: string;
	question: string;
	blocking: Blocking;
	blocksWhat?: readonly string[];
	createdAt: number;
	answer?: string;
	options: readonly { label: string; effect?: string; branch?: string }[];
}

/**
 * Build the left column from the orchestrator's open and answered items. Only tasks with an open
 * question are listed (the cross-task entry pinned first), ordered by blocking level, then by how
 * long they have waited. The selected task stays listed after its question is answered, so its
 * conversation remains readable.
 */
export function groupPendingDecisions(
	open: readonly PendingSourceItem[],
	answered: readonly PendingSourceItem[],
	titles: ReadonlyMap<string, string>,
	selectedKey?: string,
): PendingWindowTask[] {
	const keyOf = (item: PendingSourceItem): string => item.taskId ?? CROSS_TASK_KEY;
	const titleOf = (key: string): string =>
		key === CROSS_TASK_KEY
			? t("orchestrator.pending.crossTask")
			: (titles.get(key) ?? t("orchestrator.pending.untitled"));
	const histories = new Map<string, PendingWindowTask["history"]>();
	for (const item of answered) {
		if (item.answer === undefined) continue;
		const key = keyOf(item);
		let history = histories.get(key);
		if (!history) {
			history = [];
			histories.set(key, history);
		}
		history.push({ question: item.question, answer: item.answer });
	}
	const historyOf = (key: string): PendingWindowTask["history"] => histories.get(key) ?? [];
	const byKey = new Map<string, PendingSourceItem[]>();
	for (const item of open) {
		if (item.answer !== undefined) continue;
		const key = keyOf(item);
		let items = byKey.get(key);
		if (!items) {
			items = [];
			byKey.set(key, items);
		}
		items.push(item);
	}
	const entries = [...byKey].map(([key, items]) => {
		const ordered = [...items].sort((a, b) => RANK[a.blocking] - RANK[b.blocking] || a.createdAt - b.createdAt);
		const first = ordered[0]!;
		return {
			oldest: items.reduce((oldest, item) => Math.min(oldest, item.createdAt), Number.POSITIVE_INFINITY),
			task: {
				key,
				title: titleOf(key),
				blocking: first.blocking,
				history: historyOf(key),
				open: {
					id: first.id,
					question: first.question,
					...(first.kind === undefined ? {} : { kind: first.kind }),
					category: first.category,
					options: first.options.map((option) => ({
						label: option.label,
						...(option.effect ? { effect: option.effect } : {}),
						...(option.branch ? { branch: option.branch } : {}),
					})),
					blocking: first.blocking,
					blocksWhat: [...(first.blocksWhat ?? [])],
				},
				queued: items.length - 1,
			} satisfies PendingWindowTask,
		};
	});
	entries.sort((left, right) => {
		if (left.task.key === CROSS_TASK_KEY || right.task.key === CROSS_TASK_KEY) {
			return left.task.key === CROSS_TASK_KEY ? -1 : 1;
		}
		return RANK[left.task.blocking] - RANK[right.task.blocking] || left.oldest - right.oldest;
	});
	const tasks: PendingWindowTask[] = entries.map((entry) => entry.task);
	if (selectedKey !== undefined && !byKey.has(selectedKey)) {
		const history = historyOf(selectedKey);
		if (history.length > 0) {
			tasks.push({ key: selectedKey, title: titleOf(selectedKey), blocking: "none", history, queued: 0 });
		}
	}
	return tasks;
}

export interface PendingWindowOptions {
	tui: { requestRender(): void };
	theme: Theme;
	/** Host-owned view state; see {@link PendingWindowState}. */
	state: PendingWindowState;
	/** Current window data, re-read on every refresh. */
	load: () => PendingWindowTask[];
	/** Deliver one answer right away; resolves true once the orchestrator accepted it. */
	onAnswer: (question: PendingWindowQuestion, answer: string) => Promise<boolean>;
	/** Tab hands the keyboard to the host's main editor, the interjection surface. */
	onFocusEditor?: () => void;
	/** Leave the view; nothing is discarded. */
	onClose: () => void;
	/** Visible transcript rows, so the two panes can scroll inside the fixed page. */
	viewportHeight?: () => number;
}

/** The view the transcript host shows: title, hints, and the task list beside the conversation. */
export type PendingWindowComponent = Container &
	VirtualDocument &
	Focusable & { handleInput(data: string): void; refresh(): void; onFocusChange?(focused: boolean): void };

/**
 * Fixed-height page shown in the transcript slot. Its columns handle wheel scrolling independently;
 * the outer transcript scroller therefore has no long document to lay out or repaint.
 */
export class PendingWindowView extends Container implements VirtualDocument, Focusable {
	private readonly title: ThemedText;
	private readonly hint: ThemedText;
	private readonly spacer = new Spacer(1);
	private readonly body: (width: number, height: number) => string[];
	private readonly bodyMouse: (event: TuiMouseEvent, headerHeight: number) => TuiMouseEventResult | undefined;
	private readonly viewportHeight: () => number;
	private readonly delegate: Pick<PendingWindowComponent, "handleInput" | "refresh" | "onFocusChange">;
	private focusedValue = false;

	constructor(
		title: () => string,
		hint: () => string,
		viewportHeight: () => number,
		body: (width: number, height: number) => string[],
		bodyMouse: (event: TuiMouseEvent, headerHeight: number) => TuiMouseEventResult | undefined,
		delegate: Pick<PendingWindowComponent, "handleInput" | "refresh" | "onFocusChange">,
	) {
		super();
		this.title = new ThemedText(title, 1, 0);
		this.hint = new ThemedText(hint, 1, 0);
		this.viewportHeight = viewportHeight;
		this.body = body;
		this.bodyMouse = bodyMouse;
		this.delegate = delegate;
		this.addChild(this.title);
		this.addChild(this.hint);
		this.addChild(this.spacer);
	}

	private headerLines(width: number): string[] {
		return [...this.title.render(width), ...this.hint.render(width), ...this.spacer.render(width)];
	}

	measureLines(_width: number): number {
		// The page stays inside the transcript viewport; the columns own the scrolling below it.
		return Math.max(1, Math.floor(this.viewportHeight()) || 24);
	}

	headerHeight(width: number): number {
		return this.headerLines(Math.max(1, Math.floor(width))).length;
	}

	renderLines(width: number, start: number, end: number): string[] {
		const safeWidth = Math.max(1, Math.floor(width));
		const totalHeight = this.measureLines(safeWidth);
		const header = this.headerLines(safeWidth);
		const bodyHeight = Math.max(0, totalHeight - header.length);
		const body = this.body(safeWidth, bodyHeight).slice(0, bodyHeight);
		while (body.length < bodyHeight) body.push("");
		const page = [...header, ...body].slice(0, totalHeight);
		return page.slice(Math.max(0, start), Math.min(totalHeight, end));
	}

	override render(width: number): string[] {
		return this.renderLines(width, 0, this.measureLines(width));
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (event.type !== "wheel" || event.wheelDelta === 0) return undefined;
		const headerHeight = this.headerLines(Math.max(1, event.width)).length;
		if (event.y < headerHeight || event.y >= event.height) return undefined;
		const result = this.bodyMouse(event, headerHeight);
		if (!result) return undefined;
		return {
			...result,
			handled: true,
			target: {
				component: this,
				originX: event.screenX - event.x,
				originY: event.screenY - event.y,
				width: event.width,
				height: event.height,
			},
		};
	}

	get focused(): boolean {
		return this.focusedValue;
	}

	set focused(value: boolean) {
		this.focusedValue = value;
		this.delegate.onFocusChange?.(value);
		this.invalidate();
	}

	handleInput(data: string): void {
		this.delegate.handleInput(data);
	}

	refresh(): void {
		this.delegate.refresh();
	}
}

/**
 * The answer field lives inside the pane, ask-style: when the focus is on the supplement row and
 * enter is pressed, the pane appends a single-line input below the list; enter submits, escape
 * hands the keyboard back to the option list. The typed value is synced into the host-owned draft
 * of the selected task on every keystroke.
 */
export function createPendingWindow(options: PendingWindowOptions): PendingWindowComponent {
	const { tui, theme, state } = options;
	let tasks = options.load();
	let submitting = false;
	let leftScrollTop = 0;
	let revealLeftSelection = true;
	let revealRightFocus = true;
	const rightScrollTops = new Map<string, number>();
	type HistoryLine = { color: "muted" | "accent"; text: string };
	const historyLineCache = new WeakMap<PendingWindowTask, Map<number, HistoryLine[]>>();
	const input = new Input({
		placeholder: t("orchestrator.pending.placeholder"),
		placeholderStyle: (text) => theme.fg("muted", text),
	});

	function update(): void {
		view.invalidate();
		tui.requestRender();
	}

	function selectedTask(): PendingWindowTask | undefined {
		return tasks.find((task) => task.key === state.selectedKey);
	}

	/** Keep the selection on a listed task, the cursor on its first row, and the draft in the field. */
	function reconcile(): void {
		if (!selectedTask()) {
			state.selectedKey = tasks[0]?.key;
			state.optionIndex = -1;
			revealLeftSelection = true;
		}
		// The cursor belongs on the first row of an open question, so enter answers at once.
		if (selectedTask()?.open && state.optionIndex < 0) state.optionIndex = 0;
		loadDraft();
	}

	/** A restored draft goes in as a paste, which leaves the cursor at its end for typing on. */
	function loadDraft(): void {
		const draft = state.selectedKey === undefined ? "" : (state.drafts.get(state.selectedKey) ?? "");
		if (input.getValue() === draft) return;
		input.setValue("");
		if (draft) input.handleInput(`\x1b[200~${draft}\x1b[201~`);
	}

	/** Mirror the field's value into the host-owned draft of the selected task. */
	function syncDraft(): void {
		if (state.selectedKey === undefined) return;
		const value = input.getValue();
		if (value) state.drafts.set(state.selectedKey, value);
		else state.drafts.delete(state.selectedKey);
	}

	function previousAnswer(question: PendingWindowQuestion | undefined): string | undefined {
		return question ? reusableAnswer(question, state.previousAnswers.get(previousAnswerKey(question))) : undefined;
	}

	/** Option rows past the real options: the "same as previous" row exists only with a match. */
	function optionCount(question: PendingWindowQuestion | undefined): number {
		if (!question) return 0;
		return question.options.length + (previousAnswer(question) === undefined ? 0 : 1);
	}

	function resolveAnswer(question: PendingWindowQuestion, value: string): string | undefined {
		const text = value.trim();
		if (!text) return undefined;
		const numeric = Number(text);
		if (Number.isInteger(numeric) && numeric >= 1) {
			if (numeric <= question.options.length) return question.options[numeric - 1]!.label;
			const previous = previousAnswer(question);
			if (numeric === question.options.length + 1 && previous !== undefined) return previous;
		}
		return text;
	}

	function submit(value: string): void {
		const task = selectedTask();
		const question = task?.open;
		if (!task || !question || submitting) return;
		const answer = resolveAnswer(question, value);
		if (answer === undefined) return;
		submitting = true;
		void options
			.onAnswer(question, answer)
			.then((accepted) => {
				if (!accepted) return;
				state.previousAnswers.set(previousAnswerKey(question), answer);
				state.drafts.delete(task.key);
				state.optionIndex = -1;
				// The answer is delivered, so the pane returns to the option list of the next question.
				state.focus = "conversation";
				const order = tasks.map((candidate) => candidate.key);
				const from = order.indexOf(task.key);
				tasks = options.load();
				// The next open question below the answered one takes the answer field, wrapping around;
				// the answered task stays listed so its conversation remains readable.
				if (!selectedTask()?.open) {
					const after = [...order.slice(from + 1), ...order.slice(0, from)];
					const next =
						after.find((key) => tasks.some((candidate) => candidate.key === key && candidate.open)) ??
						tasks.find((candidate) => candidate.open)?.key;
					if (next !== undefined) state.selectedKey = next;
				}
				reconcile();
				revealLeftSelection = true;
				revealRightFocus = true;
			})
			.finally(() => {
				submitting = false;
				update();
			});
	}

	function moveTask(delta: number): void {
		if (tasks.length === 0) return;
		const index = Math.max(
			0,
			tasks.findIndex((task) => task.key === state.selectedKey),
		);
		state.selectedKey = tasks[(index + delta + tasks.length) % tasks.length]!.key;
		state.optionIndex = -1;
		reconcile();
		revealLeftSelection = true;
		revealRightFocus = true;
		update();
	}

	/** Move the option cursor over the options, the "same as previous" row and the supplement row. */
	function moveOption(delta: number): void {
		const task = selectedTask();
		if (!task?.open) return;
		const count = optionCount(task.open) + 1;
		state.optionIndex =
			state.optionIndex < 0 ? (delta > 0 ? 0 : count - 1) : (state.optionIndex + delta + count) % count;
		revealRightFocus = true;
		update();
	}

	function renderTaskList(width: number, height: number): string[] {
		if (height <= 0) return [];
		if (revealLeftSelection) {
			const selectedIndex = tasks.findIndex((task) => task.key === state.selectedKey);
			if (selectedIndex >= 0) {
				if (selectedIndex < leftScrollTop) leftScrollTop = selectedIndex;
				else if (selectedIndex >= leftScrollTop + height) leftScrollTop = selectedIndex - height + 1;
			}
			revealLeftSelection = false;
		}
		const rowCount = Math.max(1, tasks.length);
		leftScrollTop = Math.max(0, Math.min(Math.max(0, rowCount - height), leftScrollTop));
		if (tasks.length === 0)
			return [theme.fg("muted", t("orchestrator.pending.none")), ...Array(Math.max(0, height - 1)).fill("")];
		return tasks.slice(leftScrollTop, leftScrollTop + height).map((task) => {
			const selected = task.key === state.selectedKey;
			const marker = selected ? "▌" : " ";
			const blocking = task.blocking === "global" ? " ●" : task.blocking === "task" ? " ◐" : "";
			const queued = task.queued > 0 ? ` +${task.queued}` : "";
			// Truncate by display width: code-unit slicing lets wide characters overflow the column.
			const line = truncateToWidth(`${marker} ${task.title}${queued}${blocking}`, Math.max(1, width));
			if (selected) return theme.fg("accent", line);
			return task.open ? line : theme.fg("muted", line);
		});
	}

	function historyLines(task: PendingWindowTask, lineWidth: number): HistoryLine[] {
		let byWidth = historyLineCache.get(task);
		if (!byWidth) {
			byWidth = new Map();
			historyLineCache.set(task, byWidth);
		}
		let lines = byWidth.get(lineWidth);
		if (lines) return lines;
		lines = [];
		for (const entry of task.history) {
			lines.push(
				...wrapTextWithAnsi(`Q: ${entry.question}`, lineWidth).map((text) => ({ color: "muted" as const, text })),
			);
			lines.push(
				...wrapTextWithAnsi(`A: ${entry.answer}`, lineWidth).map((text) => ({ color: "accent" as const, text })),
			);
		}
		byWidth.set(lineWidth, lines);
		return lines;
	}

	function conversationSuffix(
		task: PendingWindowTask | undefined,
		lineWidth: number,
	): { lines: string[]; focusLine?: number } {
		const gutter = theme.fg("border", GUTTER);
		const guttered = (line: string): string => gutter + line;
		const wrapped = (text: string): string[] => wrapTextWithAnsi(text, lineWidth).map(guttered);
		const lines: string[] = [];
		const question = task?.open;
		if (!question) {
			lines.push(
				guttered(theme.fg("muted", t(task ? "orchestrator.pending.noneForTask" : "orchestrator.pending.none"))),
			);
			return { lines };
		}
		lines.push(...wrapped(question.question));
		if (question.blocksWhat.length > 0) {
			lines.push(
				guttered(theme.fg("warning", t("orchestrator.pending.blocks", { what: question.blocksWhat.join(" · ") }))),
			);
		}
		const cursorOn = (index: number): boolean => state.focus === "conversation" && state.optionIndex === index;
		let focusLine: number | undefined;
		for (const [index, option] of question.options.entries()) {
			const label = `${cursorOn(index) ? "›" : " "} ${index + 1}) ${option.label}${option.effect ? ` — ${option.effect}` : ""}`;
			const optionLines = wrapTextWithAnsi(label, lineWidth);
			if (cursorOn(index)) focusLine = lines.length;
			for (const line of optionLines) {
				lines.push(guttered(cursorOn(index) ? theme.fg("accent", line) : line));
			}
			if (option.branch)
				lines.push(
					guttered(theme.fg("dim", `     ${t("orchestrator.pending.branch", { branch: option.branch })}`)),
				);
		}
		const previous = previousAnswer(question);
		if (previous !== undefined) {
			const index = question.options.length;
			const label = `${cursorOn(index) ? "›" : " "} ${index + 1}) ${t("orchestrator.pending.sameAsPrevious", { answer: previous })}`;
			if (cursorOn(index)) focusLine = lines.length;
			lines.push(guttered(cursorOn(index) ? theme.fg("accent", label) : theme.fg("muted", label)));
		}
		const supplementIndex = optionCount(question);
		const supplementLabel = `${cursorOn(supplementIndex) ? "›" : " "} ${supplementIndex + 1}) ${t("orchestrator.pending.supplement")}`;
		if (cursorOn(supplementIndex)) focusLine = lines.length;
		lines.push(
			guttered(cursorOn(supplementIndex) ? theme.fg("accent", supplementLabel) : theme.fg("muted", supplementLabel)),
		);
		// Inline editing: the list stays and the single-line field is appended below it.
		if (state.focus === "input") {
			const inputLines = input.render(lineWidth);
			focusLine = lines.length;
			for (const line of inputLines) lines.push(guttered(line));
		}
		return focusLine === undefined ? { lines } : { lines, focusLine };
	}

	function columnWidths(width: number): { inner: number; left: number; right: number } {
		const inner = Math.max(1, width - 2);
		const left = Math.max(LEFT_MIN_WIDTH, Math.min(LEFT_MAX_WIDTH, Math.floor(inner / 3)));
		return { inner, left, right: Math.max(4, inner - left - 1) };
	}

	function renderConversation(width: number, height: number): string[] {
		if (height <= 0) return [];
		const task = selectedTask();
		const key = task?.key ?? "";
		const lineWidth = Math.max(1, width - GUTTER.length);
		const history = task ? historyLines(task, lineWidth) : [];
		const suffix = conversationSuffix(task, lineWidth);
		const totalLines = history.length + suffix.lines.length;
		const maxTop = Math.max(0, totalLines - height);
		let scrollTop = Math.max(0, Math.min(maxTop, rightScrollTops.get(key) ?? 0));
		if (revealRightFocus && suffix.focusLine !== undefined) {
			const focusLine = history.length + suffix.focusLine;
			if (focusLine < scrollTop) scrollTop = focusLine;
			else if (focusLine >= scrollTop + height) scrollTop = focusLine - height + 1;
			scrollTop = Math.max(0, Math.min(maxTop, scrollTop));
		}
		revealRightFocus = false;
		rightScrollTops.set(key, scrollTop);
		const start = scrollTop;
		const end = start + height;
		const gutter = theme.fg("border", GUTTER);
		const visible = history
			.slice(start, Math.min(end, history.length))
			.map(({ color, text }) => gutter + theme.fg(color, text));
		if (end > history.length)
			visible.push(...suffix.lines.slice(Math.max(0, start - history.length), end - history.length));
		while (visible.length < height) visible.push("");
		return visible;
	}

	function renderBody(width: number, height: number): string[] {
		if (height <= 0) return [];
		const { inner, left, right } = columnWidths(width);
		const leftLines = renderTaskList(left, height);
		while (leftLines.length < height) leftLines.push("");
		const rightLines = renderConversation(right, height);
		while (rightLines.length < height) rightLines.push("");
		const fixed = (lines: string[]): Component => ({ render: () => lines, invalidate: () => {} });
		const columns = new HStack(
			[
				{ component: fixed(leftLines), basis: left, grow: 0, shrink: 1, minSize: LEFT_MIN_WIDTH },
				{ component: fixed(rightLines), basis: 0, grow: 1, shrink: 1, minSize: 4 },
			],
			{ gap: 1 },
		);
		return columns.render(inner).map((line) => ` ${line}`);
	}

	function handleBodyMouse(event: TuiMouseEvent, headerHeight: number): TuiMouseEventResult | undefined {
		const delta = event.wheelDelta ?? 0;
		if (delta === 0) return undefined;
		const height = Math.max(0, event.height - headerHeight);
		if (height === 0) return { handled: true };
		const { left, right } = columnWidths(event.width);
		if (event.x < 1 + left) {
			const rowCount = Math.max(1, tasks.length);
			leftScrollTop = Math.max(0, Math.min(Math.max(0, rowCount - height), leftScrollTop + delta));
			revealLeftSelection = false;
		} else {
			const task = selectedTask();
			const key = task?.key ?? "";
			const lineWidth = Math.max(1, right - GUTTER.length);
			const totalLines =
				(task ? historyLines(task, lineWidth).length : 0) + conversationSuffix(task, lineWidth).lines.length;
			const maxTop = Math.max(0, totalLines - height);
			rightScrollTops.set(key, Math.max(0, Math.min(maxTop, (rightScrollTops.get(key) ?? 0) + delta)));
			revealRightFocus = false;
		}
		update();
		return { handled: true };
	}

	function hintLine(): string {
		if (state.focus === "input") {
			return [
				keyHint("tui.input.submit", t("common.confirm")),
				keyHint("tui.select.cancel", t("orchestrator.pending.backToOptions")),
			].join(" · ");
		}
		const parts: string[] = [
			t("orchestrator.pending.hint"),
			keyHints(
				["app.orchestrator.pending.prevTask", "app.orchestrator.pending.nextTask"],
				t("orchestrator.pending.switchTask"),
			),
			keyHint("tui.input.tab", t("orchestrator.pending.toEditor")),
			keyHint("app.orchestrator.agentView.back", t("orchestrator.pending.close")),
		];
		return parts.join(" · ");
	}

	function handleViewInput(data: string): void {
		const kb = getKeybindings();
		if (state.focus === "input") {
			// Inline editing: the field owns the keys, and its escape hands them back to the list.
			input.handleInput(data);
			syncDraft();
			update();
			return;
		}
		if (kb.matches(data, "app.orchestrator.agentView.back") || kb.matches(data, "tui.select.cancel")) {
			options.onClose();
			return;
		}
		if (kb.matches(data, "tui.input.tab")) {
			// The main editor is the interjection surface: hand it the keyboard; the host closes the
			// view when its submit lands.
			options.onFocusEditor?.();
			return;
		}
		if (kb.matches(data, "app.orchestrator.pending.prevTask")) {
			moveTask(-1);
			return;
		}
		if (kb.matches(data, "app.orchestrator.pending.nextTask")) {
			moveTask(1);
			return;
		}
		const question = selectedTask()?.open;
		// The cursor spans the option rows, the "same as previous" row and the supplement row;
		// enter answers the picked row on the spot, the supplement row starts the inline field.
		if (kb.matches(data, "tui.select.up")) {
			moveOption(-1);
			return;
		}
		if (kb.matches(data, "tui.select.down")) {
			moveOption(1);
			return;
		}
		if (kb.matches(data, "tui.select.confirm")) {
			if (question && state.optionIndex >= 0 && state.optionIndex < optionCount(question)) {
				submit(`${state.optionIndex + 1}`);
				return;
			}
			state.focus = "input";
			input.focused = true;
			revealRightFocus = true;
			loadDraft();
			update();
			return;
		}
		if (data.length === 1 && data >= "1" && data <= "9") {
			const index = Number(data) - 1;
			if (question && index < optionCount(question)) {
				state.optionIndex = index;
				revealRightFocus = true;
			}
			update();
		}
	}

	const view = new PendingWindowView(
		() => theme.bold(theme.fg("accent", t("orchestrator.pending.title"))),
		hintLine,
		options.viewportHeight ?? (() => 24),
		renderBody,
		handleBodyMouse,
		// Function declarations hoist, so both closures are defined even though the factory calls
		// `refresh` and `handleInput` only after construction.
		{
			handleInput: handleViewInput,
			refresh: refreshView,
			// The blinking cursor follows the view's focus: the field only looks editable while the
			// pane has the keyboard and the user is editing.
			onFocusChange: (focused) => {
				input.focused = focused && state.focus === "input";
			},
		},
	);

	function refreshView(): void {
		tasks = options.load();
		reconcile();
		revealLeftSelection = true;
		revealRightFocus = true;
		update();
	}

	input.onSubmit = (value) => submit(value);
	// Escape inside the field returns to the option list; escape in the list closes the view.
	input.onEscape = () => {
		state.focus = "conversation";
		revealRightFocus = true;
		update();
	};

	reconcile();

	return view;
}
