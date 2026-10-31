import { CURSOR_MARKER, setKeybindings, stripTerminalSequences, type TUI, visibleWidth } from "@vanora/tui";
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from "vitest";
import type { AskQuestion } from "../src/core/extensions/types.ts";
import { setLocale } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { type AskPromptOptions, createAskPrompt } from "../src/modes/interactive/components/ask-prompt.ts";
import { initTheme, theme } from "../src/modes/interactive/theme/theme.ts";

const question: AskQuestion = {
	question: "Which database?",
	header: "Database",
	options: [{ label: "SQLite" }, { label: "Postgres" }],
};
const down = "\x1b[B";
const up = "\x1b[A";
const enter = "\r";
const esc = "\x1b";

function prompt(questions: AskQuestion[] = [question], options?: AskPromptOptions) {
	const done = vi.fn<(answers: string[][] | undefined) => void>();
	const tui = { requestRender: vi.fn() } as unknown as TUI;
	const component = createAskPrompt(tui, theme, questions, done, options);
	component.focused = true;
	return {
		component,
		done,
		input: (...keys: string[]) => {
			for (const key of keys) component.handleInput?.(key);
		},
		text: (width = 80) => stripTerminalSequences(component.render(width).join("\n")),
	};
}

describe("ask prompt custom answers", () => {
	beforeAll(() => initTheme("dark"));
	beforeEach(() => {
		setLocale("en");
		setKeybindings(new KeybindingsManager());
	});
	afterEach(() => {
		vi.useRealTimers();
		setLocale("en");
		setKeybindings(new KeybindingsManager());
	});

	test("keeps predefined single-choice answers working", () => {
		const p = prompt();
		expect(p.text()).toContain("Custom answer");
		p.input(down, enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["Postgres"]]);
	});

	test("submits typed Chinese text without changing the model's options", () => {
		setLocale("zh");
		const p = prompt();
		expect(p.text()).toContain("自定义回复");
		p.input(down, down, enter, "  使用 MySQL 数据库  ", enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["使用 MySQL 数据库"]]);
		expect(question.options).toEqual([{ label: "SQLite" }, { label: "Postgres" }]);
	});

	test("rejects empty replies and lets Escape return to the choices", () => {
		const p = prompt();
		p.input(down, down, enter, enter, "   ", enter);
		expect(p.done).not.toHaveBeenCalled();
		p.input(esc);
		expect(p.done).not.toHaveBeenCalled();
		p.input(up, enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["Postgres"]]);
	});

	test("preserves spaces, cursor editing and bracketed paste", () => {
		const p = prompt();
		p.input(down, down, enter, "My SQL", "\x1b[D", "\x7f", "\x1b[200~SQL 数据库\x1b[201~", enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["My SSQL 数据库L"]]);
	});

	test("combines selected options with custom text in a multi-select answer", () => {
		const p = prompt([{ ...question, multiple: true }]);
		p.input(" ", down, down, enter, "MySQL too", enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["SQLite", "MySQL too"]]);
	});

	test("retains custom replies across tabs and allows editing before submission", () => {
		const p = prompt([question, { ...question, header: "Backup" }]);
		p.input(down, down, enter, "MySQL", enter, down, enter);
		expect(p.done).not.toHaveBeenCalled();
		expect(p.text()).toContain("Database: MySQL");
		expect(p.text()).toContain("Backup: Postgres");
		p.input("\t", down, down, enter, "\x05", " cluster", enter, "\t", enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["MySQL cluster"], ["Postgres"]]);
	});

	test("does not save cancelled edits to an existing custom answer", () => {
		const p = prompt([question, question]);
		p.input(down, down, enter, "MySQL", enter, "\x1b[Z", down, down, enter, "\x15", "discard this", esc);
		p.input("\t", enter, enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["MySQL"], ["SQLite"]]);
	});

	test("can deselect custom text while keeping other multi-select choices", () => {
		const p = prompt([{ ...question, multiple: true }, question]);
		p.input(" ", down, down, enter, "MySQL", enter, "\x1b[Z", down, down, " ", up, up, enter, enter, enter);
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["SQLite"], ["SQLite"]]);
	});

	test("does not allow unanswered questions to be submitted", () => {
		const p = prompt([question, question]);
		p.input(down, down, enter, "MySQL", enter, "\t", enter);
		expect(p.done).not.toHaveBeenCalled();
		expect(p.text()).toContain("Answer every question");
	});

	test("propagates focus to the text input for IME positioning", () => {
		const p = prompt();
		p.input(down, down, enter);
		expect(p.component.render(80).join("\n")).toContain(CURSOR_MARKER);
		p.component.focused = false;
		expect(p.component.render(80).join("\n")).not.toContain(CURSOR_MARKER);
		p.component.focused = true;
		p.input(esc);
		expect(p.component.render(80).join("\n")).not.toContain(CURSOR_MARKER);
	});

	test("uses configurable text-input submit and cancel bindings", () => {
		setKeybindings(new KeybindingsManager({ "tui.input.submit": "ctrl+s", "tui.select.cancel": "ctrl+q" }));
		const p = prompt();
		p.input(down, down, enter, "MySQL", enter);
		expect(p.done).not.toHaveBeenCalled();
		p.input("\x11");
		expect(p.done).not.toHaveBeenCalled();
		p.input(enter, "MySQL", "\x13");
		expect(p.done).toHaveBeenCalledExactlyOnceWith([["MySQL"]]);
	});

	test("wraps and resizes the input without exceeding the terminal width", () => {
		const p = prompt();
		p.input(down, down, enter, "中文自定义回复 ".repeat(20));
		p.component.render(80);
		for (const width of [24, 12, 5, 1]) {
			for (const line of p.component.render(width)) expect(visibleWidth(line)).toBeLessThanOrEqual(width);
		}
	});

	test("aborts during text editing and ignores later input", () => {
		const controller = new AbortController();
		const p = prompt([question], { signal: controller.signal });
		p.input(down, down, enter, "MySQL");
		controller.abort();
		p.input(enter, esc);
		expect(p.done).toHaveBeenCalledExactlyOnceWith(undefined);
	});

	test("times out during text editing", () => {
		vi.useFakeTimers();
		const p = prompt([question], { timeout: 100 });
		p.input(down, down, enter, "MySQL");
		vi.advanceTimersByTime(100);
		expect(p.done).toHaveBeenCalledExactlyOnceWith(undefined);
		p.component.dispose();
	});
});
