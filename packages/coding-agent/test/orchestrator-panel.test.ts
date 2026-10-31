import type { AgentMessage } from "@vanora/agent";
import { setKeybindings, stripTerminalSequences, type TuiMouseEvent } from "@vanora/tui";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { setLocale, t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { AgentTranscriptView, planAgentTranscript } from "../src/modes/interactive/components/agent-transcript.ts";
import {
	buildAgentRows,
	buildMetricsCells,
	formatContextPercent,
	formatTaskStatus,
	formatTokensPerSecond,
	formatTtft,
	type OrchestratorPanelAgent,
	OrchestratorPanelComponent,
	rowIndexAt,
	statusColor,
	statusMarker,
} from "../src/modes/interactive/components/orchestrator-panel.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

function agent(partial: Partial<OrchestratorPanelAgent> & { taskId: string }): OrchestratorPanelAgent {
	return {
		role: "worker",
		task: "fix the parser",
		status: "running",
		todos: [],
		...partial,
	};
}

function mouseEvent(
	y: number,
	type: TuiMouseEvent["type"] = "click",
	button: TuiMouseEvent["button"] = "left",
): TuiMouseEvent {
	return {
		type,
		button,
		x: 0,
		y,
		screenX: 0,
		screenY: y,
		width: 30,
		height: 12,
		shift: false,
		alt: false,
		ctrl: false,
	};
}

function renderPanel(panel: OrchestratorPanelComponent, width = 30, height = 12): string[] {
	return renderLayoutFrame(panel, width, height, () => {}).lines;
}

describe("orchestrator panel", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
		setLocale("en");
	});

	test("shows an empty state that keeps the root entry", () => {
		const rows = buildAgentRows({ agents: [], selectedIndex: 0, mainSelected: true });
		expect(rows.filter((row) => row.kind !== "main").every((row) => row.kind === "empty")).toBe(true);
		expect(rows[0]?.kind).toBe("main");
		expect(rows[0]?.text).toContain(t("orchestrator.panel.root"));
		// The empty state hangs off the root row, so the panel still reads as one tree.
		expect(rows[1]?.text.startsWith(" └ ")).toBe(true);
		expect(rows[1]?.text).toContain(t("orchestrator.panel.empty"));
		// The root row names the orchestrator on purpose; no raw message key may leak into the rows.
		expect(rows.map((row) => row.text).join("\n")).not.toMatch(/orchestrator\./i);
	});

	test("keeps the root row above the agents", () => {
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 });
		expect(rows[0]).toMatchObject({ kind: "main", selected: false });
		expect(rows[0]?.text).toBe(`  ${t("orchestrator.panel.root")}`);
		expect(rows[1]).toMatchObject({ kind: "agent", taskId: "task-1" });

		const selected = buildAgentRows({
			agents: [agent({ taskId: "task-1" })],
			selectedIndex: 0,
			mainSelected: true,
		});
		expect(selected[0]).toMatchObject({ kind: "main", selected: true });
		expect(selected[0]?.text.startsWith("›")).toBe(true);
		// Only one row carries the cursor.
		expect(selected[1]).toMatchObject({ kind: "agent", selected: false });
		expect(selected[1]?.text.startsWith("›")).toBe(false);
	});

	test("names the root row Orchestrator in en and 编排者 in zh", () => {
		expect(buildAgentRows({ agents: [], selectedIndex: 0 })[0]?.text).toContain("Orchestrator");
		setLocale("zh");
		try {
			const row = buildAgentRows({
				agents: [agent({ taskId: "task-1", role: "执行者", task: "修复解析器" })],
				selectedIndex: 0,
			})[0];
			expect(row?.text).toContain("编排者");
			expect(row?.text).not.toMatch(/[A-Za-z]/);
		} finally {
			setLocale("en");
		}
	});

	test("draws the agents and their todos one level below the root row", () => {
		const rows = buildAgentRows({
			agents: [
				agent({ taskId: "task-1", todos: [{ content: "read the failure", status: "completed" }] }),
				agent({
					taskId: "task-2",
					role: "reviewer",
					status: "queued",
					todos: [{ content: "apply the fix", status: "pending" }],
				}),
			],
			selectedIndex: 1,
		});

		// The root label sits left of the agent markers, which sit left of the todo markers.
		expect(rows[0]?.text.indexOf(t("orchestrator.panel.root"))).toBe(2);
		const agentRows = rows.filter((row) => row.kind === "agent");
		expect(agentRows[0]?.text.startsWith(" ├ ")).toBe(true);
		expect(agentRows[1]?.text.startsWith("›└ ")).toBe(true);
		expect(agentRows[0]?.text.indexOf(statusMarker("running"))).toBe(3);

		const todos = rows.filter((row) => row.kind === "todo").map((row) => row.text);
		expect(todos).toEqual(["│   [x] read the failure", "    [ ] apply the fix"]);
		expect(todos[0]?.indexOf("[x]")).toBe(4);
	});

	test("keeps zh panel text free of English words", () => {
		setLocale("zh");
		try {
			const rows = buildAgentRows({
				agents: [agent({ taskId: "task-1", role: "执行者", task: "修复解析器" })],
				selectedIndex: 0,
			});
			const text = rows
				.filter((row) => row.kind !== "empty")
				.map((row) => row.text)
				.join("\n");
			expect(text).toContain("运行中");
			expect(text).toContain("编排者");
			expect(text).not.toMatch(/orchestrator/i);
			expect(text).not.toMatch(/[A-Za-z]/);
		} finally {
			setLocale("en");
		}
	});

	test("keeps en panel text free of Chinese characters", () => {
		const text = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 })
			.map((row) => row.text)
			.join("\n");
		expect(text).not.toMatch(/[\u4e00-\u9fff]/);
	});

	test("renders an agent without todos and without an empty todo row", () => {
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 });
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(1);
		expect(rows.filter((row) => row.kind === "todo")).toHaveLength(0);
		const line = rows.find((row) => row.kind === "agent")!.text;
		expect(line).toContain("worker");
		expect(line).toContain("fix the parser");
		expect(line).toContain("Running");
	});

	test("keeps the state marker and word before the task text", () => {
		const rows = buildAgentRows({
			agents: [agent({ taskId: "task-1", task: "a task that is much longer than the task budget" })],
			selectedIndex: 0,
		});
		const line = rows.find((row) => row.kind === "agent")!.text;
		expect(line.indexOf(statusMarker("running"))).toBeLessThan(line.indexOf("Running"));
		expect(line.indexOf("Running")).toBeLessThan(line.indexOf("a task"));
	});

	test("maps markers and colors to every task state", () => {
		expect(
			["queued", "running", "completed", "failed", "cancelled", "interrupted", "blocked"].map((status) =>
				statusMarker(status as OrchestratorPanelAgent["status"]),
			),
		).toEqual(["⏸", "▶", "✓", "✕", "⊘", "⋯", "!"]);
		expect(
			["queued", "running", "completed", "failed", "cancelled", "interrupted", "blocked"].map((status) =>
				statusColor(status as OrchestratorPanelAgent["status"]),
			),
		).toEqual(["dim", "accent", "success", "error", "muted", "warning", "warning"]);
	});

	test("keeps state markers and words visible in a narrow panel", () => {
		const statuses = ["queued", "running", "completed", "failed", "cancelled", "interrupted", "blocked"] as const;
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(
			statuses.map((status, index) => agent({ taskId: `task-${index}`, status, task: "x".repeat(80) })),
		);
		const lines = renderPanel(panel)
			.map(stripTerminalSequences)
			.filter((line) => line.includes("worker"));
		expect(lines).toHaveLength(statuses.length);
		for (const [index, status] of statuses.entries()) {
			expect(lines[index]).toContain(statusMarker(status));
			expect(lines[index]).toContain(formatTaskStatus(status));
			expect(lines[index]).toContain("…");
			expect(lines[index]).not.toContain("x".repeat(80));
		}
	});

	test("nests each agent's todo list below its row", () => {
		const rows = buildAgentRows({
			agents: [
				agent({
					taskId: "task-1",
					todos: [
						{ content: "read the failure", status: "completed" },
						{ content: "apply the fix", status: "in_progress" },
					],
				}),
			],
			selectedIndex: 0,
		});
		const todos = rows.filter((row) => row.kind === "todo").map((row) => row.text);
		expect(todos).toEqual(["    [x] read the failure", "    [>] apply the fix"]);
	});

	test("marks only the selected agent row", () => {
		const rows = buildAgentRows({
			agents: [agent({ taskId: "task-1" }), agent({ taskId: "task-2", role: "reviewer" })],
			selectedIndex: 1,
		});
		const agents = rows.filter((row) => row.kind === "agent");
		expect(agents[0]?.selected).toBe(false);
		expect(agents[0]?.text.startsWith("›")).toBe(false);
		expect(agents[1]?.selected).toBe(true);
		expect(agents[1]?.text.startsWith("›")).toBe(true);
	});

	test("renders panel hints from the keybinding table", () => {
		setKeybindings(new KeybindingsManager({ "app.orchestrator.cancelAgent": "k" }));
		const hint = stripTerminalSequences(
			buildAgentRows({ agents: [], selectedIndex: 0 })
				.map((row) => row.text)
				.join("\n"),
		);
		expect(hint).toContain("k Cancel");
		expect(hint).toContain("Back to input");
	});

	test("navigates agents and invokes the cancel and open hooks", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2" })]);
		const cancel = vi.fn();
		const open = vi.fn();
		const close = vi.fn();
		panel.onCancelAgent = cancel;
		panel.onOpenAgent = open;
		panel.onClose = close;

		panel.handleInput("\x1b[B");
		panel.handleInput("x");
		panel.handleInput("\r");
		panel.handleInput("\x1b");

		expect(cancel).toHaveBeenCalledWith("task-2");
		expect(open).toHaveBeenCalledWith("task-2");
		expect(close).toHaveBeenCalledOnce();
	});

	test("opens the clicked agent row and selects it", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2", role: "reviewer" })]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel);

		// Row 0 is the root entry, so the second agent sits on row 2.
		const result = panel.handleMouse(mouseEvent(2));

		expect(result?.handled).toBe(true);
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(open).toHaveBeenCalledWith("task-2");
	});

	test("returns to the root view when its row is clicked", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		const open = vi.fn();
		const openMain = vi.fn();
		panel.onOpenAgent = open;
		panel.onOpenMain = openMain;
		renderPanel(panel);

		const result = panel.handleMouse(mouseEvent(0));

		expect(result?.handled).toBe(true);
		expect(openMain).toHaveBeenCalledOnce();
		expect(open).not.toHaveBeenCalled();
		expect(panel.getSelectedTaskId()).toBeUndefined();
	});

	test("reaches the root row with the keyboard and leaves it again", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2" })]);
		const open = vi.fn();
		const openMain = vi.fn();
		panel.onOpenAgent = open;
		panel.onOpenMain = openMain;

		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBeUndefined();
		panel.handleInput("\r");
		expect(openMain).toHaveBeenCalledOnce();
		expect(open).not.toHaveBeenCalled();

		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-1");
		panel.handleInput("\x1b[A");
		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBeUndefined();
	});

	test("does not treat the root row as a task", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		const cancel = vi.fn();
		const open = vi.fn();
		const openMain = vi.fn();
		panel.onCancelAgent = cancel;
		panel.onOpenAgent = open;
		panel.onOpenMain = openMain;

		// Move the cursor onto the root row, then try the task actions.
		panel.handleInput("\x1b[A");
		panel.handleInput("x");
		panel.handleInput("\r");

		expect(cancel).not.toHaveBeenCalled();
		expect(open).not.toHaveBeenCalled();
		expect(openMain).toHaveBeenCalledOnce();
	});

	test("selects the agent when its todo row is clicked without opening it", () => {
		const panel = new OrchestratorPanelComponent();
		const agents = [
			agent({ taskId: "task-1" }),
			agent({ taskId: "task-2", todos: [{ content: "apply the fix", status: "in_progress" }] }),
		];
		panel.setAgents(agents);
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel);

		const rows = buildAgentRows({ agents, selectedIndex: 0 });
		const todoIndex = rows.findIndex((row) => row.kind === "todo");
		const result = panel.handleMouse(mouseEvent(todoIndex));

		expect(result?.handled).toBe(true);
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(open).not.toHaveBeenCalled();
	});

	test("maps clicks through the scroll offset", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(Array.from({ length: 12 }, (_, index) => agent({ taskId: `task-${index}` })));
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel, 30, 6);
		(panel as unknown as { rowsView: { scrollTo(top: number): void } }).rowsView.scrollTo(5);

		panel.handleMouse(mouseEvent(0));

		// Row 0 is the root entry, so row 5 of the list is agent task-4.
		expect(open).toHaveBeenCalledWith("task-4");
	});

	test("focuses without opening when a click does not hit an agent or todo row", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		const open = vi.fn();
		const openMain = vi.fn();
		panel.onOpenAgent = open;
		panel.onOpenMain = openMain;
		renderPanel(panel);

		// Row 1 is the agent and row 2 is the hint line.
		expect(panel.handleMouse(mouseEvent(2))).toMatchObject({ handled: true, focus: true });
		expect(panel.handleMouse(mouseEvent(11))).toMatchObject({ handled: true, focus: true });
		expect(panel.handleMouse(mouseEvent(0, "wheel"))).toBeUndefined();
		expect(open).not.toHaveBeenCalled();
		expect(openMain).not.toHaveBeenCalled();
		const rows = buildAgentRows({
			agents: Array.from({ length: 12 }, (_, index) => agent({ taskId: `task-${index}` })),
			selectedIndex: 0,
		});
		expect(rowIndexAt(rows, 0, 4)).toBe(4);
		expect(rows[rowIndexAt(rows, 0, 4) ?? 0]?.kind).toBe("agent");
		expect(rowIndexAt(rows, 0, 99)).toBeUndefined();
	});

	test("keeps the metrics footer pinned while the agent rows scroll", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(Array.from({ length: 12 }, (_, index) => agent({ taskId: `task-${index}` })));
		const lines = renderLayoutFrame(panel, 40, 8, () => {}).lines;
		expect(lines.at(-1)).toContain("TTFT");
		expect(lines.at(-1)).toContain("CTX");
		expect(lines.at(-1)).toContain("TPS");
	});

	test("shows the missing-metric placeholders and formats present metrics", () => {
		expect(buildMetricsCells(undefined)).toEqual(["TTFT —", "CTX —", "TPS —"]);
		expect(buildMetricsCells({})).toEqual(["TTFT —", "CTX —", "TPS —"]);
		expect(buildMetricsCells({ ttftMs: 150, contextPercent: 42.4, tokensPerSecond: 12.34 })).toEqual([
			"TTFT 150ms",
			"CTX 42%",
			"TPS 12.3",
		]);
	});

	test("reports time to first token in ms and switches to seconds past one second", () => {
		expect(formatTtft(1)).toBe("1ms");
		expect(formatTtft(850.4)).toBe("850ms");
		expect(formatTtft(999.4)).toBe("999ms");
		expect(formatTtft(999.6)).toBe("1.0s");
		expect(formatTtft(1234)).toBe("1.2s");
		expect(formatTtft(12345)).toBe("12.3s");
	});

	test("never reports a zero, negative, or unbounded metric as a number", () => {
		for (const value of [0, -1, Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, undefined]) {
			expect(formatTtft(value)).toBe("—");
			expect(formatTokensPerSecond(value)).toBe("—");
			expect(formatContextPercent(value)).toBe("—");
		}
		expect(formatTokensPerSecond(12.34)).toBe("12.3");
		expect(formatTokensPerSecond(0.04)).toBe("0.0");
		expect(formatContextPercent(42.6)).toBe("43%");
	});

	test("keeps a real footer reading intact at the sidebar width", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 1500, contextPercent: 12, tokensPerSecond: 186.9 });

		// The sidebar is 30 columns wide, so the panel renders at 28.
		const footer = stripTerminalSequences(renderPanel(panel, 28).at(-1) ?? "");
		expect(footer).toContain("TTFT 1.5s");
		expect(footer).toContain("CTX 12%");
		expect(footer).toContain("TPS 186.9");
		expect(footer).not.toContain("…");
	});

	test("drops the context cell before it cuts a timing value", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 1500, contextPercent: 12, tokensPerSecond: 186.9 });

		const narrow = stripTerminalSequences(renderPanel(panel, 20).at(-1) ?? "");
		expect(narrow).toContain("TTFT 1.5s");
		expect(narrow).toContain("TPS 186.9");
		expect(narrow).not.toContain("…");

		const valuesOnly = stripTerminalSequences(renderPanel(panel, 14).at(-1) ?? "");
		expect(valuesOnly).toContain("1.5s");
		expect(valuesOnly).toContain("186.9");
	});

	test("shows a placeholder instead of a zero output rate", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 900, contextPercent: 12, tokensPerSecond: 0 });

		const footer = stripTerminalSequences(renderPanel(panel, 28).at(-1) ?? "");
		expect(footer).toContain("TPS —");
		expect(footer).not.toContain("0.0");
	});

	test("keeps the footer metrics from the metrics provider while selection moves", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2", role: "reviewer" })]);
		panel.setMetricsProvider(() => ({ ttftMs: 90, contextPercent: 11, tokensPerSecond: 5 }));
		panel.refresh();
		const footer = () => stripTerminalSequences(renderPanel(panel).at(-1) ?? "");

		expect(footer()).toContain("CTX 11%");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(footer()).toContain("CTX 11%");

		panel.setMetrics({ ttftMs: 40, contextPercent: 55, tokensPerSecond: 9 });
		expect(footer()).toContain("CTX 55%");
		expect(footer()).toContain("TTFT 40ms");
	});
});

describe("read-only agent transcript", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
		setLocale("en");
	});

	const target = {
		taskId: "task-1",
		role: "worker",
		task: "fix the parser",
		status: "running" as const,
	};

	const userMessage: AgentMessage = { role: "user", content: "hello", timestamp: 0 };

	test("plans a message body and exposes the read-only marker", () => {
		const plan = planAgentTranscript({ agent: target, sessionAvailable: true, messages: [userMessage] });
		expect(plan.readOnlyLabel).toContain("Read-only");
		expect(plan.backHint).toContain("Back to the conversation");
		expect(plan.title).toContain("worker");
		expect(plan.title).toContain("fix the parser");
		expect(plan.body).toEqual({ kind: "messages", messages: [userMessage] });
	});

	test("plans an empty state for a live session without messages", () => {
		const plan = planAgentTranscript({ agent: target, sessionAvailable: true, messages: [] });
		expect(plan.body.kind).toBe("empty");
		expect(plan.body.kind === "empty" ? plan.body.notice : "").toContain("no messages");
	});

	test("plans an in-progress state for a queued task without a child session", () => {
		const plan = planAgentTranscript({
			agent: { ...target, status: "queued" },
			sessionAvailable: false,
		});
		expect(plan.body.kind).toBe("empty");
		expect(plan.body.kind === "empty" ? plan.body.notice : "").toContain("queued");
		expect(plan.body.kind === "empty" ? plan.body.notice : "").not.toContain("closed or unavailable");
	});

	test("plans a missing state when the agent row is gone", () => {
		const plan = planAgentTranscript({ sessionAvailable: false, messages: [] });
		expect(plan.body.kind).toBe("missing");
		expect(plan.readOnlyLabel).toContain("Read-only");
		expect(plan.body.kind === "missing" ? plan.body.notice : "").toContain("closed or unavailable");
	});

	test("plans a missing state when the child session is gone", () => {
		const plan = planAgentTranscript({ agent: target, sessionAvailable: false, messages: [] });
		expect(plan.body.kind).toBe("missing");
		expect(plan.title).toContain("fix the parser");
	});

	test("finds the transcript view's back key in the keybinding table", () => {
		const view = new AgentTranscriptView();
		const back = vi.fn();
		view.onBack = back;
		view.setContent(planAgentTranscript({ agent: target, sessionAvailable: true, messages: [userMessage] }));

		setKeybindings(new KeybindingsManager({ "app.orchestrator.agentView.back": "b", "tui.select.cancel": "q" }));
		view.handleInput("\x1b");
		view.handleInput("x");
		view.handleInput("\r");
		expect(back).not.toHaveBeenCalled();
		view.handleInput("b");
		expect(back).toHaveBeenCalledOnce();
	});

	test("always accepts the standard cancel key when the back binding is unbound", () => {
		const view = new AgentTranscriptView();
		const back = vi.fn();
		view.onBack = back;
		view.setContent(planAgentTranscript({ agent: target, sessionAvailable: true, messages: [userMessage] }));

		setKeybindings(new KeybindingsManager({ "app.orchestrator.agentView.back": [] }));
		view.handleInput("x");
		expect(back).not.toHaveBeenCalled();
		view.handleInput("\x1b");
		expect(back).toHaveBeenCalledOnce();
		view.handleInput("\x03");
		expect(back).toHaveBeenCalledTimes(2);
	});
});
