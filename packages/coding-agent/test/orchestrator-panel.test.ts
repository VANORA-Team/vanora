import type { AgentMessage } from "@vanora/agent";
import { setKeybindings, stripTerminalSequences, type TuiMouseEvent, visibleWidth } from "@vanora/tui";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { setLocale, t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import type { MainTaskStatus } from "../src/core/main-task.ts";
import { AgentTranscriptView, planAgentTranscript } from "../src/modes/interactive/components/agent-transcript.ts";
import {
	buildAgentRows,
	buildMetricsCells,
	formatContextPercent,
	formatTokensPerSecond,
	formatTtft,
	nextSelectableRowIndex,
	type OrchestratorPanelAgent,
	OrchestratorPanelComponent,
	rowIndexAt,
	statusColor,
	statusMarker,
	wrapRowText,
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

const TASK_BUDGET = 48;
const LONG_TASK_A = "Audit the parser\n  and write   a regression test for the sidebar\tdescription expansion path";
const LONG_TASK_B = "Refactor the scheduler so every queued   agent keeps its own state machine\nand reports back";

/** Mirror the panel's whitespace normalization so the expected text stays exact. */
function cleanTask(value: string): string {
	return value
		.replace(/[\x00-\x1f\x7f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();
}

function collapsedTask(value: string): string {
	return `${cleanTask(value).slice(0, TASK_BUDGET - 1)}…`;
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
		const rows = buildAgentRows({ agents: [], selectedIndex: 0, mainSelected: true }, undefined);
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
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 }, undefined);
		expect(rows[0]).toMatchObject({ kind: "main", selected: false });
		expect(rows[0]?.text).toBe(`  ${t("orchestrator.panel.root")}`);
		expect(rows[1]).toMatchObject({ kind: "agent", taskId: "task-1" });

		const selected = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1" })],
				selectedIndex: 0,
				mainSelected: true,
			},
			undefined,
		);
		expect(selected[0]).toMatchObject({ kind: "main", selected: true });
		expect(selected[0]?.text.startsWith("›")).toBe(true);
		// Only one row carries the cursor.
		expect(selected[1]).toMatchObject({ kind: "agent", selected: false });
		expect(selected[1]?.text.startsWith("›")).toBe(false);
	});

	test("shows task todos and review outcome without a child self-report label", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({
						taskId: "review-1",
						role: "reviewer",
						status: "completed",
						reviewOutcome: "issues_found",
						todos: [{ content: "run checks", status: "completed" }],
					}),
				],
				selectedIndex: 0,
			},
			undefined,
		);
		expect(rows.find((row) => row.kind === "agent")?.text).toContain(t("orchestrator.review.issues_found"));
		expect(rows.find((row) => row.kind === "todo")?.text).toBe("    [x] run checks");
	});

	test("shows the main-task status on the root row", () => {
		const base = { agents: [agent({ taskId: "task-1" })], selectedIndex: 0 };
		expect(buildAgentRows({ ...base, mainTaskStatus: "pending_approval" }, undefined)[0]?.text).toBe(
			`  ${t("orchestrator.panel.root")} · ${t("orchestrator.mainTask.status.pendingApproval")}`,
		);
		expect(buildAgentRows({ ...base, mainTaskStatus: "accepted" }, undefined)[0]?.text).toContain(
			t("orchestrator.mainTask.status.accepted"),
		);
		// `off` and a missing main task keep the bare root label.
		expect(buildAgentRows({ ...base, mainTaskStatus: "off" }, undefined)[0]?.text).toBe(
			`  ${t("orchestrator.panel.root")}`,
		);
		expect(buildAgentRows(base, undefined)[0]?.text).toBe(`  ${t("orchestrator.panel.root")}`);
	});

	test("refreshes the root-row status from the main-task provider", () => {
		let status: MainTaskStatus | undefined = "awaiting_acceptance";
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([]);
		panel.setMainTaskProvider(() => status);
		panel.refresh();
		const rootLine = () => stripTerminalSequences(renderPanel(panel, 60)[0] ?? "");

		expect(rootLine()).toContain(t("orchestrator.mainTask.status.awaitingAcceptance"));
		status = "rejected";
		panel.refresh();
		expect(rootLine()).toContain(t("orchestrator.mainTask.status.rejected"));
		status = undefined;
		panel.refresh();
		expect(rootLine()).toContain(t("orchestrator.panel.root"));
		expect(rootLine()).not.toContain("·");
	});

	test("names the root row Orchestrator in en and 编排者 in zh", () => {
		expect(buildAgentRows({ agents: [], selectedIndex: 0 }, undefined)[0]?.text).toContain("Orchestrator");
		setLocale("zh");
		try {
			const row = buildAgentRows(
				{
					agents: [agent({ taskId: "task-1", role: "执行者", task: "修复解析器" })],
					selectedIndex: 0,
				},
				undefined,
			)[0];
			expect(row?.text).toContain("编排者");
			expect(row?.text).not.toMatch(/[A-Za-z]/);
		} finally {
			setLocale("en");
		}
	});

	test("draws the agents and their todos one level below the root row", () => {
		const rows = buildAgentRows(
			{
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
			},
			undefined,
		);

		// The root label sits left of the agent markers, which sit left of the todo markers.
		expect(rows[0]?.text.indexOf(t("orchestrator.panel.root"))).toBe(2);
		const agentRows = rows.filter((row) => row.kind === "agent");
		expect(agentRows[0]?.text.startsWith(" ├ ")).toBe(true);
		expect(agentRows[1]?.text.startsWith("›└ ")).toBe(true);
		expect(agentRows[0]?.text.indexOf(statusMarker("running"))).toBe(3);

		const todos = rows.filter((row) => row.kind === "todo").map((row) => row.text);
		// The trunk stays in the branch column, so the todo rows hang off the agent's connector.
		expect(todos).toEqual([" │  [x] read the failure", "    [ ] apply the fix"]);
		expect(todos[0]?.indexOf("[x]")).toBe(4);
		expect(todos.join("\n")).not.toMatch(/self-reported|自报|未审核/);
		expect(todos[0]?.indexOf("│")).toBe(agentRows[0]?.text.indexOf("├"));
	});

	test("draws a continuous trunk for todos and closes it on the last agent", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "task-1", todos: [{ content: "first", status: "pending" }] }),
					agent({ taskId: "task-2", todos: [{ content: "second", status: "pending" }] }),
				],
				selectedIndex: 0,
			},
			undefined,
		);
		const todos = rows.filter((row) => row.kind === "todo").map((row) => row.text);
		// Every todo of a non-last agent keeps the vertical line; the last agent closes the tree.
		expect(todos[0]?.startsWith(" │ ")).toBe(true);
		expect(todos[1]?.startsWith("    ")).toBe(true);
		expect(todos[1]).not.toContain("│");
		// Each todo line also repeats the prefix, so the marker column matches the agent marker column.
		for (const row of rows.filter((candidate) => candidate.kind === "todo")) {
			expect(row.text.startsWith(row.prefix)).toBe(true);
		}
	});

	test("keeps zh panel text free of English words", () => {
		setLocale("zh");
		try {
			const rows = buildAgentRows(
				{
					agents: [agent({ taskId: "task-1", role: "执行者", task: "修复解析器" })],
					selectedIndex: 0,
				},
				undefined,
			);
			const text = rows
				.filter((row) => row.kind !== "empty")
				.map((row) => row.text)
				.join("\n");
			expect(text).toContain(statusMarker("running"));
			expect(text).toContain("编排者");
			expect(text).not.toMatch(/orchestrator/i);
			expect(text).not.toMatch(/[A-Za-z]/);
		} finally {
			setLocale("en");
		}
	});

	test("keeps en panel text free of Chinese characters", () => {
		const text = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 }, undefined)
			.map((row) => row.text)
			.join("\n");
		expect(text).not.toMatch(/[\u4e00-\u9fff]/);
	});

	test("renders an agent without todos and without an empty todo row", () => {
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 }, undefined);
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(1);
		expect(rows.filter((row) => row.kind === "todo")).toHaveLength(0);
		const line = rows.find((row) => row.kind === "agent")!.text;
		expect(line).toContain("worker");
		expect(line).toContain("fix the parser");
	});

	test("shows the state as a single character and never as a word", () => {
		const statuses = ["queued", "running", "completed", "failed", "cancelled", "interrupted", "blocked"] as const;
		const rows = buildAgentRows(
			{
				agents: statuses.map((status, index) => agent({ taskId: `task-${index}`, status })),
				selectedIndex: 0,
			},
			undefined,
		);
		const agentRows = rows.filter((row) => row.kind === "agent");
		expect(agentRows).toHaveLength(statuses.length);
		for (const [index, status] of statuses.entries()) {
			const line = agentRows[index]!.text;
			expect(line).toContain(statusMarker(status));
			for (const word of ["Queued", "Running", "Completed", "Failed", "Cancelled", "Interrupted", "Blocked"]) {
				expect(line).not.toContain(word);
			}
			// The state character keeps its own slot between the connector and the role.
			expect(line.indexOf(statusMarker(status))).toBe(3);
		}
	});

	test("keeps the state character before the role and the task text", () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1", task: "a task that is much longer than the task budget" })],
				selectedIndex: 0,
			},
			undefined,
		);
		const line = rows.find((row) => row.kind === "agent")!.text;
		expect(line.indexOf(statusMarker("running"))).toBeLessThan(line.indexOf("worker"));
		expect(line.indexOf("worker")).toBeLessThan(line.indexOf("a task"));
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

	test("keeps the state characters visible in a narrow panel", () => {
		const statuses = ["queued", "running", "completed", "failed", "cancelled", "interrupted", "blocked"] as const;
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(
			statuses.map((status, index) => agent({ taskId: `task-${index}`, status, task: "x".repeat(80) })),
		);
		// Wrapping makes every row taller, so the frame has to be tall enough for all seven agents.
		const lines = renderPanel(panel, 30, 60)
			.map(stripTerminalSequences)
			.filter((line) => line.includes("worker"));
		expect(lines).toHaveLength(statuses.length);
		for (const [index, status] of statuses.entries()) {
			expect(lines[index]).toContain(statusMarker(status));
			expect(lines[index]).not.toContain("x".repeat(80));
		}
	});

	test("wraps long rows onto several lines instead of cutting them off", () => {
		const task = "fix the parser in the tree code";
		const row = buildAgentRows({ agents: [agent({ taskId: "task-1", task })], selectedIndex: 0 }, undefined)[1]!;
		const wrapped = wrapRowText(row, 20);

		expect(wrapped.length).toBeGreaterThan(1);
		expect(wrapped.join(" ")).not.toContain("…");
		for (const word of task.split(" ")) expect(wrapped.join(" ")).toContain(word);
		// The first line keeps the cursor and branch cells, continuation lines keep the connector column.
		expect(wrapped[0]?.startsWith(row.text.slice(0, row.prefix.length))).toBe(true);
		for (const continuation of wrapped.slice(1)) {
			expect(continuation.startsWith(row.prefix)).toBe(true);
		}
		for (const line of wrapped) expect(visibleWidth(line)).toBeLessThanOrEqual(20);
	});

	test("keeps wrapped todo lines inside the panel width and below their agent", () => {
		const width = 24;
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([
			agent({
				taskId: "task-1",
				task: "wrapping work that does not fit on one panel line",
				todos: [{ content: "a todo entry that is much too long for the panel width", status: "pending" }],
			}),
			agent({ taskId: "task-2" }),
		]);
		const lines = renderPanel(panel, width, 20).map(stripTerminalSequences);
		for (const line of lines) expect(visibleWidth(line)).toBeLessThanOrEqual(width);
		// The todo row and its wrapped continuation keep the agent's trunk in the branch column.
		const todoLines = lines.filter((line) => line.includes("[ ]"));
		expect(todoLines.length).toBeGreaterThan(0);
		expect(todoLines[0]?.indexOf("│")).toBe(1);
		const wrappedTodo = lines.filter((line) => line.startsWith(" │  ") && !line.includes("[ ]"));
		expect(wrappedTodo.length).toBeGreaterThan(0);
	});

	test("nests each agent's todo list below its row", () => {
		const rows = buildAgentRows(
			{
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
			},
			undefined,
		);
		const todos = rows.filter((row) => row.kind === "todo").map((row) => row.text);
		expect(todos).toEqual(["    [x] read the failure", "    [>] apply the fix"]);
	});

	test("marks only the selected agent row", () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1" }), agent({ taskId: "task-2", role: "reviewer" })],
				selectedIndex: 1,
			},
			undefined,
		);
		const agents = rows.filter((row) => row.kind === "agent");
		expect(agents[0]?.selected).toBe(false);
		expect(agents[0]?.text.startsWith("›")).toBe(false);
		expect(agents[1]?.selected).toBe(true);
		expect(agents[1]?.text.startsWith("›")).toBe(true);
	});

	test("renders panel hints from the keybinding table", () => {
		setKeybindings(new KeybindingsManager({ "app.orchestrator.cancelAgent": "k" }));
		const hint = stripTerminalSequences(
			buildAgentRows({ agents: [], selectedIndex: 0 }, undefined)
				.map((row) => row.text)
				.join("\n"),
		);
		expect(hint).toContain("k Cancel");
		expect(hint).toContain("Cancel turn");
	});

	test("navigates agents and invokes the cancel and open hooks", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2" })]);
		const cancel = vi.fn();
		const open = vi.fn();
		const close = vi.fn();
		const cancelTurn = vi.fn();
		panel.onCancelAgent = cancel;
		panel.onOpenAgent = open;
		panel.onClose = close;
		panel.onCancelTurn = cancelTurn;

		panel.handleInput("\x1b[B");
		panel.handleInput("x");
		panel.handleInput("\r");
		panel.handleInput("\x1b");

		expect(cancel).toHaveBeenCalledWith("task-2");
		expect(open).toHaveBeenCalledWith("task-2");
		// Escape cancels the running turn and keeps the panel open; Ctrl+C still closes it.
		expect(cancelTurn).toHaveBeenCalledOnce();
		expect(close).not.toHaveBeenCalled();
		panel.handleInput("\x03");
		expect(close).toHaveBeenCalledOnce();
	});

	test("declares itself focusable with focus order 1 and captures presses", () => {
		const panel = new OrchestratorPanelComponent();
		expect(panel.focusable).toBe(true);
		expect(panel.focusOrder).toBe(1);
		const result = panel.handleMouse({
			type: "press",
			button: "left",
			x: 0,
			y: 0,
			screenX: 0,
			screenY: 0,
			width: 30,
			height: 12,
			shift: false,
			alt: false,
			ctrl: false,
		});
		expect(result?.capture).toBe(true);
	});

	test("opens the clicked agent row and selects it", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2", role: "reviewer" })]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel);

		// Row 0 is the root entry. The first agent is expanded, so row 2 is its description row and
		// the second agent sits on row 3.
		const description = panel.handleMouse(mouseEvent(2));
		expect(description?.handled).toBe(true);
		expect(panel.getSelectedTaskId()).toBe("task-1");
		expect(open).not.toHaveBeenCalled();

		const result = panel.handleMouse(mouseEvent(3));
		expect(result?.handled).toBe(true);
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(open).toHaveBeenCalledWith("task-2");
		expect(open).toHaveBeenCalledOnce();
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
		// The initial selection expands task-1, so click the rendered todo line rather than assuming
		// every earlier row is exactly one line tall.
		const todoLine = renderPanel(panel, 40, 20)
			.map(stripTerminalSequences)
			.findIndex((line) => line.includes("apply the fix"));
		expect(todoLine).toBeGreaterThan(0);
		const result = panel.handleMouse(mouseEvent(todoLine, "click"));

		expect(result?.handled).toBe(true);
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(open).not.toHaveBeenCalled();
	});

	test("maps a click on a wrapped line to the row that owns it", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([
			agent({ taskId: "task-1", task: "a task long enough to wrap inside the panel width" }),
			agent({ taskId: "task-2" }),
		]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel, 20, 20);
		expect(panel.getSelectedTaskId()).toBe("task-1");

		// Line 0 is the root row, so line 2 is a continuation line of the wrapped first agent.
		const result = panel.handleMouse(mouseEvent(2));

		expect(result?.handled).toBe(true);
		expect(open).toHaveBeenCalledWith("task-1");
	});

	test("maps clicks through the scroll offset", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(Array.from({ length: 12 }, (_, index) => agent({ taskId: `task-${index}` })));
		const open = vi.fn();
		panel.onOpenAgent = open;
		renderPanel(panel, 30, 6);
		(panel as unknown as { rowsView: { scrollTo(top: number): void } }).rowsView.scrollTo(5);

		panel.handleMouse(mouseEvent(0));

		// Row 0 is the root entry and the selected first agent adds a description row, so row 5 is task-3.
		expect(open).toHaveBeenCalledWith("task-3");
	});

	test("keeps an unselected agent row collapsed at the task budget", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-b");
		const collapsed = rows.find((row) => row.kind === "agent" && row.taskId === "task-a");

		expect(TASK_BUDGET).toBe(48);
		expect(collapsed?.text).toContain(collapsedTask(LONG_TASK_A));
		expect(collapsed?.text).toContain("…");
		expect(collapsed?.text).not.toContain("sidebar description expansion path");
		expect(collapsed?.isTaskDescription).not.toBe(true);
		// Only the selected agent owns continuation rows.
		expect(rows.filter((row) => row.isTaskDescription).map((row) => row.taskId)).toEqual(["task-b"]);
	});

	test("expands the selected agent's full task description below its row", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-a");
		const descriptions = rows.filter((row) => row.isTaskDescription);

		expect(descriptions).toHaveLength(1);
		expect(descriptions.every((row) => row.taskId === "task-a")).toBe(true);
		const described = descriptions.map((row) => row.text.slice(row.prefix.length)).join("");
		expect(cleanTask(described)).toBe(cleanTask(LONG_TASK_A));
		expect(described).not.toContain("…");
		// The description sits directly below its agent and before that agent's todos.
		const agentIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === "task-a");
		expect(rows[agentIndex + 1]?.isTaskDescription).toBe(true);
	});

	test("collapses the previous agent when the selection moves", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 1 }, "task-b");
		const descriptions = rows.filter((row) => row.isTaskDescription);

		expect(descriptions).toHaveLength(1);
		expect(descriptions[0]?.taskId).toBe("task-b");
		expect(descriptions.some((row) => row.taskId === "task-a")).toBe(false);
		const described = descriptions.map((row) => row.text.slice(row.prefix.length)).join("");
		expect(cleanTask(described)).toBe(cleanTask(LONG_TASK_B));
		expect(described).not.toContain("…");
	});

	test("skips description rows when navigating and never selects one as a task", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-a");
		const aIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === "task-a");
		const bIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === "task-b");
		const descriptionIndex = rows.findIndex((row) => row.isTaskDescription);

		expect(descriptionIndex).toBeGreaterThan(aIndex);
		expect(descriptionIndex).toBeLessThan(bIndex);
		expect(nextSelectableRowIndex(rows, aIndex, 1)).toBe(bIndex);
		expect(nextSelectableRowIndex(rows, bIndex, -1)).toBe(aIndex);
		// Walking down from A may only land on rows that resolve to a task id.
		for (let index = aIndex; index !== -1; index = nextSelectableRowIndex(rows, index, 1)) {
			expect(rows[index]?.kind).toBe("agent");
			expect(rows[index]?.isTaskDescription).not.toBe(true);
			expect(rows[index]?.taskId).toBeTruthy();
		}
		expect(nextSelectableRowIndex(rows, aIndex, -1)).toBe(-1);

		// The live panel agrees: Down lands on B, Up returns to A, and neither selects a description row.
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(agents);
		expect(panel.getSelectedTaskId()).toBe("task-a");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-b");
		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBe("task-a");
	});

	test("renders every wrapped description line without truncating it", () => {
		const task = `${LONG_TASK_A} and then keep going with more detail that must survive the sidebar width`;
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-a", task })]);
		const lines = renderPanel(panel, 40, 30).map(stripTerminalSequences);

		const rows = buildAgentRows({ agents: [agent({ taskId: "task-a", task })], selectedIndex: 0 }, "task-a");
		const description = rows.find((row) => row.isTaskDescription);
		expect(description).toBeDefined();
		const wrapped = wrapRowText(description!, 40);
		expect(wrapped.length).toBeGreaterThan(1);
		for (const line of wrapped) {
			expect(line).not.toContain("…");
			expect(lines).toContain(line);
		}
		expect(lines.filter((line) => wrapped.includes(line))).toHaveLength(wrapped.length);
	});

	test("collapses the old description and expands the new one in the same render", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(agents);
		const lines = () => renderPanel(panel, 40, 30).map(stripTerminalSequences);

		// These words only appear past the 48-character budget, so a collapsed row cannot show them.
		expect(lines().some((line) => line.includes("expansion"))).toBe(true);
		expect(lines().some((line) => line.includes("machine"))).toBe(false);

		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-b");
		expect(lines().some((line) => line.includes("expansion"))).toBe(false);
		expect(lines().some((line) => line.includes("machine"))).toBe(true);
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
		const rows = buildAgentRows(
			{
				agents: Array.from({ length: 12 }, (_, index) => agent({ taskId: `task-${index}` })),
				selectedIndex: 0,
			},
			undefined,
		);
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

		// The sidebar is 40 columns wide, so the panel renders at 38.
		const footer = stripTerminalSequences(renderPanel(panel, 38, 20).at(-1) ?? "");
		expect(footer).toContain("TTFT 1.5s");
		expect(footer).toContain("CTX 12%");
		expect(footer).toContain("TPS 186.9");
		expect(footer).not.toContain("…");
	});

	test("drops the context cell before it cuts a timing value", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 1500, contextPercent: 12, tokensPerSecond: 186.9 });

		const narrow = stripTerminalSequences(renderPanel(panel, 20, 20).at(-1) ?? "");
		expect(narrow).toContain("TTFT 1.5s");
		expect(narrow).toContain("TPS 186.9");
		expect(narrow).not.toContain("…");

		const valuesOnly = stripTerminalSequences(renderPanel(panel, 14, 20).at(-1) ?? "");
		expect(valuesOnly).toContain("1.5s");
		expect(valuesOnly).toContain("186.9");
	});

	test("shows a placeholder instead of a zero output rate", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 900, contextPercent: 12, tokensPerSecond: 0 });

		const footer = stripTerminalSequences(renderPanel(panel, 38, 20).at(-1) ?? "");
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
