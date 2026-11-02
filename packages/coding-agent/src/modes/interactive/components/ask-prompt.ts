/**
 * Question prompt used by `ctx.ui.ask()`: one tab per question plus a submit tab, with optional
 * multi-select choices and a built-in custom answer input.
 */

import {
	type Component,
	type Focusable,
	Input,
	Key,
	matchesKey,
	type TUI,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	visibleWidth,
	wrapTextWithAnsi,
} from "@vanora/tui";
import type { AskQuestion } from "../../../core/extensions/types.ts";
import { t } from "../../../core/i18n/index.ts";
import type { Theme } from "../theme/theme.ts";
import { keyHint } from "./keybinding-hints.ts";

export interface AskPromptOptions {
	signal?: AbortSignal;
	timeout?: number;
}

function headerOf(question: AskQuestion, index: number): string {
	return question.header?.trim() || `Q${index + 1}`;
}

function selectedAnswers(
	questions: AskQuestion[],
	selection: ReadonlyArray<ReadonlySet<number>>,
	customAnswers: readonly string[],
): string[][] {
	return questions.map((question, index) =>
		[...(selection[index] ?? [])]
			.sort((left, right) => left - right)
			.map((optionIndex) =>
				optionIndex === question.options.length ? customAnswers[index] : question.options[optionIndex]?.label,
			)
			.filter((label): label is string => label !== undefined),
	);
}

/**
 * Render questions in the editor slot and resolve with selected labels and custom text per question, or
 * `undefined` when the user dismisses the prompt, the signal aborts, or the timeout expires.
 */
export function createAskPrompt(
	tui: TUI,
	theme: Theme,
	questions: AskQuestion[],
	done: (answers: string[][] | undefined) => void,
	options?: AskPromptOptions,
): Component & Focusable & { dispose(): void } {
	const isMultiQuestion = questions.length > 1;
	const submitTab = questions.length;
	const totalTabs = isMultiQuestion ? questions.length + 1 : 1;
	let currentTab = 0;
	let optionIndex = 0;
	let cachedLines: string[] | undefined;
	let cachedWidth: number | undefined;
	let clickableRows: Array<{ row: number; startColumn: number; endColumn: number; action: () => void }> = [];
	const selection: Set<number>[] = questions.map(() => new Set<number>());
	const customAnswers = questions.map(() => "");
	const inputs = questions.map(() => new Input());
	let editing = false;
	let focused = false;
	let finished = false;
	let timeoutId: ReturnType<typeof setTimeout> | undefined;

	const finish = (answers: string[][] | undefined) => {
		if (finished) return;
		finished = true;
		if (timeoutId) clearTimeout(timeoutId);
		options?.signal?.removeEventListener("abort", onAbort);
		done(answers);
	};

	const onAbort = () => finish(undefined);
	options?.signal?.addEventListener("abort", onAbort, { once: true });
	if (options?.timeout) timeoutId = setTimeout(() => finish(undefined), options.timeout);
	if (options?.signal?.aborted) queueMicrotask(() => finish(undefined));

	function refresh(): void {
		for (const [index, input] of inputs.entries()) {
			input.focused = focused && editing && index === currentTab;
		}
		cachedLines = undefined;
		clickableRows = [];
		tui.requestRender();
	}

	function currentQuestion(): AskQuestion | undefined {
		return currentTab < questions.length ? questions[currentTab] : undefined;
	}

	function allAnswered(): boolean {
		return selection.every((chosen) => chosen.size > 0);
	}

	function advanceAfterAnswer(): void {
		if (!isMultiQuestion) {
			finish(selectedAnswers(questions, selection, customAnswers));
			return;
		}
		currentTab = Math.min(currentTab + 1, submitTab);
		optionIndex = 0;
		refresh();
	}

	function editCustomAnswer(): void {
		editing = true;
		const input = inputs[currentTab];
		input.setValue(customAnswers[currentTab]);
		input.onSubmit = (value) => {
			const answer = value.trim();
			if (!answer) return;
			customAnswers[currentTab] = answer;
			if (currentQuestion()?.multiple !== true) selection[currentTab].clear();
			selection[currentTab].add(questions[currentTab].options.length);
			editing = false;
			advanceAfterAnswer();
		};
		input.onEscape = () => {
			editing = false;
			refresh();
		};
		refresh();
	}

	function confirmCurrentOption(): void {
		const question = currentQuestion();
		if (!question) return;
		if (optionIndex === question.options.length) {
			editCustomAnswer();
			return;
		}
		if (question.multiple === true) {
			if (selection[currentTab].size === 0) selection[currentTab].add(optionIndex);
			advanceAfterAnswer();
			return;
		}
		selection[currentTab] = new Set([optionIndex]);
		advanceAfterAnswer();
	}

	function toggleCurrentOption(): void {
		const question = currentQuestion();
		if (!question) return;
		if (optionIndex === question.options.length && !customAnswers[currentTab]) {
			editCustomAnswer();
			return;
		}
		if (question.multiple !== true) {
			selection[currentTab] = new Set([optionIndex]);
		} else if (selection[currentTab].has(optionIndex)) {
			selection[currentTab].delete(optionIndex);
		} else {
			selection[currentTab].add(optionIndex);
		}
		refresh();
	}

	function submit(): void {
		if (allAnswered()) finish(selectedAnswers(questions, selection, customAnswers));
	}

	function activateTab(index: number): void {
		currentTab = index;
		if (index === submitTab) submit();
		else optionIndex = 0;
		refresh();
	}

	function handleInput(data: string): void {
		if (finished) return;
		if (editing) {
			inputs[currentTab].handleInput(data);
			refresh();
			return;
		}
		if (matchesKey(data, Key.escape)) {
			finish(undefined);
			return;
		}

		if (isMultiQuestion) {
			if (matchesKey(data, Key.tab) || matchesKey(data, Key.right)) {
				currentTab = (currentTab + 1) % totalTabs;
				optionIndex = 0;
				refresh();
				return;
			}
			if (matchesKey(data, Key.shift("tab")) || matchesKey(data, Key.left)) {
				currentTab = (currentTab - 1 + totalTabs) % totalTabs;
				optionIndex = 0;
				refresh();
				return;
			}
		}

		if (currentTab === submitTab) {
			if (matchesKey(data, Key.enter)) submit();
			return;
		}

		const question = currentQuestion();
		if (!question) return;

		if (matchesKey(data, Key.up)) {
			optionIndex = Math.max(0, optionIndex - 1);
			refresh();
			return;
		}
		if (matchesKey(data, Key.down)) {
			optionIndex = Math.min(question.options.length, optionIndex + 1);
			refresh();
			return;
		}
		if (matchesKey(data, Key.space)) {
			toggleCurrentOption();
			return;
		}
		if (matchesKey(data, Key.enter)) {
			confirmCurrentOption();
		}
	}

	function render(width: number): string[] {
		if (cachedLines && cachedWidth === width) return cachedLines;

		const lines: string[] = [];
		const hitRows: typeof clickableRows = [];
		const renderWidth = Math.max(1, width);

		function addWrapped(text: string): void {
			lines.push(...wrapTextWithAnsi(text, renderWidth));
		}

		function addWrappedWithPrefix(prefix: string, text: string): void {
			const prefixWidth = visibleWidth(prefix);
			if (prefixWidth >= renderWidth) {
				addWrapped(prefix + text);
				return;
			}
			const wrapped = wrapTextWithAnsi(text, renderWidth - prefixWidth);
			const continuationPrefix = " ".repeat(prefixWidth);
			for (let index = 0; index < wrapped.length; index++) {
				lines.push(`${index === 0 ? prefix : continuationPrefix}${wrapped[index]}`);
			}
		}

		lines.push(theme.fg("accent", "─".repeat(renderWidth)));

		if (isMultiQuestion) {
			const tabSegments: Array<{ index: number | undefined; text: string }> = [{ index: undefined, text: "← " }];
			for (let index = 0; index < questions.length; index++) {
				const active = index === currentTab;
				const answered = selection[index].size > 0;
				const label = headerOf(questions[index], index);
				const box = answered ? "■" : "□";
				const color = answered ? "success" : "muted";
				const text = ` ${box} ${label} `;
				tabSegments.push({
					index,
					text: `${active ? theme.bg("selectedBg", theme.fg("text", text)) : theme.fg(color, text)} `,
				});
			}
			const submitText = " ✓ Submit ";
			tabSegments.push({
				index: submitTab,
				text: `${currentTab === submitTab ? theme.bg("selectedBg", theme.fg("text", submitText)) : theme.fg(allAnswered() ? "success" : "dim", submitText)} →`,
			});

			const tabContentWidth = Math.max(1, renderWidth - 1);
			let tabLine = "";
			let tabColumn = 1;
			const flushTabLine = (): void => {
				lines.push(` ${tabLine}`);
				tabLine = "";
				tabColumn = 1;
			};
			for (const segment of tabSegments) {
				const segmentWidth = visibleWidth(segment.text);
				if (segmentWidth <= tabContentWidth - (tabColumn - 1)) {
					const row = lines.length;
					const startColumn = tabColumn;
					tabLine += segment.text;
					tabColumn += segmentWidth;
					if (segment.index !== undefined && segmentWidth > 0) {
						const tabIndex = segment.index;
						hitRows.push({
							row,
							startColumn,
							endColumn: tabColumn,
							action: () => activateTab(tabIndex),
						});
					}
					continue;
				}
				if (tabLine) flushTabLine();
				for (const wrapped of wrapTextWithAnsi(segment.text, tabContentWidth)) {
					const row = lines.length;
					const wrappedWidth = visibleWidth(wrapped);
					lines.push(` ${wrapped}`);
					if (segment.index !== undefined && wrappedWidth > 0) {
						const tabIndex = segment.index;
						hitRows.push({
							row,
							startColumn: 1,
							endColumn: Math.min(renderWidth, 1 + wrappedWidth),
							action: () => activateTab(tabIndex),
						});
					}
				}
				tabColumn = 1;
			}
			if (tabLine || lines.length === 1) flushTabLine();
			lines.push("");
		}

		if (currentTab === submitTab) {
			addWrappedWithPrefix(" ", theme.fg("accent", theme.bold(t("ask.readyToSubmit"))));
			lines.push("");
			const answers = selectedAnswers(questions, selection, customAnswers);
			for (const [index, question] of questions.entries()) {
				const labels = answers[index] ?? [];
				const answer = labels.length > 0 ? labels.join(", ") : t("ask.unanswered");
				addWrappedWithPrefix(
					" ",
					`${theme.fg("muted", `${headerOf(question, index)}: `)}${theme.fg(labels.length > 0 ? "text" : "warning", answer)}`,
				);
			}
			lines.push("");
			const submitRow = lines.length;
			addWrappedWithPrefix(
				" ",
				allAnswered() ? theme.fg("success", t("ask.pressEnter")) : theme.fg("warning", t("ask.answerAll")),
			);
			hitRows.push({ row: submitRow, startColumn: 0, endColumn: renderWidth, action: submit });
		} else {
			const question = currentQuestion();
			if (question) {
				addWrappedWithPrefix(" ", theme.fg("text", question.question));
				lines.push("");
				for (let index = 0; index <= question.options.length; index++) {
					const optionRow = lines.length;
					const option = question.options[index] ?? {
						label: t("ask.customAnswer"),
						description: customAnswers[currentTab] || t("ask.customAnswerDescription"),
					};
					const chosen = selection[currentTab].has(index);
					const cursor = index === optionIndex;
					const marker = question.multiple === true ? (chosen ? "◉" : "○") : chosen ? "●" : "○";
					const prefix = cursor ? theme.fg("accent", "> ") : "  ";
					const label = `${index + 1}. ${marker} ${option.label}`;
					addWrappedWithPrefix(prefix, theme.fg(cursor || chosen ? "accent" : "text", label));
					hitRows.push({
						row: optionRow,
						startColumn: 0,
						endColumn: renderWidth,
						action: () => {
							optionIndex = index;
							if (index === question.options.length) {
								editCustomAnswer();
							} else if (question.multiple === true) {
								toggleCurrentOption();
							} else {
								selection[currentTab] = new Set([index]);
								refresh();
							}
						},
					});
					if (option.description) {
						addWrappedWithPrefix("     ", theme.fg("muted", option.description));
					}
				}
				if (editing) {
					lines.push("");
					// Custom answer text is rendered inline and has no child component mouse hitbox.
					lines.push(...inputs[currentTab].render(renderWidth));
				}
			}
		}

		lines.push("");
		if (editing) {
			addWrappedWithPrefix(
				" ",
				`${keyHint("tui.input.submit", t("common.confirm"))} • ${keyHint("tui.select.cancel", t("ask.backToOptions"))}`,
			);
		} else if (currentTab !== submitTab) {
			const multiple = currentQuestion()?.multiple === true;
			const help = isMultiQuestion
				? `Tab/←→ navigate • ↑↓ select${multiple ? " • Space toggle" : ""} • Enter confirm • Esc cancel`
				: `↑↓ select${multiple ? " • Space toggle" : ""} • Enter confirm • Esc cancel`;
			addWrappedWithPrefix(" ", theme.fg("dim", help));
		}
		lines.push(theme.fg("accent", "─".repeat(renderWidth)));

		clickableRows = hitRows;
		cachedWidth = width;
		cachedLines = lines;
		return lines;
	}

	function handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		if (
			event.type !== "click" ||
			event.button !== "left" ||
			event.y < 0 ||
			event.y >= event.height ||
			event.x < 0 ||
			event.x >= event.width
		) {
			return undefined;
		}
		const hit = clickableRows.find(
			(range) => range.row === event.y && event.x >= range.startColumn && event.x < range.endColumn,
		);
		if (!hit) return undefined;
		hit.action();
		return { handled: true, focus: true, render: true };
	}

	return {
		get focused() {
			return focused;
		},
		set focused(value: boolean) {
			focused = value;
			refresh();
		},
		render,
		invalidate: () => {
			cachedLines = undefined;
			clickableRows = [];
		},
		handleInput,
		handleMouse,
		dispose: () => {
			if (timeoutId) clearTimeout(timeoutId);
			options?.signal?.removeEventListener("abort", onAbort);
		},
	};
}
