import {
	type Component,
	extractTextSelection,
	type Focusable,
	getKeybindings,
	ScrollView,
	TextSelectionController,
	type TextSelectionServices,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	truncateToWidth,
	VStack,
	visibleWidth,
	wrapTextWithAnsi,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import type { MainTaskStatus } from "../../../core/main-task.ts";
import type { Assignment } from "../../../core/task-scheduler.ts";
import { type TodoItem, todoMarker } from "../../../core/todo.ts";
import type { WorktreeSnapshot } from "../../../core/worktree-manager.ts";
import { type ThemeColor, theme } from "../theme/theme.ts";
import { keyHint, keyHints } from "./keybinding-hints.ts";

export interface OrchestratorPanelMetrics {
	ttftMs?: number;
	contextPercent?: number;
	tokensPerSecond?: number;
}

export interface OrchestratorPanelAgent {
	taskId: string;
	agentId?: string;
	worktreeId?: string;
	role: string;
	task: string;
	status: Assignment["status"];
	reviewOutcome?: Assignment["reviewOutcome"];
	todos: readonly TodoItem[];
}

export interface OrchestratorPanelWorktreeControls {
	list(): Promise<WorktreeSnapshot[]>;
	isInUse(id: string): boolean;
	create(input: { name: string; branch?: string; baseRef?: string; path?: string }): Promise<WorktreeSnapshot>;
	integrate(
		sourceId: string,
		targetId: string,
	): Promise<{
		state: "rebased" | "already_integrated" | "conflict";
		sourceId: string;
		targetId: string;
		message: string;
	}>;
	remove(id: string): Promise<void>;
}

type OrchestratorPanelView = "agents" | "worktrees";

export interface OrchestratorPanelInput {
	agents: readonly OrchestratorPanelAgent[];
	selectedIndex: number;
	/** Whether the main session row, not an agent, is the highlighted entry. */
	mainSelected?: boolean;
	/** Main-task state shown on the root row; absent before the first goal. */
	mainTaskStatus?: MainTaskStatus;
	maxTodosPerAgent?: number;
	/** Group the agent rows by worktree; enabled by the host when a worktree provider exists. */
	groupByWorktree?: boolean;
	/** Cached worktree snapshot list, used for group labels and empty groups. */
	worktrees?: readonly { readonly id: string; readonly name: string }[];
}

export interface OrchestratorPanelRow {
	kind:
		| "tabs"
		| "main"
		| "agent"
		| "agentGroup"
		| "todo"
		| "empty"
		| "worktree"
		| "worktreeMeta"
		| "worktreeDetail"
		| "assignment";
	text: string;
	/**
	 * Leading tree columns of `text`. Wrapped continuation lines repeat it, so the connectors stay
	 * continuous when a row needs more than one line.
	 */
	prefix: string;
	taskId?: string;
	worktreeId?: string;
	agentIndex?: number;
	worktreeIndex?: number;
	selected?: boolean;
	status?: Assignment["status"];
	tabTargets?: Array<{ start: number; end: number; view: OrchestratorPanelView }>;
}

const MAX_TASK_LENGTH = 48;
const MAX_TODO_LENGTH = 56;
const DEFAULT_MAX_TODOS = 4;
const MAX_WORKTREE_NAME_LENGTH = 20;
const MAX_BRANCH_LENGTH = 24;
const MAX_ASSIGNMENT_TASK_LENGTH = 32;
/** Tree connectors, so the root row reads as the parent of the agents below it. */
const BRANCH = "├";
const LAST_BRANCH = "└";
const TRUNK = "│";
/** The branch connector sits in the second column, one column right of the cursor column. */
const CURSOR_COLUMN = " ";
/**
 * Todo rows sit one level below the agent row's status marker. The leading space keeps the trunk in
 * the same column as the agent's branch connector, so the tree stays connected.
 */
const TODO_INDENT = "  ";

function cleanText(value: string): string {
	return value
		.replace(/[\x00-\x1f\x7f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();
}

function truncateText(value: string, maxLength: number): string {
	return value.length > maxLength ? `${value.slice(0, maxLength - 1)}…` : value;
}

/** One-cell marker per state, so the state stays readable even in a narrow sidebar. */
export function statusMarker(status: Assignment["status"]): string {
	switch (status) {
		case "created":
			return "○";
		case "queued":
			return "⏸";
		case "running":
			return "▶";
		case "reported":
			return "✓";
		case "completed":
			return "✓";
		case "failed":
			return "✕";
		case "cancelled":
			return "⊘";
		case "interrupted":
			return "⋯";
		case "blocked":
			return "!";
	}
}

export function statusColor(status: Assignment["status"]): ThemeColor {
	switch (status) {
		case "created":
		case "queued":
			return "dim";
		case "running":
			return "accent";
		case "reported":
			return "success";
		case "completed":
			return "success";
		case "failed":
			return "error";
		case "cancelled":
			return "muted";
		case "interrupted":
			return "warning";
		case "blocked":
			return "warning";
	}
}

export function formatAssignmentStatus(status: Assignment["status"]): string {
	switch (status) {
		case "created":
			return t("orchestrator.created");
		case "queued":
			return t("orchestrator.queued");
		case "running":
			return t("orchestrator.running");
		case "reported":
			return t("orchestrator.completed");
		case "completed":
			return t("orchestrator.completed");
		case "failed":
			return t("orchestrator.failed");
		case "cancelled":
			return t("orchestrator.cancelled");
		case "interrupted":
			return t("orchestrator.interrupted");
		case "blocked":
			return t("orchestrator.blocked");
	}
}

/**
 * Status tiers for agent ordering: active work first, then waiting agents, then finished ones.
 * The switch is exhaustive on the union, so a new status fails typecheck rather than falling into a tier.
 */
export function agentStatusTier(status: Assignment["status"]): 0 | 1 | 2 {
	switch (status) {
		case "running":
		case "queued":
			return 0;
		case "created":
		case "blocked":
			return 1;
		case "completed":
		case "failed":
		case "cancelled":
		case "interrupted":
		case "reported":
			return 2;
	}
}

/** Stable tier sort: agents in the same tier keep their input order, and the input stays untouched. */
export function orderAgentsByStatus(agents: readonly OrchestratorPanelAgent[]): OrchestratorPanelAgent[] {
	return [...agents].sort((a, b) => agentStatusTier(a.status) - agentStatusTier(b.status));
}

/** Main-task states that own the conversation; `off` has no row label. */
export function formatMainTaskStatus(status: MainTaskStatus): string | undefined {
	switch (status) {
		case "off":
			return undefined;
		case "pending_approval":
			return t("orchestrator.mainTask.status.pendingApproval");
		case "running":
			return t("orchestrator.mainTask.status.running");
		case "awaiting_acceptance":
			return t("orchestrator.mainTask.status.awaitingAcceptance");
		case "accepted":
			return t("orchestrator.mainTask.status.accepted");
		case "rejected":
			return t("orchestrator.mainTask.status.rejected");
	}
}

/** Panel footer hints. Key names come from the keybinding table, never from literals. */
function panelHint(): string {
	const separator = theme.fg("dim", " · ");
	return [
		keyHints(["tui.select.up", "tui.select.down"], t("orchestrator.panel.hint.select")),
		keyHint("tui.select.confirm", t("orchestrator.panel.hint.open")),
		keyHint("app.orchestrator.cancelAgent", t("orchestrator.panel.hint.cancel")),
		keyHint("app.interrupt", t("orchestrator.panel.hint.cancelTurn")),
	].join(separator);
}

interface AgentGroup {
	worktreeId: string;
	agents: OrchestratorPanelAgent[];
}

/** One group per referenced worktree, ordered root-first, then active groups, then the rest. */
function buildAgentGroups(
	ordered: readonly OrchestratorPanelAgent[],
	worktrees: readonly { readonly id: string; readonly name: string }[],
): AgentGroup[] {
	const groups = new Map<string, OrchestratorPanelAgent[]>();
	for (const agent of ordered) {
		const worktreeId = agent.worktreeId ?? "root";
		const group = groups.get(worktreeId);
		if (group) group.push(agent);
		else groups.set(worktreeId, [agent]);
	}
	const hasActiveAgent = (agents: readonly OrchestratorPanelAgent[]): boolean =>
		agents.some((agent) => agentStatusTier(agent.status) === 0);
	const rank = (group: AgentGroup): number => (group.worktreeId === "root" ? 0 : hasActiveAgent(group.agents) ? 1 : 2);
	// Unreferenced worktrees join the same ranking pass, so an empty root still sorts first.
	for (const worktree of worktrees) {
		if (!groups.has(worktree.id)) groups.set(worktree.id, []);
	}
	const grouped = [...groups].map(([worktreeId, agents]) => ({ worktreeId, agents }));
	// The sort is stable, so groups of the same rank keep their first-appearance order.
	grouped.sort((left, right) => rank(left) - rank(right));
	return grouped;
}

/** Group label: the translated root label, else the cached worktree name, else the raw id. */
function agentGroupLabel(
	worktreeId: string,
	worktrees: readonly { readonly id: string; readonly name: string }[],
): string {
	if (worktreeId === "root") return t("orchestrator.worktree.root");
	return worktrees.find((worktree) => worktree.id === worktreeId)?.name ?? worktreeId;
}

/** Build the panel tree without touching session state, so rendering and tests share one path. */
export function buildAgentRows(input: OrchestratorPanelInput, selectedTaskId?: string): OrchestratorPanelRow[] {
	// The first row always returns to the main conversation, so the panel is never a dead end while
	// a child transcript is open. Its trailing status describes the main task, when there is one.
	const mainStatus = input.mainTaskStatus ? formatMainTaskStatus(input.mainTaskStatus) : undefined;
	const rows: OrchestratorPanelRow[] = [
		{
			kind: "main",
			selected: input.mainSelected === true,
			prefix: "  ",
			text: `${input.mainSelected === true ? "›" : " "} ${t("orchestrator.panel.root")}${mainStatus ? ` · ${mainStatus}` : ""}`,
		},
	];
	if (input.agents.length === 0) {
		rows.push({ kind: "empty", prefix: "  ", text: ` ${LAST_BRANCH} ${t("orchestrator.panel.empty")}` });
		rows.push({ kind: "empty", prefix: "  ", text: `  ${panelHint()}` });
		return rows;
	}

	const maxTodos = input.maxTodosPerAgent ?? DEFAULT_MAX_TODOS;
	const selectedIndex = Math.max(0, Math.min(input.agents.length - 1, input.selectedIndex));
	// The selection names an input agent, while the rows are emitted in status-tier order.
	const selectedAgent = input.mainSelected === true ? undefined : input.agents[selectedIndex];
	const ordered = orderAgentsByStatus(input.agents);
	const worktrees = input.worktrees ?? [];
	const emitAgent = (agent: OrchestratorPanelAgent, index: number, last: boolean): void => {
		// Only one row carries the cursor, so a selected main row leaves the agents unmarked.
		const selected = selectedAgent !== undefined && agent === selectedAgent;
		const cursor = selected ? "›" : CURSOR_COLUMN;
		// The state stays a single colored character: the word would eat the width the task needs.
		const agentPrefix = `${CURSOR_COLUMN}${last ? " " : TRUNK} `;
		// The selected agent's row carries its full task; the renderer wraps it to the panel width.
		const task = cleanText(agent.task);
		const taskText = agent.taskId === selectedTaskId ? task : truncateText(task, MAX_TASK_LENGTH);
		rows.push({
			kind: "agent",
			taskId: agent.taskId,
			agentIndex: index,
			selected,
			status: agent.status,
			prefix: agentPrefix,
			text: `${cursor}${last ? LAST_BRANCH : BRANCH} ${statusMarker(agent.status)} ${agent.role}${agent.reviewOutcome ? ` · ${t(`orchestrator.review.${agent.reviewOutcome}`)}` : ""} · ${taskText}`,
		});
		// Todos hang off their agent's branch, so they stay aligned under the agent row. The trunk is
		// only drawn while the agent has a following sibling; a closing branch aligns with spaces.
		const childPrefix = `${CURSOR_COLUMN}${last ? " " : TRUNK}${TODO_INDENT}`;
		const visibleTodos = agent.todos.slice(0, maxTodos);
		for (const todo of visibleTodos) {
			rows.push({
				kind: "todo",
				taskId: agent.taskId,
				agentIndex: index,
				prefix: childPrefix,
				text: `${childPrefix}${todoMarker(todo.status)} ${truncateText(cleanText(todo.content), MAX_TODO_LENGTH)}`,
			});
		}
		if (agent.todos.length > visibleTodos.length) {
			rows.push({
				kind: "todo",
				taskId: agent.taskId,
				agentIndex: index,
				prefix: childPrefix,
				text: `${childPrefix}${t("orchestrator.panel.moreTodos", { count: agent.todos.length - visibleTodos.length })}`,
			});
		}
	};
	if (input.groupByWorktree === true) {
		for (const group of buildAgentGroups(ordered, worktrees)) {
			rows.push({
				kind: "agentGroup",
				worktreeId: group.worktreeId,
				prefix: "  ",
				text: `  ${agentGroupLabel(group.worktreeId, worktrees)}`,
			});
			// Each group closes its own tree, so the last agent of every group ends the branch.
			for (const [index, agent] of group.agents.entries()) {
				emitAgent(agent, index, index === group.agents.length - 1);
			}
		}
	} else {
		for (const [index, agent] of ordered.entries()) emitAgent(agent, index, index === ordered.length - 1);
	}
	rows.push({ kind: "empty", prefix: "  ", text: `  ${panelHint()}` });
	return rows;
}

interface OrchestratorPanelWorktreeInput {
	worktrees: readonly WorktreeSnapshot[];
	agents: readonly OrchestratorPanelAgent[];
	selectedIndex: number;
	isInUse: (worktreeId: string) => boolean | undefined;
}

function formatShortHead(head: string): string {
	return head.length > 12 ? head.slice(0, 12) : head;
}

function worktreeDisplayName(worktree: WorktreeSnapshot): string {
	return worktree.primary ? t("orchestrator.worktree.root") : worktree.name;
}

function worktreeAssignments(worktreeId: string, agents: readonly OrchestratorPanelAgent[]): OrchestratorPanelAgent[] {
	return agents.filter((agent) => (agent.worktreeId ?? "root") === worktreeId);
}

function worktreeActionBlockReason(
	worktree: WorktreeSnapshot,
	isInUse: (worktreeId: string) => boolean | undefined,
	action: "integrate" | "remove",
): string | undefined {
	if (action === "remove" && worktree.primary) return t("orchestrator.worktree.cannotRemoveRoot");
	const inUse = isInUse(worktree.id);
	if (inUse === undefined) return t("orchestrator.worktree.cannotVerifyUsage");
	if (inUse) return t("orchestrator.worktree.inUse");
	if (worktree.dirty) return t("orchestrator.worktree.dirty", { count: worktree.changedFiles });
	if (action === "integrate" && !worktree.branch) return t("orchestrator.worktree.detached");
	return undefined;
}

/** Build a root-first worktree list and details for the selected checkout. */
export function buildWorktreeRows(input: OrchestratorPanelWorktreeInput): OrchestratorPanelRow[] {
	if (input.worktrees.length === 0) {
		return [
			{ kind: "empty", prefix: "  ", text: ` ${LAST_BRANCH} ${t("orchestrator.worktree.empty")}` },
			{
				kind: "empty",
				prefix: "  ",
				text: `  ${keyHint("app.orchestrator.worktree.create", t("orchestrator.worktree.hint.create"))}`,
			},
		];
	}
	const worktrees = [...input.worktrees].sort((left, right) => Number(right.primary) - Number(left.primary));
	const selectedIndex = Math.max(0, Math.min(worktrees.length - 1, input.selectedIndex));
	const rows: OrchestratorPanelRow[] = [];
	for (const [index, worktree] of worktrees.entries()) {
		const assignments = worktreeAssignments(worktree.id, input.agents);
		const dirtyLabel = worktree.dirty
			? t("orchestrator.worktree.changed", { count: worktree.changedFiles })
			: t("orchestrator.worktree.clean");
		rows.push({
			kind: "worktree",
			worktreeId: worktree.id,
			worktreeIndex: index,
			selected: index === selectedIndex,
			prefix: "  ",
			text: `${index === selectedIndex ? "›" : " "} ${truncateText(cleanText(worktreeDisplayName(worktree)), MAX_WORKTREE_NAME_LENGTH)} · ${truncateText(cleanText(worktree.branch ?? t("orchestrator.worktree.detachedBranch")), MAX_BRANCH_LENGTH)}`,
		});
		rows.push({
			kind: "worktreeMeta",
			worktreeId: worktree.id,
			worktreeIndex: index,
			prefix: "   ",
			text: `   ${dirtyLabel} · ${t("orchestrator.worktree.assignmentCount", { count: assignments.length })}`,
		});
	}

	const selected = worktrees[selectedIndex];
	if (!selected) return rows;
	const assignments = worktreeAssignments(selected.id, input.agents);
	rows.push({ kind: "worktreeDetail", prefix: "  ", text: "  ─────────────────────────" });
	rows.push({
		kind: "worktreeDetail",
		worktreeId: selected.id,
		prefix: "  ",
		text: `  ${t("orchestrator.worktree.detail", { name: cleanText(worktreeDisplayName(selected)) })}`,
	});
	rows.push({
		kind: "worktreeDetail",
		worktreeId: selected.id,
		prefix: "  ",
		text: `  ${t("orchestrator.worktree.head", { head: formatShortHead(selected.head) })}`,
	});
	rows.push({
		kind: "worktreeDetail",
		worktreeId: selected.id,
		prefix: "  ",
		text: `  ${t("orchestrator.worktree.path", { path: cleanText(selected.path) })}`,
	});
	rows.push({
		kind: "worktreeDetail",
		worktreeId: selected.id,
		prefix: "  ",
		text: `  ${t("orchestrator.worktree.assignments", { count: assignments.length })}`,
	});
	if (assignments.length === 0) {
		rows.push({
			kind: "empty",
			worktreeId: selected.id,
			prefix: "   ",
			text: `   ${t("orchestrator.worktree.noAssignments")}`,
		});
	} else {
		for (const assignment of assignments) {
			const task = truncateText(cleanText(assignment.task), MAX_ASSIGNMENT_TASK_LENGTH);
			rows.push({
				kind: "assignment",
				taskId: assignment.taskId,
				worktreeId: selected.id,
				status: assignment.status,
				prefix: "   ",
				text: `   ${assignment.role} ${statusMarker(assignment.status)} ${formatAssignmentStatus(assignment.status)} · ${task}`,
			});
			if (assignment.agentId) {
				rows.push({
					kind: "worktreeDetail",
					taskId: assignment.taskId,
					worktreeId: selected.id,
					prefix: "    ",
					text: `    ${t("orchestrator.worktree.agent", { id: assignment.agentId.slice(0, 8) })}`,
				});
			}
		}
	}

	const integrateReason = worktreeActionBlockReason(selected, input.isInUse, "integrate");
	const removeReason = worktreeActionBlockReason(selected, input.isInUse, "remove");
	rows.push({ kind: "worktreeDetail", prefix: "  ", text: "  ─────────────────────────" });
	rows.push({
		kind: "worktreeDetail",
		prefix: "  ",
		text: `  ${keyHint("app.orchestrator.worktree.create", t("orchestrator.worktree.hint.create"))}`,
	});
	rows.push({
		kind: "worktreeDetail",
		prefix: "  ",
		text: `  ${integrateReason ?? keyHint("app.orchestrator.worktree.integrate", t("orchestrator.worktree.hint.integrate"))}`,
	});
	rows.push({
		kind: "worktreeDetail",
		prefix: "  ",
		text: `  ${removeReason ?? keyHint("app.orchestrator.worktree.remove", t("orchestrator.worktree.hint.remove"))}`,
	});
	return rows;
}

/**
 * Wrap one row to the panel width while repeating its tree prefix, so a wrapped row keeps drawing
 * the same connector column instead of truncating the task text with an ellipsis. The prefix holds
 * the columns of every continuation line; it differs from the row's own leading cells only where the
 * cursor and the branch connector sit, and both are one cell wide.
 */
export function wrapRowText(row: OrchestratorPanelRow, width: number): string[] {
	const lineWidth = Math.max(1, Math.floor(width));
	const prefix = row.prefix;
	const prefixWidth = visibleWidth(prefix);
	const available = lineWidth - prefixWidth;
	// A panel narrower than the tree prefix cannot show the tree at all, so it only shows text.
	if (available < 1) return [truncateToWidth(row.text, lineWidth, "")];
	// Hint rows already carry ANSI styled key names.
	const wrapped = wrapTextWithAnsi(row.text.slice(prefix.length), available);
	// The first line keeps the row's own leading cells (cursor, branch connector); every continuation
	// line only repeats the connector column.
	const firstPrefix = row.text.slice(0, prefix.length);
	return wrapped.map((line, index) => `${index === 0 ? firstPrefix : prefix}${line}`);
}

/**
 * Next agent row in `direction`, skipping other non-agent rows. Returns -1 when no agent row lies in
 * that direction, so callers can apply their own boundary behavior.
 */
export function nextSelectableRowIndex(
	rows: readonly OrchestratorPanelRow[],
	fromIndex: number,
	direction: 1 | -1,
): number {
	for (let index = fromIndex + direction; index >= 0 && index < rows.length; index += direction) {
		const row = rows[index];
		if (row?.kind === "agent") return index;
	}
	return -1;
}

/** Map a viewport click row to the content row, using the same list the keyboard and renderer use. */
export function rowIndexAt(rows: readonly OrchestratorPanelRow[], y: number, scrollTop = 0): number | undefined {
	const index = Math.floor(y) + Math.max(0, Math.trunc(scrollTop));
	return index >= 0 && index < rows.length ? index : undefined;
}

/** Metric values stay explicit: missing, non-positive, and unbounded values read as an em dash. */
function positiveMetric(value: number | undefined): number | undefined {
	return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : undefined;
}

/** Time to first token in milliseconds, or in seconds once it passes one second. */
export function formatTtft(value: number | undefined): string {
	const safe = positiveMetric(value);
	if (safe === undefined) return "—";
	const ms = Math.round(safe);
	return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(1)}s`;
}

export function formatTokensPerSecond(value: number | undefined): string {
	const safe = positiveMetric(value);
	return safe === undefined ? "—" : safe.toFixed(1);
}

export function formatContextPercent(value: number | undefined): string {
	const safe = positiveMetric(value);
	return safe === undefined ? "—" : `${Math.round(safe)}%`;
}

/** Fixed three-cell footer: TTFT, context usage, and output speed. Missing values stay explicit. */
export function buildMetricsCells(metrics: OrchestratorPanelMetrics | undefined): [string, string, string] {
	return [
		`${t("orchestrator.panel.ttft")} ${formatTtft(metrics?.ttftMs)}`,
		`${t("orchestrator.panel.context")} ${formatContextPercent(metrics?.contextPercent)}`,
		`${t("orchestrator.panel.tps")} ${formatTokensPerSecond(metrics?.tokensPerSecond)}`,
	];
}

/**
 * The sidebar is 40 columns wide, so the footer drops the context cell before it cuts a value in
 * half: a truncated reading such as `TTFT 150…` is worse than a missing one.
 */
function renderMetricsLine(metrics: OrchestratorPanelMetrics | undefined, width: number): string {
	const lineWidth = Math.max(1, Math.floor(width));
	const cells = buildMetricsCells(metrics);
	const full = cells.join(" ");
	if (visibleWidth(full) <= lineWidth) return full;
	const timings = `${cells[0]} ${cells[2]}`;
	if (visibleWidth(timings) <= lineWidth) return timings;
	const values = `${formatTtft(metrics?.ttftMs)} ${formatContextPercent(metrics?.contextPercent)} ${formatTokensPerSecond(metrics?.tokensPerSecond)}`;
	return visibleWidth(values) <= lineWidth ? values : truncateToWidth(values, lineWidth, "…");
}

class OrchestratorRowsComponent implements Component {
	private readonly build: (width: number) => string[];

	constructor(build: (width: number) => string[]) {
		this.build = build;
	}

	invalidate(): void {
		// Rows are rebuilt from the panel state on every render.
	}

	render(width: number): string[] {
		return this.build(width);
	}
}

class OrchestratorMetricsComponent implements Component {
	private readonly build: (width: number) => string;

	constructor(build: (width: number) => string) {
		this.build = build;
	}

	invalidate(): void {
		// Metrics are rebuilt from the session state on every render.
	}

	render(width: number): string[] {
		const line = this.build(width);
		return line ? [line] : [];
	}
}

/**
 * Tree panel pinned to the right: the agents, each agent's todo list, and the current session's
 * request metrics. Data is pushed in by the host, never scanned during rendering.
 */
export class OrchestratorPanelComponent extends VStack implements Focusable {
	focusable = true;
	focusOrder = 1;
	private agents: OrchestratorPanelAgent[] = [];
	/** In-memory only: the task id that owns the cursor and the one expanded description. */
	private selectedTaskId: string | undefined;
	private view: OrchestratorPanelView = "agents";
	private worktrees: WorktreeSnapshot[] = [];
	private selectedWorktreeIndex = 0;
	/** True while the main session row, not an agent row, is the highlighted entry. */
	private mainSelected = false;
	private _focused = false;
	private metrics: OrchestratorPanelMetrics | undefined;
	private mainTaskStatus: MainTaskStatus | undefined;
	private dataProvider?: () => OrchestratorPanelAgent[];
	private worktreeProvider?: () => Promise<WorktreeSnapshot[]>;
	private worktreeInUseProvider?: (id: string) => boolean;
	private metricsProvider?: () => OrchestratorPanelMetrics | undefined;
	private mainTaskProvider?: () => MainTaskStatus | undefined;
	private worktreeRefreshTimer: ReturnType<typeof setTimeout> | undefined;
	private worktreeRefreshGeneration = 0;
	private worktreesLoading = false;
	private readonly rowsView: ScrollView;
	private readonly metricsView: OrchestratorMetricsComponent;
	private pressedRow: OrchestratorPanelRow | undefined;
	/** Width of the last rows render, used to map a click line back to its (possibly wrapped) row. */
	private renderedWidth = 0;
	private sourceRows: string[] = [];
	private sourceMetrics = "";
	private clipboardServicesConfigured = false;
	readonly textSelection: TextSelectionController;

	onUpdate?: () => void;
	onOpenAgent?: (taskId: string) => void;
	onCancelAgent?: (taskId: string) => void;
	/** Leave the read-only child view and show the main conversation again. */
	onOpenMain?: () => void;
	onClose?: () => void;
	/** Cancel the running turn, if there is one, without leaving the panel. */
	onCancelTurn?: () => void;
	onCopy?: () => void;
	onWorktreeError?: (message: string) => void;
	onWorktreeBlocked?: (message: string) => void;
	onCreateWorktree?: () => void;
	onIntegrateWorktree?: (sourceId: string) => void;
	onRemoveWorktree?: (worktreeId: string) => void;

	constructor() {
		super();
		// The panel selects across the tree and its fixed metrics footer, so the rows scroller beside
		// the footer must not own the gesture itself.
		this.rowsView = new ScrollView(new OrchestratorRowsComponent((width) => this.renderRows(width)), {
			overscroll: "contain",
			selectable: false,
		});
		this.textSelection = new TextSelectionController({
			pointAt: ({ x, y }) => ({
				row:
					y >= this.rowsView.viewportHeight
						? this.sourceRows.length
						: Math.max(
								0,
								Math.min(Math.max(0, this.sourceRows.length - 1), this.rowsView.scrollTop + Math.max(0, y)),
							),
				col: Math.max(0, Math.min(Math.max(0, this.renderedWidth - 1), x)),
			}),
			lineAt: (row) => (row === this.sourceRows.length ? this.sourceMetrics : (this.sourceRows[row] ?? "")),
			extract: (range) => {
				if (range.end.row !== this.sourceRows.length || range.start.row === range.end.row) {
					return extractTextSelection(range, [...this.sourceRows, this.sourceMetrics]);
				}
				// The footer is fixed below the visible slice, not below hidden rows farther down.
				const end = Math.min(this.sourceRows.length, this.rowsView.scrollTop + this.rowsView.viewportHeight);
				const lines = [...this.sourceRows.slice(range.start.row, end), this.sourceMetrics];
				return extractTextSelection(
					{ start: { ...range.start, row: 0 }, end: { ...range.end, row: lines.length - 1 } },
					lines,
				);
			},
			requestRender: () => this.onUpdate?.(),
			autoScrollDirection: ({ y }) =>
				y >= this.rowsView.viewportHeight ? 0 : y <= 0 ? -1 : y >= this.rowsView.viewportHeight - 1 ? 1 : 0,
			scrollBy: (direction) => this.rowsView.scrollBy(direction) !== direction,
		});
		this.metricsView = new OrchestratorMetricsComponent((width) => {
			if (this.view === "worktrees") {
				this.sourceMetrics = "";
				return "";
			}
			this.sourceMetrics = theme.fg("muted", renderMetricsLine(this.currentMetrics(), width));
			return this.textSelection.range
				? (this.textSelection.highlightLines([this.sourceMetrics], this.sourceRows.length)[0] ?? "")
				: this.sourceMetrics;
		});
		this.addChild(this.rowsView, { basis: 0, grow: 1, shrink: 1, minSize: 1 });
		this.addChild(this.metricsView, { basis: "auto", shrink: 0 });
	}

	/** Configure the clipboard path the panel copies its selection through. */
	setTextSelectionServices(services: TextSelectionServices): void {
		this.clipboardServicesConfigured = true;
		this.textSelection.useFallbackServices(services);
	}

	/** Adopt the renderer's clipboard services unless the host injected its own. */
	adoptTextSelectionServices(services: TextSelectionServices): void {
		if (this.clipboardServicesConfigured) return;
		this.setTextSelectionServices(services);
	}

	getSelectedText(): string | undefined {
		return this.textSelection.selectedText;
	}

	copySelectedText(): Promise<boolean | string> {
		return this.textSelection.copySelection();
	}

	clearTextSelection(): void {
		this.textSelection.clear();
	}

	cancelMouseGesture(): void {
		this.pressedRow = undefined;
		this.textSelection.cancelGesture();
	}

	get focused(): boolean {
		return this._focused;
	}

	set focused(value: boolean) {
		this._focused = value;
	}

	setDataProvider(provider: (() => OrchestratorPanelAgent[]) | undefined): void {
		this.dataProvider = provider;
	}

	/** Worktree snapshots and usage checks are owned by the orchestrator, not the renderer. */
	setWorktreeProvider(
		provider: (() => Promise<WorktreeSnapshot[]>) | undefined,
		isInUse: ((id: string) => boolean) | undefined,
	): void {
		this.worktreeProvider = provider;
		this.worktreeInUseProvider = isInUse;
		this.worktreeRefreshGeneration++;
		if (this.worktreeRefreshTimer) clearTimeout(this.worktreeRefreshTimer);
		this.worktreeRefreshTimer = undefined;
		if (!provider) {
			if (this.view === "worktrees") this.setView("agents");
			this.worktrees = [];
			this.worktreeError = undefined;
			this.worktreesLoading = false;
		} else if (this.view === "worktrees" || this.view === "agents") {
			this.refreshWorktrees(true);
		}
	}

	/**
	 * The host owns which session the footer describes (root, or the open read-only child view), so
	 * the panel only pulls from this provider on refresh and never inspects sessions itself.
	 */
	setMetricsProvider(provider: (() => OrchestratorPanelMetrics | undefined) | undefined): void {
		this.metricsProvider = provider;
	}

	/** The host owns the main-task lifecycle, so the row only pulls its state on refresh. */
	setMainTaskProvider(provider: (() => MainTaskStatus | undefined) | undefined): void {
		this.mainTaskProvider = provider;
	}

	setAgents(agents: readonly OrchestratorPanelAgent[]): void {
		this.applyAgents(agents);
		this.invalidate();
		this.onUpdate?.();
	}

	setMetrics(metrics: OrchestratorPanelMetrics | undefined): void {
		if (JSON.stringify(this.metrics) !== JSON.stringify(metrics)) this.textSelection.clear();
		this.metrics = metrics;
		this.invalidate();
		this.onUpdate?.();
	}

	refresh(): void {
		if (this.dataProvider) this.applyAgents(this.dataProvider());
		if (this.metricsProvider) {
			const metrics = this.metricsProvider();
			if (JSON.stringify(this.metrics) !== JSON.stringify(metrics)) this.textSelection.clear();
			this.metrics = metrics;
		}
		if (this.mainTaskProvider) {
			const status = this.mainTaskProvider();
			if (this.mainTaskStatus !== status) this.textSelection.clear();
			this.mainTaskStatus = status;
		}
		if (this.view === "worktrees") this.refreshWorktrees();
		this.invalidate();
		this.onUpdate?.();
	}

	/** Refresh worktree status after a completed create, integration, or removal action. */
	refreshWorktreesNow(): void {
		this.refreshWorktrees(true);
	}

	private applyAgents(agents: readonly OrchestratorPanelAgent[]): void {
		if (JSON.stringify(this.agents) !== JSON.stringify(agents)) this.textSelection.clear();
		const previousTaskId = this.selectedTaskId;
		const previousIndex = this.selectedAgentIndex();
		this.agents = agents.map((agent) => ({ ...agent, todos: [...agent.todos] }));
		const preservedIndex = previousTaskId ? this.agents.findIndex((agent) => agent.taskId === previousTaskId) : -1;
		// A vanished selection falls back to the same slot, matching the old index clamp.
		const fallbackIndex = Math.min(Math.max(0, previousIndex), Math.max(0, this.agents.length - 1));
		this.selectedTaskId = this.agents[preservedIndex >= 0 ? preservedIndex : fallbackIndex]?.taskId;
		// With no agents the main row is the only entry, so it carries the cursor.
		if (this.agents.length === 0) this.mainSelected = true;
	}

	/** Index of the selected agent in the current list, or -1 when it is gone. */
	private selectedAgentIndex(): number {
		return this.selectedTaskId ? this.agents.findIndex((agent) => agent.taskId === this.selectedTaskId) : -1;
	}

	/** Row index of the selected agent in an already-built row list, or -1 when there is none. */
	private selectedRowIndex(rows: readonly OrchestratorPanelRow[]): number {
		if (this.selectedTaskId === undefined) return -1;
		return rows.findIndex((row) => row.kind === "agent" && row.taskId === this.selectedTaskId);
	}

	/** Rows for the current selection, shared by navigation, hit testing, and rendering. */
	private selectionRows(): OrchestratorPanelRow[] {
		return buildAgentRows(
			{
				agents: this.agents,
				selectedIndex: Math.max(0, this.selectedAgentIndex()),
				mainSelected: this.mainSelected,
				mainTaskStatus: this.mainTaskStatus,
				// Grouping is enabled by the host wiring a provider, not by how many worktrees exist yet.
				groupByWorktree: this.worktreeProvider !== undefined,
				worktrees: this.worktrees.map((worktree) => ({ id: worktree.id, name: worktree.name })),
			},
			this.getSelectedTaskId(),
		);
	}

	private applyWorktrees(worktrees: readonly WorktreeSnapshot[]): void {
		const previousId = this.worktrees[this.selectedWorktreeIndex]?.id;
		if (JSON.stringify(this.worktrees) !== JSON.stringify(worktrees)) this.textSelection.clear();
		this.worktrees = [...worktrees].sort((left, right) => Number(right.primary) - Number(left.primary));
		const preservedIndex = previousId ? this.worktrees.findIndex((worktree) => worktree.id === previousId) : -1;
		this.selectedWorktreeIndex =
			preservedIndex >= 0
				? preservedIndex
				: Math.min(this.selectedWorktreeIndex, Math.max(0, this.worktrees.length - 1));
	}

	private refreshWorktrees(immediate = false): void {
		if (!this.worktreeProvider || (this.view !== "worktrees" && this.view !== "agents")) return;
		if (this.worktreeRefreshTimer) clearTimeout(this.worktreeRefreshTimer);
		const generation = ++this.worktreeRefreshGeneration;
		this.worktreesLoading = true;
		this.invalidate();
		this.onUpdate?.();
		this.worktreeRefreshTimer = setTimeout(
			() => {
				this.worktreeRefreshTimer = undefined;
				void this.worktreeProvider?.()
					.then((worktrees) => {
						if (
							generation !== this.worktreeRefreshGeneration ||
							(this.view !== "worktrees" && this.view !== "agents")
						)
							return;
						this.worktreeError = undefined;
						this.worktreesLoading = false;
						this.applyWorktrees(worktrees);
						this.invalidate();
						this.onUpdate?.();
					})
					.catch((error: unknown) => {
						if (generation !== this.worktreeRefreshGeneration) return;
						this.worktreeError = error instanceof Error ? error.message : String(error);
						this.worktreesLoading = false;
						this.invalidate();
						this.onWorktreeError?.(this.worktreeError);
						this.onUpdate?.();
					});
			},
			immediate ? 0 : 200,
		);
	}

	private worktreeError: string | undefined;

	private setView(view: OrchestratorPanelView): void {
		if (view === this.view || (view === "worktrees" && !this.worktreeProvider)) return;
		this.view = view;
		this.worktreeError = undefined;
		this.textSelection.clear();
		this.rowsView.scrollTo(0);
		this.refreshWorktrees(true);
		this.invalidate();
		this.onUpdate?.();
	}

	private toggleView(): void {
		this.setView(this.view === "agents" ? "worktrees" : "agents");
	}

	private panelRows(): OrchestratorPanelRow[] {
		const content =
			this.view === "agents"
				? this.selectionRows()
				: buildWorktreeRows({
						worktrees: this.worktrees,
						agents: this.agents,
						selectedIndex: this.selectedWorktreeIndex,
						isInUse: (id) => this.isWorktreeInUse(id),
					});
		if (this.view === "worktrees" && this.worktreesLoading && this.worktrees.length === 0) {
			content.splice(0, content.length, {
				kind: "empty",
				prefix: "  ",
				text: `  ${t("orchestrator.worktree.loading")}`,
			});
		}
		if (this.view === "worktrees" && this.worktreeError) {
			content.unshift({ kind: "empty", prefix: "  ", text: `  ${t("orchestrator.worktree.loadFailed")}` });
		}
		if (!this.worktreeProvider) return content;
		const agentsTab = t("orchestrator.panel.agentsTab");
		const worktreesTab = t("orchestrator.panel.worktreesTab");
		const agentsSegment = this.view === "agents" ? `[${agentsTab}]` : ` ${agentsTab} `;
		const separator = "   ";
		const worktreesSegment = this.view === "worktrees" ? `[${worktreesTab}]` : ` ${worktreesTab} `;
		const switchHint = keyHint("tui.input.tab", t("orchestrator.panel.switchView"));
		const tabText = `  ${agentsSegment}${separator}${worktreesSegment} · ${switchHint}`;
		const agentsStart = 2;
		const worktreesStart = agentsStart + visibleWidth(agentsSegment + separator);
		const tabRow: OrchestratorPanelRow = {
			kind: "tabs",
			prefix: "  ",
			text: tabText,
			tabTargets: [
				{ start: agentsStart, end: worktreesStart - visibleWidth(separator), view: "agents" },
				{ start: worktreesStart, end: worktreesStart + visibleWidth(worktreesSegment), view: "worktrees" },
			],
		};
		return [tabRow, ...content];
	}

	private isWorktreeInUse(id: string): boolean | undefined {
		if (!this.worktreeInUseProvider) return undefined;
		try {
			return this.worktreeInUseProvider(id);
		} catch {
			return undefined;
		}
	}

	getSelectedTaskId(): string | undefined {
		if (this.mainSelected) return undefined;
		return this.agents.some((agent) => agent.taskId === this.selectedTaskId) ? this.selectedTaskId : undefined;
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		if (kb.matches(data, "tui.input.tab")) {
			this.toggleView();
			return;
		}
		if (this.view === "worktrees") {
			this.handleWorktreeInput(data);
			return;
		}
		if (kb.matches(data, "tui.select.up")) {
			if (this.mainSelected) return;
			const rows = this.selectionRows();
			const rowIndex = this.selectedRowIndex(rows);
			const nextIndex = rowIndex < 0 ? -1 : nextSelectableRowIndex(rows, rowIndex, -1);
			// The root row is the boundary above the first agent, not part of agent navigation.
			if (nextIndex < 0) {
				this.setMainSelected();
				return;
			}
			this.selectedTaskId = rows[nextIndex]?.taskId;
			this.selectionChanged();
		} else if (kb.matches(data, "tui.select.down")) {
			if (this.mainSelected) {
				if (this.agents.length === 0) return;
				this.mainSelected = false;
				// The first rendered agent follows the group order, which differs from the input order.
				const firstAgent = this.selectionRows().find((row) => row.kind === "agent");
				if (this.selectedAgentIndex() < 0) this.selectedTaskId = firstAgent?.taskId ?? this.agents[0]?.taskId;
				this.selectionChanged();
				return;
			}
			const rows = this.selectionRows();
			const rowIndex = this.selectedRowIndex(rows);
			const nextIndex = rowIndex < 0 ? -1 : nextSelectableRowIndex(rows, rowIndex, 1);
			if (nextIndex < 0) return;
			this.selectedTaskId = rows[nextIndex]?.taskId;
			this.selectionChanged();
		} else if (kb.matches(data, "tui.select.confirm")) {
			if (this.mainSelected) {
				this.onOpenMain?.();
				return;
			}
			const taskId = this.getSelectedTaskId();
			if (taskId) this.onOpenAgent?.(taskId);
		} else if (kb.matches(data, "app.orchestrator.cancelAgent")) {
			// The main session row is not a task, so cancelling on it has no effect.
			const taskId = this.getSelectedTaskId();
			if (taskId) this.onCancelAgent?.(taskId);
		} else if (kb.matches(data, "app.message.copy")) {
			this.onCopy?.();
		} else if (kb.matches(data, "app.interrupt")) {
			// Escape cancels the running turn and keeps the panel open.
			this.onCancelTurn?.();
		} else if (kb.matches(data, "tui.select.cancel")) {
			// Ctrl+C still closes the panel.
			this.onClose?.();
		}
	}

	private handleWorktreeInput(data: string): void {
		const kb = getKeybindings();
		if (kb.matches(data, "tui.select.up")) {
			if (this.selectedWorktreeIndex > 0) {
				this.selectedWorktreeIndex--;
				this.selectionChanged();
			}
		} else if (kb.matches(data, "tui.select.down")) {
			if (this.selectedWorktreeIndex < this.worktrees.length - 1) {
				this.selectedWorktreeIndex++;
				this.selectionChanged();
			}
		} else if (kb.matches(data, "app.orchestrator.worktree.create")) {
			this.onCreateWorktree?.();
		} else if (kb.matches(data, "app.orchestrator.worktree.integrate")) {
			const worktree = this.worktrees[this.selectedWorktreeIndex];
			if (worktree) {
				const reason = worktreeActionBlockReason(worktree, (id) => this.isWorktreeInUse(id), "integrate");
				if (reason) this.onWorktreeBlocked?.(reason);
				else this.onIntegrateWorktree?.(worktree.id);
			}
		} else if (kb.matches(data, "app.orchestrator.worktree.remove")) {
			const worktree = this.worktrees[this.selectedWorktreeIndex];
			if (worktree) {
				const reason = worktreeActionBlockReason(worktree, (id) => this.isWorktreeInUse(id), "remove");
				if (reason) this.onWorktreeBlocked?.(reason);
				else this.onRemoveWorktree?.(worktree.id);
			}
		} else if (kb.matches(data, "app.message.copy")) {
			this.onCopy?.();
		} else if (kb.matches(data, "app.interrupt")) {
			this.onCancelTurn?.();
		} else if (kb.matches(data, "tui.select.cancel")) {
			this.onClose?.();
		}
	}

	handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const result = this.handlePanelMouse(event);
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

	private handlePanelMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		if (event.type === "drag" || (event.type === "move" && this.textSelection.gestureActive)) {
			// Some terminals report a pressed motion as a move instead of a drag.
			this.textSelection.drag(event);
			return { handled: true };
		}
		if (event.type === "release") {
			const result = this.textSelection.release(event);
			this.textSelection.copyOnRelease(result);
			if (result.kind !== "click") this.pressedRow = undefined;
			return { handled: true, selectionClick: result.kind === "click" };
		}
		if (event.button !== "left" || (event.type !== "press" && event.type !== "click")) return undefined;
		if (event.type === "press") {
			const row = this.rowAt(event.y);
			this.pressedRow = row;
			if (row && row.kind !== "tabs") this.selectRow(row);
			this.textSelection.press(event);
			return { handled: true, focus: true, capture: true, selectionCapture: true };
		}

		const pressed = this.pressedRow;
		this.pressedRow = undefined;
		const row = pressed ?? this.rowAt(event.y);
		const changed = row ? this.selectRow(row, event.x) : false;
		// A row that opens another view hands the keyboard to that view, so the panel must not take
		// focus back after the click dispatched the action.
		const navigates = row?.kind === "main" || (row?.kind === "agent" && row.taskId !== undefined);
		if (row?.kind === "main") this.onOpenMain?.();
		if (row?.kind === "agent" && row.taskId) this.onOpenAgent?.(row.taskId);
		return { handled: true, ...(navigates ? {} : { focus: true }), render: changed };
	}

	private currentMetrics(): OrchestratorPanelMetrics | undefined {
		return this.metrics;
	}

	private setMainSelected(): void {
		this.mainSelected = true;
		this.selectionChanged();
	}

	private selectionChanged(): void {
		this.invalidate();
		this.onUpdate?.();
	}

	/** Rows start at the panel's top edge, so the panel-local y is the rows viewport y. */
	private rowAt(y: number): OrchestratorPanelRow | undefined {
		if (y < 0 || y >= this.rowsView.viewportHeight) return undefined;
		const rows = this.panelRows();
		const index = this.rowIndexAtLine(rows, Math.floor(y) + Math.max(0, Math.trunc(this.rowsView.scrollTop)));
		const row = index === undefined ? undefined : rows[index];
		return row?.kind === "empty" ? undefined : row;
	}

	private selectRow(row: OrchestratorPanelRow, x = 0): boolean {
		if (row.kind === "tabs") {
			const target = row.tabTargets?.find((range) => x >= range.start && x < range.end);
			if (!target || target.view === this.view) return false;
			this.setView(target.view);
			return true;
		}
		if (row.kind === "main") {
			if (this.mainSelected) return false;
			this.setMainSelected();
			return true;
		}
		// Group headers are labels, not entries: clicking one leaves the selection alone.
		if (row.kind === "agentGroup") return false;
		if ((row.kind === "worktree" || row.kind === "worktreeMeta") && row.worktreeIndex !== undefined) {
			if (row.worktreeIndex === this.selectedWorktreeIndex) return false;
			this.selectedWorktreeIndex = row.worktreeIndex;
			this.selectionChanged();
			return true;
		}
		// Agent todo/description rows carry their parent taskId. Worktree assignment details do not
		// change the hidden Agents selection while the Worktrees view is open.
		if (this.view !== "agents" || row.agentIndex === undefined || row.taskId === undefined) return false;
		if (row.taskId === this.selectedTaskId && !this.mainSelected) return false;
		this.selectedTaskId = row.taskId;
		this.mainSelected = false;
		this.selectionChanged();
		return true;
	}

	/**
	 * Rows can wrap onto several lines, so the click target is the row that owns the clicked line. The
	 * line map comes from the last render; before the first render every row is one line.
	 */
	private rowIndexAtLine(rows: readonly OrchestratorPanelRow[], line: number): number | undefined {
		if (line < 0) return undefined;
		if (this.renderedWidth <= 0) return rowIndexAt(rows, line);
		let rowIndex = 0;
		let firstLine = 0;
		for (const row of rows) {
			const next = firstLine + wrapRowText(row, this.renderedWidth).length;
			if (line < next) return rowIndex;
			firstLine = next;
			rowIndex += 1;
		}
		return undefined;
	}

	private renderRows(width: number): string[] {
		const lineWidth = Math.max(1, width);
		if (this.renderedWidth > 0 && this.renderedWidth !== lineWidth && this.textSelection.range) {
			this.textSelection.clear();
		}
		this.renderedWidth = lineWidth;
		const lines: string[] = [];
		for (const row of this.panelRows()) {
			if (row.kind === "agent" && row.status) {
				lines.push(...this.renderAgentRow(row, row.status, lineWidth));
				continue;
			}
			if (row.kind === "main") {
				lines.push(...this.renderMainRow(row, lineWidth));
				continue;
			}
			if (row.kind === "tabs" || row.kind === "agentGroup") {
				for (const line of wrapRowText(row, lineWidth)) lines.push(theme.fg("accent", line));
				continue;
			}
			if (row.kind === "worktree" || row.kind === "assignment") {
				lines.push(...this.renderWorktreeRow(row, lineWidth));
				continue;
			}
			const color: ThemeColor =
				row.kind === "empty" ? "muted" : row.kind === "todo" || row.kind === "worktreeMeta" ? "dim" : "text";
			for (const line of wrapRowText(row, lineWidth)) lines.push(theme.fg(color, line));
		}
		this.sourceRows = lines;
		return this.textSelection.range ? this.textSelection.highlightLines(lines, 0) : lines;
	}

	private renderWorktreeRow(row: OrchestratorPanelRow, width: number): string[] {
		const color: ThemeColor = row.kind === "assignment" && row.status ? statusColor(row.status) : "text";
		return wrapRowText(row, width).map((line) => {
			const styled = theme.fg(row.selected ? "accent" : color, line);
			return row.selected && this._focused ? theme.bg("selectedBg", styled) : styled;
		});
	}

	private renderMainRow(row: OrchestratorPanelRow, width: number): string[] {
		return wrapRowText(row, width).map((line) => {
			const text = theme.fg(row.selected ? "accent" : "text", line);
			return row.selected && this._focused ? theme.bg("selectedBg", text) : text;
		});
	}

	private renderAgentRow(row: OrchestratorPanelRow, status: Assignment["status"], width: number): string[] {
		const baseColor: ThemeColor = row.selected ? "accent" : "text";
		const marker = statusMarker(status);
		return wrapRowText(row, width).map((line, index) => {
			// Only the first line starts with the marker; continuation lines carry the tree prefix.
			const markerIndex = index === 0 ? line.indexOf(marker) : -1;
			const styled =
				markerIndex < 0
					? theme.fg(baseColor, line)
					: `${theme.fg(baseColor, line.slice(0, markerIndex))}${theme.fg(statusColor(status), marker)}${theme.fg(baseColor, line.slice(markerIndex + marker.length))}`;
			return row.selected && this._focused ? theme.bg("selectedBg", styled) : styled;
		});
	}
}
