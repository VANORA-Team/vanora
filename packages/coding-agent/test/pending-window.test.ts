import { setKeybindings, stripTerminalSequences } from "@vanora/tui";
import { beforeAll, beforeEach, describe, expect, test, vi } from "vitest";
import { setLocale, t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import {
	CROSS_TASK_KEY,
	createPendingWindow,
	createPendingWindowState,
	groupPendingDecisions,
	type PendingWindowQuestion,
	type PendingWindowState,
	reusableAnswer,
} from "../src/modes/interactive/components/pending-window.ts";
import { initTheme, theme } from "../src/modes/interactive/theme/theme.ts";

const tab = "\t";
const enter = "\r";
const esc = "\x1b";
const left = "\x1b[D";
const right = "\x1b[C";
const down = "\x1b[B";

interface Item {
	id: string;
	taskId?: string;
	category: "acceptance" | "plan";
	kind?: string;
	question: string;
	blocking: "global" | "task" | "none";
	blocksWhat?: string[];
	createdAt: number;
	answer?: string;
	options: { label: string; effect?: string; branch?: string }[];
}

const titles = new Map([
	["t-1", "保存按钮"],
	["t-2", "导出格式"],
]);

function item(partial: Partial<Item> & { id: string }): Item {
	return {
		taskId: "t-1",
		category: "plan",
		kind: "question",
		question: "?",
		blocking: "task",
		createdAt: 1,
		options: [],
		...partial,
	};
}

/** A tiny in-memory orchestrator: answering an item moves it from open to answered. */
function harness(items: Item[], state: PendingWindowState = createPendingWindowState()) {
	const answered: Item[] = [];
	const answer = vi.fn(async (question: PendingWindowQuestion, value: string) => {
		const index = items.findIndex((candidate) => candidate.id === question.id);
		if (index < 0) return false;
		answered.push({ ...items[index]!, answer: value });
		items.splice(index, 1);
		return true;
	});
	const close = vi.fn();
	const make = () =>
		createPendingWindow({
			tui: { requestRender: vi.fn() },
			theme,
			state,
			load: () => groupPendingDecisions(items, answered, titles, state.selectedKey),
			onAnswer: answer,
			onClose: close,
		});
	let pair = make();
	pair.view.focused = true;
	pair.answer.focused = true;
	return {
		state,
		answer,
		close,
		answered,
		text: (width = 90) => stripTerminalSequences(pair.view.render(width).join("\n")),
		input: async (...keys: string[]) => {
			for (const key of keys) {
				// The keyboard follows the focus stop: typing lands in the answer window.
				if (state.focus === "input") pair.answer.handleInput?.(key);
				else pair.view.handleInput?.(key);
			}
			// Let a submitted answer settle before the next key.
			await Promise.resolve();
			await Promise.resolve();
		},
		/** Close and reopen the window over the same host state. */
		reopen: () => {
			pair = make();
			pair.view.focused = true;
			pair.answer.focused = true;
		},
	};
}

beforeAll(() => initTheme("dark"));
beforeEach(() => {
	setLocale("en");
	setKeybindings(new KeybindingsManager());
});

describe("pending window", () => {
	test("lists tasks only, pins cross-task items, then orders by blocking level and wait time", () => {
		const grouped = groupPendingDecisions(
			[
				item({ id: "p-1", taskId: "t-1", blocking: "none", createdAt: 1 }),
				item({ id: "p-2", taskId: "t-2", blocking: "task", createdAt: 5 }),
				item({ id: "p-3", taskId: undefined, blocking: "none", createdAt: 9 }),
				item({ id: "p-4", taskId: undefined, blocking: "global", createdAt: 10 }),
			],
			[],
			titles,
		);
		expect(grouped.map((task) => task.key)).toEqual([CROSS_TASK_KEY, "t-2", "t-1"]);
		// One cross-task entry shows its most blocking item; the rest wait behind it.
		expect(grouped[0]?.open?.id).toBe("p-4");
		expect(grouped[0]?.queued).toBe(1);
	});

	test("shows the conversation, the options with their effect and branch, and what the answer blocks", () => {
		const p = harness(
			[
				item({
					id: "p-2",
					question: "CSV or JSON?",
					blocksWhat: ["start work"],
					options: [{ label: "CSV", effect: "smaller files", branch: "vanora/export-csv" }, { label: "JSON" }],
				}),
			],
			undefined,
		);
		p.answered.push(item({ id: "p-1", question: "Which endpoint?", answer: "/save" }));
		p.reopen();
		const text = p.text();
		expect(text).toContain("保存按钮");
		expect(text).toContain("Q: Which endpoint?");
		expect(text).toContain("A: /save");
		expect(text).toContain("CSV or JSON?");
		expect(text).toContain("1) CSV — smaller files");
		expect(text).toContain(t("orchestrator.pending.branch", { branch: "vanora/export-csv" }));
		expect(text).toContain(t("orchestrator.pending.blocks", { what: "start work" }));
	});

	test("delivers each answer on its own and moves to the next open question", async () => {
		const p = harness([
			item({ id: "p-1", taskId: "t-1", question: "Which endpoint?", createdAt: 1 }),
			item({
				id: "p-2",
				taskId: "t-2",
				question: "CSV or JSON?",
				createdAt: 2,
				options: [{ label: "CSV" }, { label: "JSON" }],
			}),
		]);
		await p.input(tab, "n", "o", "w", enter);
		expect(p.answer).toHaveBeenCalledTimes(1);
		expect(p.answer.mock.calls[0]?.[0].id).toBe("p-1");
		expect(p.answer.mock.calls[0]?.[1]).toBe("now");
		expect(p.state.selectedKey).toBe("t-2");

		await p.input("2", enter);
		expect(p.answer).toHaveBeenCalledTimes(2);
		expect(p.answer.mock.calls[1]?.[1]).toBe("JSON");
		expect(p.close).not.toHaveBeenCalled();
	});

	test("keeps the draft, the selected task and the focus when the window closes and reopens", async () => {
		const p = harness([
			item({ id: "p-1", taskId: "t-1", createdAt: 1 }),
			item({ id: "p-2", taskId: "t-2", question: "CSV or JSON?", createdAt: 2 }),
		]);
		await p.input(right, tab, "h", "a", "l", "f");
		// Escape in the answer window hands the keyboard back to the pane; escape again closes.
		await p.input(esc, esc);
		expect(p.close).toHaveBeenCalledOnce();
		expect(p.answer).not.toHaveBeenCalled();

		p.reopen();
		expect(p.state.selectedKey).toBe("t-2");
		expect(p.state.focus).toBe("conversation");
		await p.input(tab);
		await p.input(" ", "d", "o", "n", "e", enter);
		expect(p.answer.mock.calls[0]?.[1]).toBe("half done");
	});

	test("escape in the answer window hands the keyboard back to the pane instead of closing", async () => {
		const p = harness([item({ id: "p-1", question: "Which endpoint?" })]);
		await p.input(tab);
		expect(p.state.focus).toBe("input");
		await p.input(esc);
		expect(p.state.focus).toBe("conversation");
		expect(p.close).not.toHaveBeenCalled();
		await p.input(esc);
		expect(p.close).toHaveBeenCalledOnce();
	});

	test("repeats the previous answer only for a question of the same kind", async () => {
		const p = harness([
			item({ id: "p-1", taskId: "t-1", kind: "question", createdAt: 1 }),
			item({
				id: "p-2",
				taskId: "t-2",
				kind: "question",
				createdAt: 2,
				options: [{ label: "CSV" }, { label: "JSON" }],
			}),
			item({ id: "p-3", taskId: undefined, kind: "landing_request", createdAt: 3 }),
		]);
		// The cross-task landing question is pinned first; answer the two task questions after it.
		await p.input(right, tab, "y", "e", "s", enter);
		expect(p.answer.mock.calls[0]?.[1]).toBe("yes");
		expect(p.text()).toContain(t("orchestrator.pending.sameAsPrevious", { answer: "yes" }));
		// Back into the conversation: key 3 is the row past the two options, and Enter repeats "yes".
		await p.input(tab, "3", enter);
		expect(p.answer.mock.calls[1]?.[0].id).toBe("p-2");
		expect(p.answer.mock.calls[1]?.[1]).toBe("yes");

		// The landing question is another kind, so no "same as previous" row is offered.
		p.state.selectedKey = CROSS_TASK_KEY;
		p.reopen();
		expect(p.text()).not.toContain(t("orchestrator.pending.sameAsPrevious", { answer: "yes" }));
	});

	test("offers a previous delivery answer only when it is this delivery's option or a plain confirmation", async () => {
		const delivery = (id: string, taskId: string, createdAt: number, candidate: string) =>
			item({
				id,
				taskId,
				kind: "delivery",
				createdAt,
				options: [{ label: `批准：${candidate}` }, { label: "修改" }],
			});
		const p = harness([delivery("p-1", "t-1", 1, "方案X"), delivery("p-2", "t-2", 2, "方案Y")]);
		await p.input(tab, "1", enter);
		expect(p.answer.mock.calls[0]?.[1]).toBe("批准：方案X");
		// Another task's candidate would read as a rejection here, so it is not offered.
		expect(p.text()).not.toContain(t("orchestrator.pending.sameAsPrevious", { answer: "批准：方案X" }));
		expect(reusableAnswer({ kind: "delivery", options: [{ label: "批准：方案Y" }] }, "批准：方案X")).toBeUndefined();
		expect(reusableAnswer({ kind: "delivery", options: [{ label: "批准：方案Y" }] }, "批准")).toBe("批准");
		expect(reusableAnswer({ kind: "landing_land", options: [{ label: "修改" }] }, "修改")).toBe("修改");
		expect(reusableAnswer({ kind: "question", options: [] }, "随便")).toBe("随便");
	});

	test("keeps the answered task's conversation readable", async () => {
		const p = harness([item({ id: "p-1", question: "Which endpoint?" })]);
		await p.input(tab, "n", "o", "w", enter);
		const text = p.text();
		expect(text).toContain("Q: Which endpoint?");
		expect(text).toContain("A: now");
		expect(text).toContain(t("orchestrator.pending.noneForTask"));
	});

	test("Tab toggles the pane and the answer window; the arrows switch tasks", async () => {
		const p = harness([
			item({ id: "p-1" }),
			item({ id: "p-2", taskId: "t-2", question: "CSV or JSON?", createdAt: 2 }),
		]);
		await p.input(tab);
		expect(p.state.focus).toBe("input");
		expect(p.text()).toContain(t("orchestrator.pending.focusInput"));
		await p.input(tab);
		expect(p.state.focus).toBe("conversation");
		expect(p.text()).toContain(t("orchestrator.pending.focusConversation"));
		await p.input(right);
		expect(p.state.selectedKey).toBe("t-2");
		await p.input(left);
		expect(p.state.selectedKey).toBe("t-1");
	});

	test("answers from the conversation pane: the cursor moves over the rows and enter submits the picked option", async () => {
		const p = harness([
			item({
				id: "p-1",
				question: "CSV or JSON?",
				options: [{ label: "CSV" }, { label: "JSON" }],
			}),
		]);
		// The conversation owns the keyboard from the start, with the cursor on the first option.
		expect(p.text()).toContain("› 1) CSV");
		expect(p.text()).toContain(t("orchestrator.pending.supplement"));
		await p.input(down);
		expect(p.text()).toContain("› 2) JSON");
		await p.input(enter);
		expect(p.answer).toHaveBeenCalledTimes(1);
		expect(p.answer.mock.calls[0]?.[0].id).toBe("p-1");
		expect(p.answer.mock.calls[0]?.[1]).toBe("JSON");
		expect(p.state.focus).toBe("conversation");
	});

	test("enter on the supplement row hands over to the input field for a deviating answer", async () => {
		const p = harness([item({ id: "p-1", question: "CSV or JSON?" })]);
		// No options: the only row is the supplement one, and the cursor starts on it.
		await p.input(enter);
		expect(p.state.focus).toBe("input");
		expect(p.answer).not.toHaveBeenCalled();
		await p.input("改成 XML", enter);
		expect(p.answer.mock.calls[0]?.[1]).toBe("改成 XML");
	});

	test("digits jump the cursor onto an option row and enter answers it", async () => {
		const p = harness([
			item({ id: "p-1", question: "Which endpoint?", options: [{ label: "/save" }, { label: "/load" }] }),
		]);
		await p.input("2");
		expect(p.text()).toContain("› 2) /load");
		await p.input(enter);
		expect(p.answer.mock.calls[0]?.[1]).toBe("/load");
	});

	test("marks blocking levels in the task list", () => {
		const p = harness([item({ id: "p-1", taskId: undefined, blocking: "global" })]);
		expect(p.text()).toContain("Cross-task");
		expect(p.text()).toContain("●");
	});
});
