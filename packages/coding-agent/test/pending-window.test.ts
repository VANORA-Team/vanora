import { setKeybindings, stripTerminalSequences, type TUI } from "@vanora/tui";
import { beforeAll, beforeEach, describe, expect, test, vi } from "vitest";
import { setLocale } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import {
	createPendingWindow,
	groupPendingDecisions,
	type PendingWindowResult,
	type PendingWindowTask,
} from "../src/modes/interactive/components/pending-window.ts";
import { initTheme, theme } from "../src/modes/interactive/theme/theme.ts";

const tab = "\t";
const enter = "\r";
const esc = "\x1b";

function window(tasks: PendingWindowTask[]) {
	const done = vi.fn<(result: PendingWindowResult) => void>();
	const tui = { requestRender: vi.fn() } as unknown as TUI;
	const component = createPendingWindow(tui, theme, tasks, done);
	component.focused = true;
	return {
		component,
		done,
		text: (width = 80) => stripTerminalSequences(component.render(width).join("\n")),
		input: (...keys: string[]) => {
			for (const key of keys) component.handleInput?.(key);
		},
	};
}

const tasks: PendingWindowTask[] = [
	{
		key: "lead-1/t-1",
		title: "保存按钮",
		decisions: [{ id: "p-1", question: "用哪个接口？", options: [] }],
	},
	{
		key: "lead-2/t-1",
		title: "导出格式",
		decisions: [{ id: "p-2", question: "CSV 还是 JSON？", options: ["CSV", "JSON"] }],
	},
];

beforeAll(() => initTheme("dark"));
beforeEach(() => {
	setLocale("en");
	setKeybindings(new KeybindingsManager());
});

describe("pending window", () => {
	test("groups decisions by task and titles them", () => {
		const grouped = groupPendingDecisions(
			[
				{ ownerId: "lead-1", item: { id: "p-1", taskId: "t-1", question: "用哪个接口？", options: [] } },
				{ ownerId: "lead-2", item: { id: "p-2", taskId: "t-1", question: "CSV？", options: [] } },
			],
			new Map([["t-1", "保存按钮"]]),
		);
		expect(grouped.map((task) => task.key)).toEqual(["lead-1/t-1", "lead-2/t-1"]);
		expect(grouped[0]?.decisions).toHaveLength(1);
	});

	test("shows the task list, the open question and the answer field", () => {
		const p = window(tasks);
		const text = p.text();
		expect(text).toContain("保存按钮");
		expect(text).toContain("导出格式");
		expect(text).toContain("用哪个接口？");
	});

	test("answers one decision, advances to the next task and finishes", () => {
		const p = window(tasks);
		p.input(tab, tab, "n", "o", "w", enter);
		p.input("2", enter);
		expect(p.done).toHaveBeenCalledWith([
			{ id: "p-1", answer: "now" },
			{ id: "p-2", answer: "JSON" },
		]);
	});

	test("dismissing resolves with undefined", () => {
		const p = window(tasks);
		p.input(esc);
		expect(p.done).toHaveBeenCalledWith(undefined);
	});

	test("keeps the answered conversation readable above the open question", () => {
		const p = window(tasks);
		p.input(tab, tab, "n", "o", "w", enter);
		// The first task is fully answered; the list still reaches it so its exchange stays visible.
		p.input(tab, tab, "\x1b[A");
		const text = p.text();
		expect(text).toContain("Q: 用哪个接口？");
		expect(text).toContain("A: now");
	});

	test("the repeat-previous row answers with the previous option", () => {
		const p = window(tasks);
		// Answer the first stateless question so a previous answer exists for the second one.
		p.input(tab, tab, "y", "e", "s", enter);
		// Back to the task list, key 3 selects the pseudo row past the two options, and Enter
		// repeats the previous answer.
		p.input(tab, "3", enter);
		expect(p.done).toHaveBeenCalledWith([
			{ id: "p-1", answer: "yes" },
			{ id: "p-2", answer: "yes" },
		]);
	});

	test("cycles the task list, the conversation and the answer field", () => {
		const p = window(tasks);
		p.input(tab);
		expect(p.text()).toContain("Conversation");
		p.input(tab);
		expect(p.text()).toContain("Answer");
		p.input(tab);
		expect(p.text()).toContain("Task list");
	});

	test("puts cross-task decisions first and marks blocking ones", () => {
		const grouped = groupPendingDecisions(
			[
				{ ownerId: "lead-1", item: { id: "p-1", taskId: "t-1", question: "Q1", blocking: "none", options: [] } },
				{ ownerId: "lead-2", item: { id: "p-2", question: "Q2", blocking: "global", options: [] } },
			],
			new Map([["t-1", "保存按钮"]]),
		);
		expect(grouped[0]?.key).toBe("__cross__");
		expect(grouped[0]?.blocking).toBe("global");

		const p = window(grouped);
		expect(p.text()).toContain("Cross-task");
		expect(p.text()).toContain("●");
	});
});
