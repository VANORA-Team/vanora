/**
 * Pending-decision view: tasks on the left, the selected task's conversation on the right, one
 * answer window below. It is a view of its own, not a dialog inside the chat: it never blocks the
 * orchestrator, every answer goes straight to the orchestrator item it answers, and its draft,
 * selection and "same as previous" memory live in a host-owned state object, so closing the view or
 * switching to another view loses nothing.
 *
 * The view is a scroll document of its own, built the same way as the chat and the read-only
 * transcript: a stack of themed rows the transcript host scrolls, so switching tasks never resizes
 * the pane. The conversation pane is the answer surface, ask-style: the cursor moves over the option
 * rows and enter submits the picked option on the spot. The answer window is a component of its own
 * that the host installs in the editor slot, like the main input pane; it is the path for answers
 * that deviate from the offered options, not the routine way to answer.
 */

import {
	type Component,
	type Focusable,
	getKeybindings,
	HStack,
	Input,
	Spacer,
	truncateToWidth,
	VirtualStack,
	wrapTextWithAnsi,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import { CONFIRM_ANSWERS } from "../../../core/task-tree.ts";
import type { Theme } from "../theme/theme.ts";
import { keyHint } from "./keybinding-hints.ts";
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
	focus: "tasks" | "conversation" | "input";
	/** Option row under the cursor in the task list focus, or -1. */
	optionIndex: number;
	/** Typed but unsent answer per task key. */
	drafts: Map<string, string>;
	/** Last answer per question kind (category when there is no kind), for "same as previous". */
	previousAnswers: Map<string, string>;
}

export function createPendingWindowState(): PendingWindowState {
	return { focus: "tasks", optionIndex: -1, drafts: new Map(), previousAnswers: new Map() };
}

/** "Same as previous" only reuses an answer to the same kind of question. */
export function previousAnswerKey(question: Pick<PendingWindowQuestion, "kind" | "category">): string {
	return question.kind ?? question.category;
}

/** Kinds whose answer only means something against this item's own options: a delivery or merge gate. */
const OPTION_BOUND_KINDS: Readonly<Record<string, true>> = {
	delivery: true,
	landing_request: true,
	landing_land: true,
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
	const historyOf = (key: string): PendingWindowTask["history"] =>
		answered
			.filter((item) => keyOf(item) === key && item.answer !== undefined)
			.map((item) => ({ question: item.question, answer: item.answer ?? "" }));
	const byKey = new Map<string, PendingSourceItem[]>();
	for (const item of open) {
		if (item.answer !== undefined) continue;
		byKey.set(keyOf(item), [...(byKey.get(keyOf(item)) ?? []), item]);
	}
	const entries = [...byKey].map(([key, items]) => {
		const ordered = [...items].sort((a, b) => RANK[a.blocking] - RANK[b.blocking] || a.createdAt - b.createdAt);
		const first = ordered[0]!;
		return {
			oldest: Math.min(...items.map((item) => item.createdAt)),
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
	/** The view hands the keyboard to the answer window (focus reached the answer stop). */
	onFocusAnswer?: () => void;
	/** The answer window hands the keyboard back to the conversation pane. */
	onFocusView?: () => void;
	/** Leave the view; nothing is discarded. */
	onClose: () => void;
}

/** The view the transcript host shows: title, hints, and the task list beside the conversation. */
export type PendingWindowComponent = VirtualStack & Focusable & { handleInput(data: string): void; refresh(): void };

/** The answer window the host installs in the editor slot while the view is open. */
export type PendingAnswerComponent = Component & Focusable;

export interface PendingWindowPair {
	view: PendingWindowComponent;
	answer: PendingAnswerComponent;
}

/**
 * The scroll document of the pending view. Children render at the document width like the chat
 * transcript's rows; the columns are rebuilt on a width change and re-render on every invalidation,
 * reading the live tasks and focus state.
 */
export class PendingWindowView extends VirtualStack {
	private readonly hint: () => string;
	private readonly body: Component;
	private readonly delegate: Pick<PendingWindowComponent, "handleInput" | "refresh">;
	private focusedValue = false;
	private builtWidth?: number;

	constructor(
		title: () => string,
		hint: () => string,
		body: Component,
		delegate: Pick<PendingWindowComponent, "handleInput" | "refresh">,
	) {
		super();
		this.hint = hint;
		this.body = body;
		this.delegate = delegate;
		this.addChild(new ThemedText(title, 1, 0));
		this.addChild(new ThemedText(() => this.hint(), 1, 0));
		this.addChild(new Spacer(1));
		this.addChild(this.body);
	}

	override render(width: number): string[] {
		const safeWidth = Math.max(1, Math.floor(width));
		if (this.builtWidth !== safeWidth) {
			this.builtWidth = safeWidth;
			this.invalidate();
		}
		return super.render(safeWidth);
	}

	get focused(): boolean {
		return this.focusedValue;
	}

	set focused(value: boolean) {
		this.focusedValue = value;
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
 * The answer field as an independent window: a single-line input the host puts in the editor slot,
 * where the main input pane lives. Tab hands the keyboard back to the view; every other key goes to
 * the input, whose value is synced into the host-owned draft of the selected task.
 */
export class PendingAnswerWindow implements Component, Focusable {
	private readonly input: Input;
	private readonly onTab: () => void;
	private readonly onChanged: () => void;
	private focusedValue = false;

	constructor(input: Input, onTab: () => void, onChanged: () => void) {
		this.input = input;
		this.onTab = onTab;
		this.onChanged = onChanged;
	}

	get focused(): boolean {
		return this.focusedValue;
	}

	set focused(value: boolean) {
		this.focusedValue = value;
		this.input.focused = value;
	}

	render(width: number): string[] {
		return this.input.render(width);
	}

	handleInput(data: string): void {
		if (getKeybindings().matches(data, "tui.input.tab")) {
			this.onTab();
			return;
		}
		this.input.handleInput(data);
		this.onChanged();
	}

	invalidate(): void {
		this.input.invalidate();
	}
}

export function createPendingWindow(options: PendingWindowOptions): PendingWindowPair {
	const { tui, theme, state } = options;
	let tasks = options.load();
	let submitting = false;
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

	/** Keep the selection on a listed task and the answer field on that task's draft. */
	function reconcile(): void {
		if (!selectedTask()) {
			state.selectedKey = tasks[0]?.key;
			state.optionIndex = -1;
		}
		loadDraft();
	}

	/** A restored draft goes in as a paste, which leaves the cursor at its end for typing on. */
	function loadDraft(): void {
		const draft = state.selectedKey === undefined ? "" : (state.drafts.get(state.selectedKey) ?? "");
		if (input.getValue() === draft) return;
		input.setValue("");
		if (draft) input.handleInput(`\x1b[200~${draft}\x1b[201~`);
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
		update();
	}

	/** Move the option cursor over the options, the "same as previous" row and the supplement row. */
	function moveOption(delta: number): void {
		const task = selectedTask();
		if (!task?.open) return;
		const count = optionCount(task.open) + 1;
		state.optionIndex =
			state.optionIndex < 0 ? (delta > 0 ? 0 : count - 1) : (state.optionIndex + delta + count) % count;
		update();
	}

	function renderTaskList(width: number): string[] {
		if (tasks.length === 0) return [theme.fg("muted", t("orchestrator.pending.none"))];
		return tasks.map((task) => {
			const selected = task.key === state.selectedKey;
			const marker = selected && state.focus === "tasks" ? "▌" : " ";
			const blocking = task.blocking === "global" ? " ●" : task.blocking === "task" ? " ◐" : "";
			const queued = task.queued > 0 ? ` +${task.queued}` : "";
			// Truncate by display width: code-unit slicing lets wide characters overflow the column.
			const line = truncateToWidth(`${marker} ${task.title}${queued}${blocking}`, Math.max(1, width));
			if (selected) return theme.fg("accent", line);
			return task.open ? line : theme.fg("muted", line);
		});
	}

	function renderConversation(width: number): string[] {
		const task = selectedTask();
		const lineWidth = Math.max(1, width - GUTTER.length);
		const gutter = theme.fg("border", GUTTER);
		const guttered = (line: string): string => gutter + line;
		const wrapped = (text: string): string[] => wrapTextWithAnsi(text, lineWidth).map(guttered);
		const lines: string[] = [];
		for (const entry of task?.history ?? []) {
			lines.push(...wrapped(theme.fg("muted", `Q: ${entry.question}`)));
			lines.push(...wrapped(theme.fg("accent", `A: ${entry.answer}`)));
		}
		const question = task?.open;
		if (!question) {
			lines.push(
				guttered(theme.fg("muted", t(task ? "orchestrator.pending.noneForTask" : "orchestrator.pending.none"))),
			);
			return lines;
		}
		lines.push(...wrapped(question.question));
		if (question.blocksWhat.length > 0) {
			lines.push(
				guttered(theme.fg("warning", t("orchestrator.pending.blocks", { what: question.blocksWhat.join(" · ") }))),
			);
		}
		const cursorOn = (index: number): boolean => state.focus === "conversation" && state.optionIndex === index;
		for (const [index, option] of question.options.entries()) {
			const label = `${cursorOn(index) ? "›" : " "} ${index + 1}) ${option.label}${option.effect ? ` — ${option.effect}` : ""}`;
			for (const line of wrapTextWithAnsi(label, lineWidth)) {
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
			lines.push(guttered(cursorOn(index) ? theme.fg("accent", label) : theme.fg("muted", label)));
		}
		const supplementIndex = optionCount(question);
		const supplementLabel = `${cursorOn(supplementIndex) ? "›" : " "} ${supplementIndex + 1}) ${t("orchestrator.pending.supplement")}`;
		lines.push(
			guttered(cursorOn(supplementIndex) ? theme.fg("accent", supplementLabel) : theme.fg("muted", supplementLabel)),
		);
		return lines;
	}

	function body(): Component {
		// The columns read the live state on every render, so invalidation is a no-op here; the
		// surrounding view drives when the body redraws.
		const columnsComponent = (render: (width: number) => string[]): Component => ({
			render,
			invalidate: () => {},
		});
		return {
			render: (width: number): string[] => {
				// A one-cell margin on both sides, so the columns line up with the title and hints.
				const inner = Math.max(1, width - 2);
				const left = Math.max(LEFT_MIN_WIDTH, Math.min(LEFT_MAX_WIDTH, Math.floor(inner / 3)));
				// The columns are rebuilt per render: the stack is cheap and the split tracks the width.
				const columns = new HStack(
					[
						{
							component: columnsComponent(renderTaskList),
							basis: left,
							grow: 0,
							shrink: 1,
							minSize: LEFT_MIN_WIDTH,
						},
						{ component: columnsComponent(renderConversation), basis: 0, grow: 1, shrink: 1, minSize: 4 },
					],
					{ gap: 1 },
				);
				return columns.render(inner).map((line) => ` ${line}`);
			},
			invalidate: () => {},
		};
	}

	function hintLine(): string {
		const parts: string[] = [
			state.focus === "tasks"
				? t("orchestrator.pending.focusTasks")
				: state.focus === "conversation"
					? t("orchestrator.pending.focusConversation")
					: t("orchestrator.pending.focusInput"),
		];
		// Enter on an option row answers on the spot, so the hint covers it; only the task list stop
		// needs its own confirm hint.
		if (state.focus === "tasks") parts.push(keyHint("tui.select.confirm", t("orchestrator.pending.toConversation")));
		parts.push(
			t("orchestrator.pending.hint"),
			keyHint("app.orchestrator.agentView.back", t("orchestrator.pending.close")),
		);
		return parts.join(" · ");
	}

	function handleViewInput(data: string): void {
		const kb = getKeybindings();
		if (kb.matches(data, "app.orchestrator.agentView.back") || kb.matches(data, "tui.select.cancel")) {
			options.onClose();
			return;
		}
		if (kb.matches(data, "tui.input.tab")) {
			// Three stops: the task list, the conversation it belongs to, then the answer window.
			state.focus = state.focus === "tasks" ? "conversation" : "input";
			// Entering the conversation puts the cursor on the first row, so enter answers at once.
			if (state.focus === "conversation" && state.optionIndex < 0 && selectedTask()?.open) {
				state.optionIndex = 0;
			}
			if (state.focus === "input") options.onFocusAnswer?.();
			update();
			return;
		}
		if (state.focus === "conversation") {
			const question = selectedTask()?.open;
			// The cursor spans the option rows, the "same as previous" row and the supplement row;
			// enter answers the picked row on the spot, the supplement row hands over to the window.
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
				options.onFocusAnswer?.();
				update();
				return;
			}
			if (data.length === 1 && data >= "1" && data <= "9") {
				const index = Number(data) - 1;
				if (question && index < optionCount(question)) state.optionIndex = index;
				update();
			}
			return;
		}
		if (kb.matches(data, "tui.select.up")) {
			moveTask(-1);
			return;
		}
		if (kb.matches(data, "tui.select.down")) {
			moveTask(1);
			return;
		}
		// Enter leaves the task list for the conversation, where the options are answered.
		if (kb.matches(data, "tui.select.confirm")) {
			state.focus = "conversation";
			if (state.optionIndex < 0 && selectedTask()?.open) state.optionIndex = 0;
			update();
		}
	}

	const view = new PendingWindowView(
		() => theme.bold(theme.fg("accent", t("orchestrator.pending.title"))),
		hintLine,
		body(),
		// Function declarations hoist, so both closures are defined even though the factory calls
		// `refresh` and `handleInput` only after construction.
		{ handleInput: handleViewInput, refresh: refreshView },
	);

	function refreshView(): void {
		tasks = options.load();
		reconcile();
		update();
	}

	input.onSubmit = (value) => submit(value);
	input.onEscape = () => {
		state.focus = "conversation";
		options.onFocusView?.();
		update();
	};

	const answer = new PendingAnswerWindow(
		input,
		() => {
			state.focus = "tasks";
			options.onFocusView?.();
			update();
		},
		() => {
			if (state.selectedKey === undefined) return;
			const value = input.getValue();
			if (value) state.drafts.set(state.selectedKey, value);
			else state.drafts.delete(state.selectedKey);
			update();
		},
	);

	reconcile();

	return { view, answer };
}
