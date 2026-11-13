import type { AgentMessage } from "@vanora/agent";
import { getKeybindings, setKeybindings, stripTerminalSequences, type TuiMouseEvent, visibleWidth } from "@vanora/tui";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { computeCacheHitRate } from "../src/core/cache-stats.ts";
import { getMessageKeys, setLocale, t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import type { WorktreeSnapshot } from "../src/core/worktree-manager.ts";
import { AgentTranscriptView, planAgentTranscript } from "../src/modes/interactive/components/agent-transcript.ts";
import {
	agentStatusTier,
	buildAgentRows,
	buildMetricsCells,
	formatAssignmentStatus,
	formatCacheHitRate,
	formatContextPercent,
	formatTaskDuration,
	formatTokensPerSecond,
	formatTtft,
	GROUP_GLYPH_COLLAPSED,
	GROUP_GLYPH_EXPANDED,
	GROUP_INDENT,
	nextSelectableRowIndex,
	type OrchestratorPanelAgent,
	OrchestratorPanelComponent,
	type OrchestratorPanelTask,
	orderAgentsByStatus,
	panelHint,
	rowIndexAt,
	statusColor,
	statusMarker,
	wrapRowText,
} from "../src/modes/interactive/components/orchestrator-panel.ts";
import { setWorktreeNameResolver } from "../src/modes/interactive/orchestration-activity.ts";
import { initTheme, theme } from "../src/modes/interactive/theme/theme.ts";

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

function worktree(partial: Partial<WorktreeSnapshot> & { id: string }): WorktreeSnapshot {
	return {
		name: partial.id,
		path: `/tmp/${partial.id}`,
		head: "0000000",
		primary: false,
		dirty: false,
		changedFiles: 0,
		...partial,
	};
}

/** Fake provider matching OrchestratorPanelWorktreeControls; no git repository is touched. */
function fakeWorktreeProvider(worktrees: readonly WorktreeSnapshot[] = []) {
	const list = vi.fn(async () => [...worktrees]);
	return { list, isInUse: () => false };
}

/** The panel schedules its worktree refresh on a zero-delay timer. */
async function flushWorktreeRefresh(): Promise<void> {
	await new Promise((resolve) => setTimeout(resolve, 0));
}

type WorktreeActionBinding =
	| "app.orchestrator.worktree.create"
	| "app.orchestrator.worktree.integrate"
	| "app.orchestrator.worktree.remove";

/** Resolve an action key through the singleton, the same way the panel matches it. */
function actionKey(id: WorktreeActionBinding): string {
	const keys = getKeybindings().getKeys(id);
	expect(keys.length).toBeGreaterThan(0);
	return keys[0]!;
}

/** Panel with grouping enabled and the fake provider's worktrees already loaded. */
async function groupedPanel(
	worktrees: readonly WorktreeSnapshot[],
	agents: readonly OrchestratorPanelAgent[],
): Promise<OrchestratorPanelComponent> {
	const panel = new OrchestratorPanelComponent();
	const provider = fakeWorktreeProvider(worktrees);
	panel.setWorktreeProvider(provider.list, provider.isInUse);
	await flushWorktreeRefresh();
	panel.setAgents(agents);
	return panel;
}

describe("orchestrator panel", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
		setLocale("en");
	});

	test("shows an empty state that keeps the root entry and the pending row", () => {
		const rows = buildAgentRows({ agents: [], selectedIndex: 0, mainSelected: true }, undefined);
		expect(rows[0]?.kind).toBe("main");
		expect(rows[0]?.text).toContain(t("orchestrator.panel.orchestratorIdle"));
		// The pending row is always present, also with nothing waiting.
		expect(rows[1]).toMatchObject({ kind: "pending" });
		expect(rows[1]?.text).toContain(t("orchestrator.panel.pending", { count: 0 }));
		// The empty state hangs off the root row, so the panel still reads as one tree.
		expect(rows[2]?.text.startsWith(" └ ")).toBe(true);
		expect(rows[2]?.text).toContain(t("orchestrator.panel.empty"));
		// No hint row sits between the tree and the footer.
		expect(rows).toHaveLength(3);
		// The root row names the orchestrator on purpose; no raw message key may leak into the rows.
		expect(rows.map((row) => row.text).join("\n")).not.toMatch(/orchestrator\./i);
	});

	test("reads the root session's own state on the root row, not its agents'", () => {
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 }, undefined);
		expect(rows[0]).toMatchObject({ kind: "main", selected: false });
		// A running child does not make the orchestrator itself busy.
		expect(rows[0]?.text).toContain(t("orchestrator.panel.orchestratorIdle"));
		expect(rows[2]).toMatchObject({ kind: "agent", taskId: "task-1" });
		const running = buildAgentRows({ agents: [], selectedIndex: 0, rootRunning: true }, undefined);
		expect(running[0]?.text).toContain(t("orchestrator.panel.orchestratorRunning"));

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
		expect(selected[2]).toMatchObject({ kind: "agent", selected: false });
		expect(selected[2]?.text.startsWith("›")).toBe(false);
	});

	test("shows the working task count on the root row and attention on the pending row", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				rootRunning: true,
				pendingCount: 2,
				attentionCount: 1,
				tasks: [
					{ taskId: "t-1", title: "a", working: true, worktrees: [] },
					{ taskId: "t-2", title: "b", worktrees: [] },
				],
			},
			undefined,
		);
		expect(rows[0]?.text).toBe(
			`  ${t("orchestrator.panel.orchestratorRunning")} · ${t("orchestrator.panel.tasksWorking", { working: 1, total: 2 })}`,
		);
		expect(rows[1]).toMatchObject({ kind: "pending", badge: t("orchestrator.panel.attention", { count: 1 }) });
		expect(rows[1]?.text).toContain(t("orchestrator.panel.pending", { count: 2 }));
	});

	test("renders the stuck facts as one compact line below the pending row", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				health: [
					{ kind: "silent", where: "保存按钮", elapsedMs: 12 * 60_000 },
					{ kind: "dead", where: "export", elapsedMs: 60_000 },
				],
			},
			undefined,
		);
		expect(rows[2]?.kind).toBe("health");
		expect(rows[2]?.text).toContain(t("orchestrator.panel.stuck"));
		expect(rows[2]?.text).toContain(`保存按钮 ${t("orchestrator.panel.health.silent")} 12m`);
		expect(rows[2]?.text).toContain(`export ${t("orchestrator.panel.health.dead")} 1m`);
		expect(nextSelectableRowIndex(rows, 1, 1)).toBe(-1);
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
		expect(rows[0]?.text.indexOf(t("orchestrator.panel.orchestratorIdle"))).toBe(2);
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
		// The fixture is already in status-tier order, which is the order the panel emits.
		const statuses = ["queued", "running", "stalled", "completed", "failed", "cancelled", "interrupted"] as const;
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
			for (const word of [
				"Queued",
				"Running",
				"Completed",
				"Failed",
				"Cancelled",
				"Interrupted",
				"Stalled",
				"Blocked",
			]) {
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
			["queued", "running", "completed", "failed", "cancelled", "interrupted", "stalled"].map((status) =>
				statusMarker(status as OrchestratorPanelAgent["status"]),
			),
		).toEqual(["⏸", "▶", "✓", "✕", "⊘", "⋯", "!"]);
		expect(
			["queued", "running", "completed", "failed", "cancelled", "interrupted", "stalled"].map((status) =>
				statusColor(status as OrchestratorPanelAgent["status"]),
			),
		).toEqual(["dim", "accent", "success", "error", "muted", "warning", "warning"]);
	});

	test("keeps the state characters visible in a narrow panel", () => {
		// The fixture is already in status-tier order, which is the order the panel emits.
		const statuses = ["queued", "running", "stalled", "completed", "failed", "cancelled", "interrupted"] as const;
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
		const row = buildAgentRows({ agents: [agent({ taskId: "task-1", task })], selectedIndex: 0 }, undefined)[2]!;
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

	test("renders the contextual panel hint from the keybinding table", () => {
		setKeybindings(new KeybindingsManager({ "app.orchestrator.cancelAgent": "k" }));
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		const hints: string[] = [];
		panel.onFocusHint = (hint) => hints.push(stripTerminalSequences(hint));
		panel.focused = true;
		// The hint shows once when the panel takes focus, not on every focus write.
		panel.focused = true;
		expect(hints).toHaveLength(1);
		expect(hints[0]).toContain("k Cancel");
		expect(hints[0]).toContain(t("orchestrator.panel.hint.cancelTurn"));
		// No row carries the hint: the tree ends directly above the footer.
		const rows = buildAgentRows({ agents: [agent({ taskId: "task-1" })], selectedIndex: 0 }, undefined);
		expect(rows.map((row) => stripTerminalSequences(row.text)).join("\n")).not.toContain("k Cancel");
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

		// Row 0 is the orchestrator, row 1 the pending row, then the first and second agents.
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

		// Up passes the pending row on its way to the orchestrator row.
		panel.handleInput("\x1b[A");
		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBeUndefined();
		panel.handleInput("\r");
		expect(openMain).toHaveBeenCalledOnce();
		expect(open).not.toHaveBeenCalled();

		panel.handleInput("\x1b[B");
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
		panel.handleInput("\x1b[A");
		panel.handleInput("x");
		panel.handleInput("\r");

		expect(cancel).not.toHaveBeenCalled();
		expect(open).not.toHaveBeenCalled();
		expect(openMain).toHaveBeenCalledOnce();
	});

	test("cancels only the selected agent and nothing from the main row", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" }), agent({ taskId: "task-2" })]);
		const cancel = vi.fn();
		const cancelTurn = vi.fn();
		panel.onCancelAgent = cancel;
		panel.onCancelTurn = cancelTurn;

		// The first agent owns the cursor after setAgents.
		expect(panel.getSelectedTaskId()).toBe("task-1");
		panel.handleInput("\x1b[B");
		panel.handleInput("x");
		expect(cancel).toHaveBeenLastCalledWith("task-2");
		// Escape interrupts the orchestrator's turn even with an agent selected; it cancels no agent.
		panel.handleInput("\x1b");
		expect(cancelTurn).toHaveBeenCalledOnce();
		expect(cancel).toHaveBeenCalledOnce();

		// The main row is not a task, so the cancel-agent key must not cancel anything from it.
		panel.handleInput("\x1b[A");
		panel.handleInput("\x1b[A");
		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBeUndefined();
		panel.handleInput("x");
		expect(cancel).toHaveBeenCalledOnce();
	});

	test("selects no agent while a worktree group header is selected", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");
		expect(panel.getSelectedTaskId()).toBeUndefined();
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

		// Lines 0 and 1 are the orchestrator and pending rows, so line 3 wraps the first agent.
		const result = panel.handleMouse(mouseEvent(3));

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

		// Rows 0 and 1 hold the orchestrator and pending rows; each agent owns one row.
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
		// Each agent owns exactly one row; nothing is inserted below it for the selected task.
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(2);
	});

	test("expands the selected agent's full task on its own row", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-a");
		const selected = rows.find((row) => row.kind === "agent" && row.taskId === "task-a");
		const other = rows.find((row) => row.kind === "agent" && row.taskId === "task-b");

		expect(selected?.text.endsWith(cleanTask(LONG_TASK_A))).toBe(true);
		expect(selected?.text).not.toContain("…");
		expect(other?.text).toContain(collapsedTask(LONG_TASK_B));
		expect(other?.text).toContain("…");
		// Exactly one agent expands, and no separate description row exists.
		expect(rows.filter((row) => row.kind === "agent" && !row.text.includes("…"))).toHaveLength(1);
		expect(rows.some((row) => row.kind === "todo" && row.text.includes(cleanTask(LONG_TASK_B)))).toBe(false);
	});

	test("collapses the previous agent when the selection moves", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 1 }, "task-b");
		const selected = rows.find((row) => row.kind === "agent" && row.taskId === "task-b");
		const other = rows.find((row) => row.kind === "agent" && row.taskId === "task-a");

		expect(selected?.text.endsWith(cleanTask(LONG_TASK_B))).toBe(true);
		expect(selected?.text).not.toContain("…");
		expect(other?.text).toContain(collapsedTask(LONG_TASK_A));
		expect(other?.text).toContain("…");
		expect(rows.filter((row) => row.kind === "agent" && !row.text.includes("…"))).toHaveLength(1);
	});

	test("navigates between agent rows and never lands on a non-agent row", () => {
		const agents = [agent({ taskId: "task-a", task: LONG_TASK_A }), agent({ taskId: "task-b", task: LONG_TASK_B })];
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-a");
		const aIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === "task-a");
		const bIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === "task-b");

		expect(nextSelectableRowIndex(rows, aIndex, 1)).toBe(bIndex);
		expect(nextSelectableRowIndex(rows, bIndex, -1)).toBe(aIndex);
		// Walking down from A may only land on rows that resolve to a task id.
		for (let index = aIndex; index !== -1; index = nextSelectableRowIndex(rows, index, 1)) {
			expect(rows[index]?.kind).toBe("agent");
			expect(rows[index]?.taskId).toBeTruthy();
		}
		// The pending row is the boundary above the first agent, so Up from A lands on it.
		expect(rows[nextSelectableRowIndex(rows, aIndex, -1)]?.kind).toBe("pending");

		// The live panel agrees: Down lands on B and Up returns to A.
		const panel = new OrchestratorPanelComponent();
		panel.setAgents(agents);
		expect(panel.getSelectedTaskId()).toBe("task-a");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-b");
		panel.handleInput("\x1b[A");
		expect(panel.getSelectedTaskId()).toBe("task-a");
	});

	test("renders every wrapped line of the expanded task without truncating it", () => {
		const task = `${LONG_TASK_A} and then keep going with more detail that must survive the sidebar width`;
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-a", task })]);
		const lines = renderPanel(panel, 40, 30).map(stripTerminalSequences);

		const rows = buildAgentRows({ agents: [agent({ taskId: "task-a", task })], selectedIndex: 0 }, "task-a");
		const selected = rows.find((row) => row.kind === "agent" && row.taskId === "task-a");
		expect(selected).toBeDefined();
		const wrapped = wrapRowText(selected!, 40);
		expect(wrapped.length).toBeGreaterThan(1);
		for (const line of wrapped) {
			expect(line).not.toContain("…");
			expect(lines).toContain(line);
		}
		expect(lines.filter((line) => wrapped.includes(line))).toHaveLength(wrapped.length);
	});

	test("collapses the old task and expands the new one in the same render", () => {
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

		// Row 2 is the agent and nothing follows it.
		expect(panel.handleMouse(mouseEvent(3))).toMatchObject({ handled: true, focus: true });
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
		expect(buildMetricsCells(undefined)).toEqual(["TTFT —", "CTX —", "TPS —", "CACHE —"]);
		expect(buildMetricsCells({})).toEqual(["TTFT —", "CTX —", "TPS —", "CACHE —"]);
		expect(
			buildMetricsCells({ ttftMs: 150, contextPercent: 42.4, tokensPerSecond: 12.34, cacheHitRate: 90.4 }),
		).toEqual(["TTFT 150ms", "CTX 42%", "TPS 12.3", "CACHE 90%"]);
	});

	// Zero history (no billed prompt tokens yet) has no hit rate, so the cell reads as unknown
	// instead of dividing by zero.
	test("renders an unknown cache hit rate for a session without history", () => {
		expect(computeCacheHitRate({ input: 0, cacheRead: 0, cacheWrite: 0 })).toBeUndefined();
		const cells = buildMetricsCells({ cacheHitRate: computeCacheHitRate({ input: 0, cacheRead: 0, cacheWrite: 0 }) });
		expect(cells[3]).toBe("CACHE —");
	});

	test("keeps all four footer cells, shrinking the labels before any value when narrow", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 1500, contextPercent: 12, tokensPerSecond: 186.9, cacheHitRate: 0 });

		const footer = stripTerminalSequences(renderPanel(panel, 38, 20).at(-1) ?? "");
		expect(footer).toBe("TTFT 1.5s CTX 12% TPS 186.9 CACHE 0%");

		// Narrower than the labelled line: the labels go, all four readings stay in order.
		for (const width of [30, 20]) {
			const narrow = stripTerminalSequences(renderPanel(panel, width, 20).at(-1) ?? "");
			expect(narrow).toBe("1.5s·12%·186.9·0%");
		}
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

	test("formats the cache hit rate as a whole percentage, with a real 0% kept", () => {
		for (const value of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, undefined]) {
			expect(formatCacheHitRate(value)).toBe("—");
		}
		expect(formatCacheHitRate(0)).toBe("0%");
		expect(formatCacheHitRate(90.4)).toBe("90%");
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

	test("never cuts a timing value while the readings fit", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "task-1" })]);
		panel.setMetrics({ ttftMs: 1500, contextPercent: 12, tokensPerSecond: 186.9 });

		const narrow = stripTerminalSequences(renderPanel(panel, 20, 20).at(-1) ?? "");
		expect(narrow).toContain("1.5s");
		expect(narrow).toContain("12%");
		expect(narrow).toContain("186.9");
		expect(narrow).not.toContain("…");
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
		const footer = () => stripTerminalSequences(renderPanel(panel, 38).at(-1) ?? "");

		expect(footer()).toContain("CTX 11%");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("task-2");
		expect(footer()).toContain("CTX 11%");

		panel.setMetrics({ ttftMs: 40, contextPercent: 55, tokensPerSecond: 9 });
		expect(footer()).toContain("CTX 55%");
		expect(footer()).toContain("TTFT 40ms");
	});

	test("renders the stalled state label in en and zh", () => {
		expect(formatAssignmentStatus("stalled")).toBe("Stalled");
		setLocale("zh");
		try {
			expect(formatAssignmentStatus("stalled")).toBe("停滞");
			expect(formatAssignmentStatus("interrupted")).toBe("已中断");
		} finally {
			setLocale("en");
		}
		// The removed label must not linger in either catalog.
		expect(getMessageKeys()).not.toContain("orchestrator.blocked");
		expect(getMessageKeys()).toContain("orchestrator.stalled");
	});

	test("tiers every task state for ordering", () => {
		expect(agentStatusTier("running")).toBe(0);
		expect(agentStatusTier("queued")).toBe(0);
		expect(agentStatusTier("created")).toBe(1);
		expect(agentStatusTier("stalled")).toBe(1);
		for (const status of ["completed", "cancelled", "failed", "interrupted", "reported"] as const) {
			expect(agentStatusTier(status)).toBe(2);
		}
	});

	test("orders agents by tier without mutating the input", () => {
		const input = [
			agent({ taskId: "a", status: "completed" }),
			agent({ taskId: "b", status: "running" }),
			agent({ taskId: "c", status: "stalled" }),
			agent({ taskId: "d", status: "queued" }),
			agent({ taskId: "e", status: "failed" }),
			agent({ taskId: "f", status: "created" }),
		];
		const snapshot = input.map((entry) => entry.taskId);

		const ordered = orderAgentsByStatus(input);

		expect(ordered.map((entry) => entry.taskId)).toEqual(["b", "d", "c", "f", "a", "e"]);
		// The tier sort is stable, so same-tier agents keep the order they arrived in.
		expect(ordered.filter((entry) => agentStatusTier(entry.status) === 0).map((entry) => entry.taskId)).toEqual([
			"b",
			"d",
		]);
		expect(ordered.filter((entry) => agentStatusTier(entry.status) === 2).map((entry) => entry.taskId)).toEqual([
			"a",
			"e",
		]);
		expect(input.map((entry) => entry.taskId)).toEqual(snapshot);
	});

	test("emits tier-ordered flat rows without group headers when grouping is off", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "done", status: "completed", worktreeId: "wt-1" }),
					agent({ taskId: "active", status: "running", worktreeId: "wt-2" }),
				],
				selectedIndex: 0,
				// Supplying the snapshot list alone must not turn grouping on.
				worktrees: [
					{ id: "wt-1", name: "first" },
					{ id: "wt-2", name: "second" },
				],
			},
			undefined,
		);
		expect(rows.some((row) => row.kind === "worktreeGroup")).toBe(false);
		expect(rows.filter((row) => row.kind === "agent").map((row) => row.taskId)).toEqual(["active", "done"]);
	});

	test("keeps the cursor and description on the same task after reordering", () => {
		const agents = [
			agent({ taskId: "task-done", status: "completed", task: "finished work" }),
			agent({ taskId: "task-live", status: "running", task: "active work" }),
		];
		// The selected slot still names task-done, which sorts last in the emitted rows.
		const rows = buildAgentRows({ agents, selectedIndex: 0 }, "task-done");
		const selectedRows = rows.filter((row) => row.kind === "agent" && row.selected === true);

		expect(selectedRows).toHaveLength(1);
		expect(selectedRows[0]?.taskId).toBe("task-done");
		expect(selectedRows[0]?.text.startsWith("›")).toBe(true);
		// The selection and its full description stay on the same agent row, with no extra row.
		expect(selectedRows[0]?.text.endsWith("finished work")).toBe(true);
		expect(rows.filter((row) => row.taskId === "task-done").map((row) => row.kind)).toEqual(["agent"]);
	});

	test("selects and expands a group header when it is clicked", async () => {
		const panel = new OrchestratorPanelComponent();
		panel.setWorktreeProvider(
			async () => [],
			() => false,
		);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "task-1" })]);
		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		const headerLine = lines.findIndex((line) => line.includes(t("orchestrator.worktree.root")));
		expect(headerLine).toBeGreaterThan(0);

		panel.handleMouse(mouseEvent(headerLine));

		expect(panel.getSelectedWorktreeId()).toBe("root");
		expect(panel.getSelectedTaskId()).toBeUndefined();
	});

	test("shows the phase badge on a collapsed group header and nothing for an idle group", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "a1", worktreeId: "wt-busy" }),
					agent({ taskId: "a2", worktreeId: "wt-busy" }),
					agent({ taskId: "b1", status: "stalled", worktreeId: "wt-idle" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "wt-busy", name: "busy" },
					{ id: "wt-idle", name: "idle" },
				],
			},
			undefined,
		);
		// Every group starts collapsed, so this is the core requirement: the phase is visible
		// without expanding the group.
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(0);
		const busy = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-busy")!;
		const idle = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-idle")!;
		expect(busy.text.endsWith(` ${t("orchestrator.groupPhase.executing", { count: 2 })}`)).toBe(true);
		// A stalled agent does not participate in any phase, so its group has no badge at all.
		expect(idle.badge).toBeUndefined();
		expect(idle.text).not.toContain("stalled");
	});

	test("shows the executed phase with only the running agents counted", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "a1", status: "running", worktreeId: "wt-a" }),
					agent({ taskId: "a2", status: "completed", worktreeId: "wt-a" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
		expect(header.text).toContain(t("orchestrator.groupPhase.executing", { count: 1 }));
	});

	test("falls back to the done phase when no agent is active", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "a1", status: "completed", worktreeId: "wt-a" }),
					agent({ taskId: "a2", status: "completed", worktreeId: "wt-a" }),
					agent({ taskId: "a3", status: "failed", worktreeId: "wt-a" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
		expect(header.text).toContain(t("orchestrator.groupPhase.done", { count: 2 }));
	});

	test("shows no badge for a group with only a stalled agent", () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "a1", status: "stalled", worktreeId: "wt-a" })],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
		expect(header.badge).toBeUndefined();
		expect(header.text).toBe(`  ${GROUP_GLYPH_COLLAPSED} alpha`);
	});

	test("prioritizes the investigating phase over executing", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "w1", role: "worker", status: "running", worktreeId: "wt-a" }),
					agent({ taskId: "s1", role: "scout", status: "running", worktreeId: "wt-a" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
		expect(header.text).toContain(t("orchestrator.groupPhase.investigating", { count: 1 }));
		expect(header.text).not.toContain("executing");
	});

	test("prioritizes a running reviewer over completed agents", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "r1", role: "reviewer", status: "running", worktreeId: "wt-a" }),
					agent({ taskId: "a1", status: "completed", worktreeId: "wt-a" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
		expect(header.text).toContain(t("orchestrator.groupPhase.reviewing", { count: 1 }));
		expect(header.text).not.toContain(t("orchestrator.groupPhase.done", { count: 1 }));
	});

	test("renders the group badge in zh", () => {
		setLocale("zh");
		try {
			const rows = buildAgentRows(
				{
					agents: [agent({ taskId: "a1", status: "queued", worktreeId: "wt-a" })],
					selectedIndex: 0,
					worktreeGrouping: true,
					worktrees: [{ id: "wt-a", name: "alpha" }],
				},
				undefined,
			);
			const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-a")!;
			expect(header.text).toContain(t("orchestrator.groupPhase.executing", { count: 1 }));
			expect(header.text).toContain("执行中");
		} finally {
			setLocale("en");
		}
	});

	test("never shows a raw worktree id and localizes the root label", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "task-1", status: "completed", worktreeId: "wt-0a1b2c3d" }),
					agent({ taskId: "task-2", status: "completed" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-known", name: "known" }],
			},
			undefined,
		);
		const labels = rows.filter((row) => row.kind === "worktreeGroup").map((row) => row.text);
		const done = t("orchestrator.groupPhase.done", { count: 1 });
		// A worktree the list does not know is stale: its group is dropped with its agents, so the
		// panel never shows the raw id for it either.
		expect(labels).not.toContain(`  ${GROUP_GLYPH_COLLAPSED} ${t("orchestrator.worktree.unnamed")} ${done}`);
		expect(labels).not.toContain("wt-0a1b2c3d");
		expect(labels).toContain(`  ${GROUP_GLYPH_COLLAPSED} ${t("orchestrator.worktree.root")} ${done}`);
		// The standalone known worktree has no agents, so it carries no phase count.
		expect(labels).toContain(`  ${GROUP_GLYPH_COLLAPSED} known`);

		setLocale("zh");
		try {
			const localized = buildAgentRows(
				{
					agents: [agent({ taskId: "task-1", status: "completed" })],
					selectedIndex: 0,
					worktreeGrouping: true,
					worktrees: [],
				},
				undefined,
			);
			expect(localized.find((row) => row.kind === "worktreeGroup")?.text).toBe(
				`  ${GROUP_GLYPH_COLLAPSED} 根 worktree ${t("orchestrator.groupPhase.done", { count: 1 })}`,
			);
		} finally {
			setLocale("en");
		}
	});

	test("renders one hierarchy with the main row first and no tabs row", async () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1", worktreeId: "wt-a" })],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		expect(rows[0]?.kind).toBe("main");
		expect(rows[1]?.kind).toBe("pending");
		// The single hierarchy has no tab row: every row is a main, pending, group, agent, or todo row.
		const kinds = new Set(rows.map((row) => row.kind));
		for (const kind of kinds) expect(["main", "pending", "worktreeGroup", "agent", "todo"]).toContain(kind);

		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "task-1", worktreeId: "wt-a" })]);
		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		expect(lines[0]).toContain(t("orchestrator.panel.orchestratorIdle"));
		expect(lines.some((line) => line.includes(t("orchestrator.panel.agentsTab")))).toBe(false);
		expect(lines.some((line) => line.includes(t("orchestrator.panel.worktreesTab")))).toBe(false);
	});

	test("orders root first, then tier-0 groups, then populated groups, then empty groups", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "root-done", status: "completed" }),
					agent({ taskId: "active", status: "running", worktreeId: "wt-active" }),
					agent({ taskId: "stalled", status: "stalled", worktreeId: "wt-stalled" }),
					agent({ taskId: "done", status: "completed", worktreeId: "wt-done" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "wt-empty", name: "empty" },
					{ id: "wt-done", name: "done" },
					{ id: "wt-active", name: "active" },
					{ id: "wt-stalled", name: "stalled" },
				],
			},
			undefined,
		);
		const headers = rows.filter((row) => row.kind === "worktreeGroup").map((row) => row.worktreeId);
		expect(headers).toEqual(["root", "wt-active", "wt-stalled", "wt-done", "wt-empty"]);
	});

	test("starts every group collapsed so no agent row appears until a header is expanded", async () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1", task: "hidden task", worktreeId: "wt-a" })],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
			},
			undefined,
		);
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(0);
		expect(rows.filter((row) => row.kind === "worktreeGroup")).toHaveLength(2);

		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "task-1", task: "hidden task", worktreeId: "wt-a" })]);
		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		expect(lines.some((line) => line.includes("hidden task"))).toBe(false);
	});

	test("toggles a group open and closed with the confirm key", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		// Move the cursor past the pending row and the root worktree onto the alpha header.
		panel.handleInput("\x1b[B");
		panel.handleInput("\x1b[B");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");
		expect(lines().some((line) => line.includes("alpha work"))).toBe(false);

		panel.handleInput("\r");
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);

		panel.handleInput("\r");
		expect(panel.getExpandedWorktreeIds()).toEqual([]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(false);
	});

	test("expands two groups at once and keeps the first expanded when the second opens", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" }), worktree({ id: "wt-b", name: "beta" })],
			[
				agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" }),
				agent({ taskId: "b1", task: "beta work", worktreeId: "wt-b" }),
			],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("beta"))));
		expect(panel.getExpandedWorktreeIds().sort()).toEqual(["wt-a", "wt-b"]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);
		expect(lines().some((line) => line.includes("beta work"))).toBe(true);
	});

	test("selecting a different group header does not change any expansion", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" }), worktree({ id: "wt-b", name: "beta" })],
			[
				agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" }),
				agent({ taskId: "b1", task: "beta work", worktreeId: "wt-b" }),
			],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);

		// Keyboard selection moves the cursor without touching expansion: down past the expanded
		// agent row lands on the beta header.
		panel.handleInput("\x1b[B");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedWorktreeId()).toBe("wt-b");
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);
		expect(lines().some((line) => line.includes("beta work"))).toBe(false);
	});

	test("clicking a header toggles it", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getExpandedWorktreeIds()).toEqual([]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(false);
	});

	test("keeps a group expanded while its agent is selected and when main is selected", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha work"))));
		expect(panel.getSelectedTaskId()).toBe("a1");
		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);

		panel.handleMouse(mouseEvent(0));
		expect(panel.getSelectedTaskId()).toBeUndefined();
		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(true);
	});

	test("drops expanded ids for groups that disappeared and keeps the rest", async () => {
		// No worktree snapshots, so each group exists only while an agent references it.
		const panel = await groupedPanel(
			[],
			[
				agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" }),
				agent({ taskId: "b1", task: "beta work", worktreeId: "wt-b" }),
			],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		// Neither worktree is in the list, so both read as the unnamed placeholder: alpha comes first.
		const unnamed = (nth: number) =>
			lines()
				.map((line, index) => (line.includes(t("orchestrator.worktree.unnamed")) ? index : -1))
				.filter((index) => index >= 0)[nth]!;
		panel.handleMouse(mouseEvent(unnamed(0)));
		panel.handleMouse(mouseEvent(unnamed(1)));
		expect(panel.getExpandedWorktreeIds().sort()).toEqual(["wt-a", "wt-b"]);

		// The beta group disappears with its last agent, so its expansion is dropped.
		panel.setAgents([agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })]);
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);
	});

	test("labels a removed worktree's group by the name the host remembers", async () => {
		// No worktree snapshots: the group exists only while an agent references the removed id.
		const panel = await groupedPanel([], [agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })]);
		setWorktreeNameResolver((id) => (id === "wt-a" ? "alpha" : undefined));
		try {
			const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
			expect(lines().some((line) => line.includes("alpha") && line.includes(GROUP_GLYPH_COLLAPSED))).toBe(true);
			expect(lines().some((line) => line.includes(t("orchestrator.worktree.unnamed")))).toBe(false);
		} finally {
			setWorktreeNameResolver(undefined);
		}
	});

	test("drops a stale agent group whose worktree the snapshot no longer lists", async () => {
		// The agent's assignment survived its task and its worktree: with a snapshot list present
		// and the referenced id gone from it, the group has nothing to show or act on.
		const panel = await groupedPanel(
			[worktree({ id: "wt-live", name: "live" })],
			[
				agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-gone" }),
				agent({ taskId: "b1", task: "live work", worktreeId: "wt-live" }),
			],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		expect(lines().some((line) => line.includes("alpha work"))).toBe(false);
		expect(lines().some((line) => line.includes(t("orchestrator.worktree.unnamed")))).toBe(false);
		expect(lines().some((line) => line.includes("live") && line.includes(GROUP_GLYPH_COLLAPSED))).toBe(true);
	});

	test("clears expansion when grouping is disabled", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getExpandedWorktreeIds()).toEqual(["wt-a"]);

		panel.setWorktreeProvider(undefined, undefined);

		expect(panel.getExpandedWorktreeIds()).toEqual([]);
	});

	test("navigates main, group headers, and agent rows while skipping todo and empty rows", async () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({
						taskId: "a1",
						worktreeId: "wt-a",
						todos: [{ content: "a todo", status: "pending" }],
					}),
					agent({ taskId: "a2", status: "completed", worktreeId: "wt-a" }),
					agent({ taskId: "b1", worktreeId: "wt-b" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "wt-a", name: "alpha" },
					{ id: "wt-b", name: "beta" },
				],
				selectedWorktreeId: "wt-a",
				expandedWorktreeIds: ["wt-a"],
			},
			undefined,
		);
		const visited: string[] = [];
		for (
			let index = nextSelectableRowIndex(rows, -1, 1);
			index !== -1;
			index = nextSelectableRowIndex(rows, index, 1)
		) {
			visited.push(rows[index]!.kind);
		}
		expect(visited).toEqual(["main", "pending", "worktreeGroup", "worktreeGroup", "agent", "agent", "worktreeGroup"]);
		expect(visited).not.toContain("todo");
		expect(visited).not.toContain("empty");

		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "a1", worktreeId: "wt-a" })]);
		panel.handleInput("\x1b[B");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedWorktreeId()).toBe("root");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");
		// The agent row only exists once the group is expanded; the confirm key toggles it.
		panel.handleInput("\r");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("a1");
	});

	test("selects and expands a clicked group header", async () => {
		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })]);
		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		const headerLine = lines.findIndex((line) => line.includes("alpha"));

		panel.handleMouse(mouseEvent(headerLine));

		expect(panel.getSelectedWorktreeId()).toBe("wt-a");
		expect(panel.getSelectedTaskId()).toBeUndefined();
		expect(
			renderPanel(panel, 40, 20)
				.map(stripTerminalSequences)
				.some((line) => line.includes("alpha work")),
		).toBe(true);
	});

	test("falls back to the group header when the selected agent disappears and to main when the group disappears", () => {
		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-b", name: "beta" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		panel.setAgents([
			agent({ taskId: "a1", worktreeId: "wt-a" }),
			agent({ taskId: "a2", worktreeId: "wt-a" }),
			agent({ taskId: "b1", worktreeId: "wt-b" }),
		]);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes(t("orchestrator.worktree.unnamed")))));
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("worker"))));
		expect(panel.getSelectedTaskId()).toBe("a1");

		panel.setAgents([agent({ taskId: "a2", worktreeId: "wt-a" }), agent({ taskId: "b1", worktreeId: "wt-b" })]);
		expect(panel.getSelectedTaskId()).toBeUndefined();
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");

		panel.setAgents([agent({ taskId: "b1", worktreeId: "wt-b" })]);
		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		expect(panel.getSelectedTaskId()).toBeUndefined();
	});

	test("renders the flat list and clears group selection when grouping is disabled", async () => {
		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })]);
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");

		panel.setWorktreeProvider(undefined, undefined);

		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		expect(panel.getSelectedTaskId()).toBeUndefined();
		const flat = lines();
		expect(flat.some((line) => line.includes(GROUP_GLYPH_COLLAPSED))).toBe(false);
		expect(flat.some((line) => line.includes("alpha work"))).toBe(true);
	});

	test("styles the selected group header with the expanded glyph, accent color, and selected background", async () => {
		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([
			worktree({ id: "wt-a", name: "alpha" }),
			worktree({ id: "wt-b", name: "beta" }),
		]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "a1", worktreeId: "wt-a" }), agent({ taskId: "b1", worktreeId: "wt-b" })]);
		panel.focused = true;
		const stripped = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(stripped().findIndex((line) => line.includes("alpha"))));

		const raw = renderPanel(panel, 40, 20);
		const accentAnsi = theme.fg("accent", "X").slice(0, -"X\x1b[39m".length);
		const selectedBgAnsi = theme.bg("selectedBg", "X").slice(0, -"X\x1b[49m".length);
		const selectedHeader = raw.find((line) => stripTerminalSequences(line).includes("alpha"))!;
		const otherHeader = raw.find((line) => stripTerminalSequences(line).includes("beta"))!;

		expect(stripTerminalSequences(selectedHeader)).toContain(GROUP_GLYPH_EXPANDED);
		expect(stripTerminalSequences(otherHeader)).toContain(GROUP_GLYPH_COLLAPSED);
		expect(selectedHeader.startsWith(selectedBgAnsi + accentAnsi)).toBe(true);
		expect(otherHeader.startsWith(accentAnsi)).toBe(true);
		expect(otherHeader.startsWith(selectedBgAnsi)).toBe(false);
	});

	test("nests grouped agents and their todos under the group header with per-group connectors", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({
						taskId: "a1",
						worktreeId: "wt-a",
						todos: [{ content: "a todo", status: "pending" }],
					}),
					agent({ taskId: "a2", status: "completed", worktreeId: "wt-a" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-a", name: "alpha" }],
				selectedWorktreeId: "wt-a",
				expandedWorktreeIds: ["wt-a"],
			},
			undefined,
		);
		const agents = rows.filter((row) => row.kind === "agent");
		const todo = rows.find((row) => row.kind === "todo")!;
		expect(agents[0]?.text.startsWith(`${GROUP_INDENT} ├ `)).toBe(true);
		expect(agents[1]?.text.startsWith(`${GROUP_INDENT} └ `)).toBe(true);
		expect(todo.text.startsWith(`${GROUP_INDENT} │  `)).toBe(true);
		expect(todo.text.indexOf("│")).toBe(agents[0]?.text.indexOf("├"));
	});

	test("emits agent rows for every expanded group and only headers for collapsed ones", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "a1", worktreeId: "wt-a" }),
					agent({ taskId: "b1", worktreeId: "wt-b" }),
					agent({ taskId: "c1", worktreeId: "wt-c" }),
				],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "wt-a", name: "alpha" },
					{ id: "wt-b", name: "beta" },
					{ id: "wt-c", name: "gamma" },
				],
				expandedWorktreeIds: ["wt-a", "wt-b"],
			},
			undefined,
		);
		expect(rows.filter((row) => row.kind === "agent").map((row) => row.taskId)).toEqual(["a1", "b1"]);
		const headers = rows.filter((row) => row.kind === "worktreeGroup");
		expect(headers.find((row) => row.worktreeId === "wt-a")?.text).toContain(GROUP_GLYPH_EXPANDED);
		expect(headers.find((row) => row.worktreeId === "wt-b")?.text).toContain(GROUP_GLYPH_EXPANDED);
		expect(headers.find((row) => row.worktreeId === "wt-c")?.text).toContain(GROUP_GLYPH_COLLAPSED);
	});

	test("renders an empty worktree header without agent rows", () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "a1", worktreeId: "wt-a" })],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "wt-a", name: "alpha" },
					{ id: "wt-empty", name: "empty" },
				],
				expandedWorktreeIds: ["wt-a"],
			},
			undefined,
		);
		const emptyHeader = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-empty");
		expect(emptyHeader?.text).toContain("empty");
		expect(rows.filter((row) => row.kind === "agent")).toHaveLength(1);
	});

	test("keeps a long group header inside the 38-column body", async () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "a1", worktreeId: "wt-long" })],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [{ id: "wt-long", name: "x".repeat(60) }],
			},
			undefined,
		);
		const header = rows.find((row) => row.kind === "worktreeGroup" && row.worktreeId === "wt-long")!;
		expect(header.text).toContain("…");
		// The badge shares the same budget, so a long label plus a badge still fits on one line.
		expect(header.text).toContain(t("orchestrator.groupPhase.executing", { count: 1 }));
		expect(visibleWidth(header.text)).toBeLessThanOrEqual(38);
		const wrapped = wrapRowText(header, 38);
		expect(wrapped).toHaveLength(1);
		for (const line of wrapped) expect(visibleWidth(line)).toBeLessThanOrEqual(38);

		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-long", name: "x".repeat(60) })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		panel.setAgents([agent({ taskId: "a1", worktreeId: "wt-long" })]);
		const lines = renderPanel(panel, 38, 20).map(stripTerminalSequences);
		expect(lines.some((line) => line.includes("…"))).toBe(true);
		for (const line of renderPanel(panel, 38, 20)) expect(visibleWidth(line)).toBeLessThanOrEqual(38);
	});

	test("refreshes worktrees on provider changes and mutations but not on plain re-renders", async () => {
		const panel = new OrchestratorPanelComponent();
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		expect(provider.list).toHaveBeenCalledTimes(1);

		renderPanel(panel, 40, 20);
		renderPanel(panel, 40, 20);
		renderPanel(panel, 40, 20);
		expect(provider.list).toHaveBeenCalledTimes(1);

		panel.refreshWorktreesNow();
		await flushWorktreeRefresh();
		expect(provider.list).toHaveBeenCalledTimes(2);

		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		expect(provider.list).toHaveBeenCalledTimes(3);
	});

	test("re-pulls the worktree list as a side effect of refresh(), debounced", async () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "a1" })]);
		const provider = fakeWorktreeProvider([worktree({ id: "wt-a", name: "alpha" })]);
		panel.setWorktreeProvider(provider.list, provider.isInUse);
		await flushWorktreeRefresh();
		expect(provider.list).toHaveBeenCalledTimes(1);

		panel.refresh();
		// Debounced: not pulled synchronously with refresh().
		expect(provider.list).toHaveBeenCalledTimes(1);
		await new Promise((resolve) => setTimeout(resolve, 250));
		expect(provider.list).toHaveBeenCalledTimes(2);

		// Bursts of refreshes collapse into one extra pull.
		panel.refresh();
		panel.refresh();
		panel.refresh();
		await new Promise((resolve) => setTimeout(resolve, 250));
		expect(provider.list).toHaveBeenCalledTimes(3);
	});

	test("runs create, integrate, and remove on the selected non-root group header", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha", branch: "feature" })],
			[agent({ taskId: "a1", worktreeId: "wt-a" })],
		);
		const create = vi.fn();
		const integrate = vi.fn();
		const remove = vi.fn();
		panel.onCreateWorktree = create;
		panel.onIntegrateWorktree = integrate;
		panel.onRemoveWorktree = remove;

		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines.findIndex((line) => line.includes("alpha"))));
		expect(panel.getSelectedWorktreeId()).toBe("wt-a");

		panel.handleInput(actionKey("app.orchestrator.worktree.create"));
		panel.handleInput(actionKey("app.orchestrator.worktree.integrate"));
		panel.handleInput(actionKey("app.orchestrator.worktree.remove"));

		expect(create).toHaveBeenCalledOnce();
		expect(integrate).toHaveBeenCalledWith("wt-a");
		expect(remove).toHaveBeenCalledWith("wt-a");
	});

	test("allows create on the root group header", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", worktreeId: "wt-a" })],
		);
		const create = vi.fn();
		panel.onCreateWorktree = create;

		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines.findIndex((line) => line.includes(t("orchestrator.worktree.root")))));
		expect(panel.getSelectedWorktreeId()).toBe("root");

		panel.handleInput(actionKey("app.orchestrator.worktree.create"));

		expect(create).toHaveBeenCalledOnce();
	});

	test("blocks integrate and remove on the root group header", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", worktreeId: "wt-a" })],
		);
		const integrate = vi.fn();
		const remove = vi.fn();
		const blocked = vi.fn();
		panel.onIntegrateWorktree = integrate;
		panel.onRemoveWorktree = remove;
		panel.onWorktreeBlocked = blocked;

		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines.findIndex((line) => line.includes(t("orchestrator.worktree.root")))));

		panel.handleInput(actionKey("app.orchestrator.worktree.integrate"));
		panel.handleInput(actionKey("app.orchestrator.worktree.remove"));

		expect(blocked).toHaveBeenCalledTimes(2);
		expect(blocked).toHaveBeenNthCalledWith(1, t("orchestrator.worktree.cannotRemoveRoot"));
		expect(blocked).toHaveBeenNthCalledWith(2, t("orchestrator.worktree.cannotRemoveRoot"));
		expect(integrate).not.toHaveBeenCalled();
		expect(remove).not.toHaveBeenCalled();
	});

	test("does not run worktree actions when an agent or the main row is selected", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha", branch: "feature" })],
			[agent({ taskId: "a1", task: "alpha work", worktreeId: "wt-a" })],
		);
		const create = vi.fn();
		const integrate = vi.fn();
		const remove = vi.fn();
		panel.onCreateWorktree = create;
		panel.onIntegrateWorktree = integrate;
		panel.onRemoveWorktree = remove;
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		const actions: readonly WorktreeActionBinding[] = [
			"app.orchestrator.worktree.create",
			"app.orchestrator.worktree.integrate",
			"app.orchestrator.worktree.remove",
		];

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha"))));
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("alpha work"))));
		expect(panel.getSelectedTaskId()).toBe("a1");
		for (const id of actions) panel.handleInput(actionKey(id));
		expect(create).not.toHaveBeenCalled();
		expect(integrate).not.toHaveBeenCalled();
		expect(remove).not.toHaveBeenCalled();

		panel.handleMouse(mouseEvent(0));
		expect(panel.getSelectedTaskId()).toBeUndefined();
		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		for (const id of actions) panel.handleInput(actionKey(id));
		expect(create).not.toHaveBeenCalled();
		expect(integrate).not.toHaveBeenCalled();
		expect(remove).not.toHaveBeenCalled();
	});

	test("shows contextual hints for the selected row and omits integrate and remove for root", () => {
		const hint = (selection: Parameters<typeof panelHint>[0], worktreeId?: string): string =>
			stripTerminalSequences(panelHint(selection, worktreeId));

		const nonRoot = hint("worktree", "wt-a");
		expect(nonRoot).toContain(t("orchestrator.worktree.hint.create"));
		expect(nonRoot).toContain(t("orchestrator.worktree.hint.integrate"));
		expect(nonRoot).toContain(t("orchestrator.worktree.hint.remove"));

		const root = hint("worktree", "root");
		expect(root).toContain(t("orchestrator.worktree.hint.create"));
		expect(root).not.toContain(t("orchestrator.worktree.hint.integrate"));
		expect(root).not.toContain(t("orchestrator.worktree.hint.remove"));

		const agentHint = hint("agent");
		expect(agentHint).not.toContain(t("orchestrator.worktree.hint.create"));
		expect(agentHint).toContain(t("orchestrator.panel.hint.cancel"));

		// The confirm key toggles expansion on a worktree row and opens every other row.
		expect(nonRoot).toContain(t("orchestrator.panel.hint.toggle"));
		expect(nonRoot).not.toContain(t("orchestrator.panel.hint.open"));
		expect(agentHint).toContain(t("orchestrator.panel.hint.open"));
		// Escape interrupts the orchestrator's turn from every row.
		for (const selection of ["main", "pending", "task", "worktree", "agent"] as const) {
			expect(hint(selection)).toContain(`escape ${t("orchestrator.panel.hint.cancelTurn")}`);
		}
	});

	test("resolves worktree action bindings from the keybinding singleton", async () => {
		const defaultCreateKey = new KeybindingsManager().getKeys("app.orchestrator.worktree.create")[0]!;
		setKeybindings(new KeybindingsManager({ "app.orchestrator.worktree.create": "n" }));
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha" })],
			[agent({ taskId: "a1", worktreeId: "wt-a" })],
		);
		const create = vi.fn();
		panel.onCreateWorktree = create;

		const lines = renderPanel(panel, 40, 20).map(stripTerminalSequences);
		panel.handleMouse(mouseEvent(lines.findIndex((line) => line.includes("alpha"))));

		panel.handleInput(defaultCreateKey);
		expect(create).not.toHaveBeenCalled();

		panel.handleInput(actionKey("app.orchestrator.worktree.create"));
		expect(create).toHaveBeenCalledOnce();
	});

	test("does not run worktree actions without a selected group header", async () => {
		const panel = await groupedPanel(
			[worktree({ id: "wt-a", name: "alpha", branch: "feature" })],
			[agent({ taskId: "a1", worktreeId: "wt-a" })],
		);
		const create = vi.fn();
		const integrate = vi.fn();
		const remove = vi.fn();
		const blocked = vi.fn();
		panel.onCreateWorktree = create;
		panel.onIntegrateWorktree = integrate;
		panel.onRemoveWorktree = remove;
		panel.onWorktreeBlocked = blocked;

		// Grouping starts with the main row selected, so no group header owns the cursor.
		expect(panel.getSelectedWorktreeId()).toBeUndefined();
		for (const id of [
			"app.orchestrator.worktree.create",
			"app.orchestrator.worktree.integrate",
			"app.orchestrator.worktree.remove",
		] as const) {
			panel.handleInput(actionKey(id));
		}

		expect(create).not.toHaveBeenCalled();
		expect(integrate).not.toHaveBeenCalled();
		expect(remove).not.toHaveBeenCalled();
		expect(blocked).not.toHaveBeenCalled();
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

	test("orders the pending row, the root worktree, then the task tree", () => {
		const rows = buildAgentRows(
			{
				agents: [agent({ taskId: "task-1" })],
				selectedIndex: 0,
				pendingCount: 2,
				expandedTaskIds: ["t-1"],
				tasks: [
					{
						taskId: "t-1",
						title: "保存按钮",
						worktrees: [{ worktreeId: "root", subtasks: [{ role: "scout", state: "succeeded" }] }],
					},
				],
			},
			undefined,
		);
		// An expanded task shows its agents directly; the root worktree stays a standalone group.
		expect(rows.map((row) => row.kind)).toEqual(["main", "pending", "worktreeGroup", "task", "taskDetail"]);
		const texts = rows.map((row) => row.text);
		expect(texts[1]).toContain(t("orchestrator.panel.pending", { count: 2 }));
		expect(rows[2]).toMatchObject({ worktreeId: "root" });
		expect(rows[2]?.taskId).toBeUndefined();
		expect(texts[3]).toContain("保存按钮");
		expect(texts[4]).toContain("scout succeeded");
	});

	test("keeps the root worktree with its unassigned agents visible next to the tasks", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({ taskId: "root-scout", role: "scout", task: "survey the repo" }),
					agent({ taskId: "worker-1", task: "task work" }),
					agent({ taskId: "lead-1", role: "lead", task: "lead work" }),
				],
				selectedIndex: 0,
				expandedWorktreeIds: ["root"],
				tasks: [
					{
						taskId: "t-1",
						leadAssignmentId: "lead-1",
						title: "保存按钮",
						worktrees: [
							{ worktreeId: "root", subtasks: [{ role: "worker", state: "running", assignmentId: "worker-1" }] },
						],
					},
				],
			},
			undefined,
		);
		const rootIndex = rows.findIndex((row) => row.kind === "worktreeGroup" && row.taskId === undefined);
		expect(rows[rootIndex]?.worktreeId).toBe("root");
		const rootAgents = rows
			.filter((row, index) => row.kind === "agent" && index > rootIndex)
			.map((row) => row.taskId);
		// The task owns its lead and its worker; only the root scout hangs off the root worktree.
		expect(rootAgents).toEqual(["root-scout"]);
	});

	test("counts task progress from todos only, lead included, and shows ✓0/0 without todos", () => {
		const rows = buildAgentRows(
			{
				agents: [
					agent({
						taskId: "lead-1",
						role: "lead",
						todos: [
							{ content: "freeze", status: "completed" },
							{ content: "deliver", status: "pending" },
						],
					}),
					agent({ taskId: "worker-1", todos: [{ content: "fix", status: "completed" }] }),
				],
				selectedIndex: 0,
				tasks: [
					{
						taskId: "t-1",
						leadAssignmentId: "lead-1",
						title: "with todos",
						worktrees: [
							{ worktreeId: "root", subtasks: [{ role: "worker", state: "running", assignmentId: "worker-1" }] },
						],
					},
					{
						taskId: "t-2",
						title: "without todos",
						worktrees: [{ worktreeId: "root", subtasks: [{ role: "scout", state: "succeeded" }] }],
					},
				],
			},
			undefined,
		);
		const tasks = rows.filter((row) => row.kind === "task").map((row) => row.text);
		expect(tasks[0]).toContain(t("orchestrator.panel.taskProgress", { done: 2, total: 3 }));
		expect(tasks[1]).toContain(t("orchestrator.panel.taskProgress", { done: 0, total: 0 }));
	});

	test("drops a task's worktree row once the snapshot no longer lists the worktree", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				expandedTaskIds: ["t-1"],
				worktreeGrouping: true,
				worktrees: [{ id: "root", name: "root" }],
				tasks: [
					{
						taskId: "t-1",
						title: "保存按钮",
						worktrees: [
							{
								worktreeId: "wt-removed",
								worktreeName: "gone",
								subtasks: [{ role: "scout", state: "succeeded" }],
							},
							{ worktreeId: "root", subtasks: [] },
						],
					},
				],
			},
			undefined,
		);
		const texts = rows.map((row) => row.text).join("\n");
		// The removed worktree stops rendering even though the task store still holds its id.
		expect(texts).not.toContain("gone");
		expect(texts).toContain(t("orchestrator.worktree.root"));
	});

	test("shows a task's worktree as an attribute of its row and never shows the id", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				expandedTaskIds: ["t-1"],
				tasks: [
					{
						taskId: "t-1",
						title: "保存按钮",
						worktrees: [
							{ worktreeId: "wt-1234abcd", worktreeName: "save-button", subtasks: [] },
							{ worktreeId: "wt-5678abcd", subtasks: [] },
						],
					},
				],
			},
			undefined,
		);
		// The worktree is an attribute of the task row, not a row of its own.
		expect(rows.some((row) => row.kind === "worktreeGroup" && row.taskId === "t-1")).toBe(false);
		const task = rows.find((row) => row.kind === "task");
		expect(task?.text).toContain("保存按钮 · save-button");
		// An unnamed worktree contributes no attribute, and no id ever leaks.
		expect(task?.text).not.toContain(t("orchestrator.worktree.unnamed"));
		expect(rows.map((row) => row.text).join("\n")).not.toMatch(/wt-[\da-f]{8}/);
	});

	test("renders worktrees no task claims below the task tree", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				worktreeGrouping: true,
				worktrees: [
					{ id: "root", name: "root" },
					{ id: "wt-standalone", name: "scratch" },
				],
				tasks: [
					{
						taskId: "t-1",
						title: "保存按钮",
						worktrees: [{ worktreeId: "wt-task", worktreeName: "分支任务", subtasks: [] }],
					},
				],
				expandedTaskIds: ["t-1"],
			},
			undefined,
		);
		const texts = rows.map((row) => row.text).join("\n");
		// A standalone worktree is selectable (and deletable) instead of invisible.
		expect(texts).toContain("scratch");
		// A claimed worktree missing from the snapshot still does not render.
		expect(texts).not.toContain("分支任务");
		expect(rows.findIndex((row) => row.text.includes("scratch"))).toBeGreaterThan(
			rows.findIndex((row) => row.kind === "task"),
		);
	});

	test("confirms a task row to open the lead and expand its subtask list in one go", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([
			agent({ taskId: "lead-1", role: "lead", task: "lead work" }),
			agent({ taskId: "worker-1", task: "worker work", todos: [{ content: "edit the form", status: "pending" }] }),
		]);
		panel.setTaskProvider(() => [
			{
				taskId: "t-1",
				leadAssignmentId: "lead-1",
				title: "保存按钮",
				worktrees: [
					{
						worktreeId: "wt-1234abcd",
						worktreeName: "save-button",
						subtasks: [{ role: "worker", state: "running", assignmentId: "worker-1" }],
					},
				],
			},
		]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		panel.refresh();
		const text = () => renderPanel(panel, 40, 20).map(stripTerminalSequences).join("\n");
		const right = "\x1b[C";
		const left = "\x1b[D";

		// main → pending → root worktree → task.
		for (let step = 0; step < 3; step += 1) panel.handleInput("\x1b[B");
		// The worktree is an attribute of the collapsed task row already.
		expect(text()).toContain("save-button");
		expect(text()).not.toContain("worker work");

		// Enter on the task row opens the lead transcript and expands the subtask list in one go —
		// the task row is the lead, and its children show without another key.
		panel.handleInput("\r");
		expect(open).toHaveBeenCalledWith("lead-1");
		expect(text()).toContain("worker work");
		expect(text()).toContain("edit the form");
		expect(text()).not.toContain("lead work");

		// Left collapses the subtask list again and right re-expands it; the lead view
		// stays a separate thing.
		panel.handleInput(left);
		expect(text()).not.toContain("worker work");
		panel.handleInput(right);
		expect(text()).toContain("worker work");
	});

	test("a click on the task row opens the lead, expands the subtask list, and hands the keyboard over", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "lead-1", role: "lead", task: "lead work" })]);
		panel.setTaskProvider(() => [
			{
				taskId: "t-1",
				leadAssignmentId: "lead-1",
				title: "保存按钮",
				worktrees: [{ worktreeId: "root", subtasks: [{ role: "scout", state: "succeeded" }] }],
			},
		]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		panel.refresh();
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		// A click on the task row opens the lead transcript, expands the subtask list, and hands
		// the keyboard over.
		const result = panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("保存按钮"))));
		expect(open).toHaveBeenCalledWith("lead-1");
		expect(result?.focus).toBeUndefined();
		expect(lines().join("\n")).toContain("scout succeeded");
	});

	test("a second click on the expanded task row collapses it without re-opening the lead", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "lead-1", role: "lead", task: "lead work" })]);
		panel.setTaskProvider(() => [
			{
				taskId: "t-1",
				leadAssignmentId: "lead-1",
				title: "保存按钮",
				worktrees: [{ worktreeId: "root", subtasks: [{ role: "scout", state: "succeeded" }] }],
			},
		]);
		const open = vi.fn();
		panel.onOpenAgent = open;
		panel.refresh();
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);

		// The first click selects, expands and opens; the second collapses and stays on the panel.
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("保存按钮"))));
		expect(open).toHaveBeenCalledTimes(1);
		expect(lines().join("\n")).toContain("scout succeeded");
		const second = panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("保存按钮"))));
		expect(open).toHaveBeenCalledTimes(1);
		expect(lines().join("\n")).not.toContain("scout succeeded");
		expect(second?.focus).toBe(true);

		// The collapsed row opens again on the next click.
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("保存按钮"))));
		expect(open).toHaveBeenCalledTimes(2);
		expect(lines().join("\n")).toContain("scout succeeded");
	});

	test("keeps the selected row across data refreshes until it disappears", () => {
		const panel = new OrchestratorPanelComponent();
		let tasks: OrchestratorPanelTask[] = [
			{
				taskId: "t-1",
				title: "保存按钮",
				worktrees: [
					{
						worktreeId: "wt-1234abcd",
						worktreeName: "save-button",
						subtasks: [{ role: "worker", state: "running", assignmentId: "worker-1" }],
					},
				],
			},
		];
		let agents = [agent({ taskId: "worker-1" })];
		panel.setDataProvider(() => agents);
		panel.setTaskProvider(() => tasks);
		panel.refresh();
		for (let step = 0; step < 3; step += 1) panel.handleInput("\x1b[B");
		panel.handleInput("\x1b[C");
		panel.handleInput("\x1b[B");
		expect(panel.getSelectedTaskId()).toBe("worker-1");

		// Agent and metric refreshes keep the cursor where it is.
		agents = [agent({ taskId: "worker-1", status: "completed", todos: [{ content: "done", status: "completed" }] })];
		panel.refresh();
		panel.setMetrics({ ttftMs: 10 });
		expect(panel.getSelectedTaskId()).toBe("worker-1");

		// The agent goes away: the cursor falls back to the task row that owns it.
		agents = [];
		panel.refresh();
		expect(panel.getSelectedTaskId()).toBeUndefined();
		expect(panel.getHint()).toContain(t("orchestrator.panel.hint.delete"));

		// The task goes away too: the cursor returns to the orchestrator row.
		tasks = [];
		panel.refresh();
		expect(stripTerminalSequences(renderPanel(panel, 40, 20)[0] ?? "").startsWith("›")).toBe(true);
	});

	test("shows token spend and attempts on the task row", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				tasks: [{ taskId: "t-1", title: "保存按钮", cost: { tokens: 1234, attempts: 3 }, worktrees: [] }],
			},
			undefined,
		);
		const task = rows.find((row) => row.kind === "task");
		expect(task?.text).toContain("1234tok");
		expect(task?.text).toContain("×3");
	});

	test("shows elapsed duration between tokens and attempts on the task row", () => {
		const rows = buildAgentRows(
			{
				agents: [],
				selectedIndex: 0,
				tasks: [
					{
						taskId: "t-1",
						title: "保存按钮",
						cost: { tokens: 1234, attempts: 2, durationMs: 15 * 60_000 },
						worktrees: [],
					},
				],
			},
			undefined,
		);
		const task = rows.find((row) => row.kind === "task");
		expect(task?.costSuffix).toBe(" · 1234tok · 15m · ×2");
		expect(task?.text.endsWith(task?.costSuffix ?? "")).toBe(true);
	});

	test("formats durations in minutes, hours and days", () => {
		expect(formatTaskDuration(5 * 60_000)).toBe("5m");
		expect(formatTaskDuration(2 * 3_600_000 + 5 * 60_000)).toBe("2h05m");
		expect(formatTaskDuration(25 * 3_600_000)).toBe("1d1h");
	});

	test("renders over-threshold cost red while under-threshold cost stays plain", () => {
		const buildPanel = (over: boolean) => {
			const panel = new OrchestratorPanelComponent();
			panel.setAgents([]);
			panel.setTaskProvider(() => [
				{
					taskId: "t-1",
					title: "保存按钮",
					cost: { tokens: 1234, attempts: 2, durationMs: 15 * 60_000, ...(over ? { over: true } : {}) },
					worktrees: [],
				},
			]);
			panel.refresh();
			return renderPanel(panel, 80, 20).join("\n");
		};
		const suffix = " · 1234tok · 15m · ×2";
		expect(buildPanel(true)).toContain(theme.fg("error", suffix));
		expect(buildPanel(false)).not.toContain(theme.fg("error", suffix));
	});

	test("deletes the selected task, worktree and sub agent with the delete key", () => {
		const panel = new OrchestratorPanelComponent();
		panel.setAgents([agent({ taskId: "assignment-1", task: "worker work" })]);
		panel.setTaskProvider(() => [
			{
				taskId: "t-1",
				title: "保存按钮",
				worktrees: [
					{
						worktreeId: "root",
						subtasks: [{ id: "s-1", role: "worker", state: "running", assignmentId: "assignment-1", attempt: 1 }],
					},
				],
			},
		]);
		const deleted = vi.fn();
		panel.onDeleteSelection = deleted;
		panel.refresh();
		const lines = () => renderPanel(panel, 40, 20).map(stripTerminalSequences);
		const deleteKey = "D"; // shift+d, as the terminal delivers it

		// A click on the glyph selects and expands the task without opening anything.
		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("保存按钮"))));
		panel.handleInput(deleteKey);
		expect(deleted).toHaveBeenLastCalledWith({ taskId: "t-1" });

		panel.handleMouse(mouseEvent(lines().findIndex((line) => line.includes("worker work"))));
		panel.handleInput(deleteKey);
		expect(deleted).toHaveBeenLastCalledWith({ assignmentId: "assignment-1" });
	});
});
