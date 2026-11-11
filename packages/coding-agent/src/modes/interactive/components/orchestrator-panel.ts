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
import type { Assignment } from "../../../core/task-scheduler.ts";
import { type TodoItem, todoMarker } from "../../../core/todo.ts";
import type { WorktreeSnapshot } from "../../../core/worktree-manager.ts";
import { type ThemeColor, theme } from "../theme/theme.ts";
import { keyHint, keyHints } from "./keybinding-hints.ts";

export interface OrchestratorPanelMetrics {
	ttftMs?: number;
	contextPercent?: number;
	tokensPerSecond?: number;
	/** Prompt-cache hit rate in percent, the same figure the session panel reports as Cached. */
	cacheHitRate?: number;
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
	/** Cache-first list for rendering; mutations re-list through list(). */
	listCached(): Promise<WorktreeSnapshot[]>;
	/** Warm the status cache in the background. */
	refreshStatuses(): Promise<void>;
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

/** One "where is it stuck" fact the sidebar shows; the host maps facts to human words. */
export interface OrchestratorPanelHealth {
	kind: "dead" | "retry" | "silent" | "integration";
	/** Task title, worktree name or similar; never an internal id. */
	where: string;
	/** How long the condition has held. */
	elapsedMs: number;
}

/** Session-level state the sidebar pulls on every refresh. */
export interface OrchestratorPanelStatus {
	/** The root (orchestrator) session is running a turn. */
	rootRunning: boolean;
	/** Tasks with a notice that needs the user right now. */
	attention: number;
	health: readonly OrchestratorPanelHealth[];
}

export interface OrchestratorPanelInput {
	agents: readonly OrchestratorPanelAgent[];
	selectedIndex: number;
	/** Whether the main session row, not an agent, is the highlighted entry. */
	mainSelected?: boolean;
	/** Whether the pending-decisions row owns the cursor. */
	pendingSelected?: boolean;
	/** The root session's own state; the orchestrator row reads it, not the agents'. */
	rootRunning?: boolean;
	/** Tasks whose decision needs the user now, shown on the pending row. */
	attentionCount?: number;
	/** Stuck facts, shown as one compact line below the pending row. */
	health?: readonly OrchestratorPanelHealth[];
	maxTodosPerAgent?: number;
	/** Single-view grouping switch; enabled by the host when a worktree provider exists. */
	worktreeGrouping?: boolean;
	/** Cached worktree snapshot list, used for group labels and empty groups. */
	worktrees?: readonly { readonly id: string; readonly name: string }[];
	/** Selected worktree row, if any. */
	selectedWorktreeId?: string;
	/** Task that owns the selected worktree row; undefined for a worktree no task claims. */
	selectedWorktreeTaskId?: string;
	/**
	 * Expanded worktree rows: a worktree id for rows no task claims, {@link taskWorktreeKey} for a
	 * task's worktree row. Absent collapses every row.
	 */
	expandedWorktreeIds?: readonly string[];
	/** Three-layer task trees; absent when the host has no task store to read. */
	tasks?: readonly OrchestratorPanelTask[];
	/** Decisions waiting on the user; the row is always shown, also at zero. */
	pendingCount?: number;
	/** Task tree nodes whose worktree list is expanded. */
	expandedTaskIds?: readonly string[];
	/** Task tree node under the cursor, if any. */
	selectedTaskTreeId?: string;
}

/** A task as the sidebar shows it: its per-worktree subtasks, its lead and its cost. */
export interface OrchestratorPanelTask {
	taskId: string;
	/** The lead assignment that owns this task; opening it shows the lead's session. */
	leadAssignmentId?: string;
	title: string;
	/** The lead or a subtask is running or queued. */
	working?: boolean;
	/**
	 * Cost of the task as its row shows: token spend (lead included), elapsed duration, and attempt
	 * count. `over` marks cost above the configured thresholds, which renders the suffix in red.
	 */
	cost?: { tokens: number; attempts: number; durationMs?: number; over?: boolean };
	worktrees: readonly {
		worktreeId: string;
		/** What the row shows; the id stays internal. */
		worktreeName?: string;
		subtasks: readonly {
			id?: string;
			role: string;
			state: string;
			assignmentId?: string;
			attempt?: number;
			label?: string;
		}[];
	}[];
}

export interface OrchestratorPanelRow {
	kind: "title" | "main" | "agent" | "worktreeGroup" | "todo" | "empty" | "pending" | "health" | "task" | "taskDetail";
	text: string;
	/**
	 * Leading tree columns of `text`. Wrapped continuation lines repeat it, so the connectors stay
	 * continuous when a row needs more than one line.
	 */
	prefix: string;
	taskId?: string;
	worktreeId?: string;
	agentIndex?: number;
	selected?: boolean;
	leadAssignmentId?: string;
	status?: Assignment["status"];
	/** Trailing badge (worktree phase, pending attention), styled apart from the label. */
	badge?: string;
	/** Trailing cost suffix on a task row, styled apart from the label when over the thresholds. */
	costSuffix?: string;
	costOver?: boolean;
}

/** Expansion key of a task's worktree row, kept apart from rows of worktrees no task claims. */
export function taskWorktreeKey(taskId: string, worktreeId: string): string {
	return `${taskId}/${worktreeId}`;
}

/**
 * Elapsed duration as the task row shows it: minutes below an hour, hours below a day, then days.
 */
export function formatTaskDuration(ms: number): string {
	const totalMinutes = Math.max(0, Math.floor(ms / 60_000));
	const hours = Math.floor(totalMinutes / 60);
	if (hours >= 24) return `${Math.floor(hours / 24)}d${hours % 24}h`;
	if (hours > 0) return `${hours}h${String(totalMinutes % 60).padStart(2, "0")}m`;
	return `${totalMinutes}m`;
}

/** Segments of a task row's cost label; `over` is the duration mark when the cost is above it. */
export function taskRowCost(
	cost: { tokens: number; attempts: number; durationMs?: number; over?: boolean } | undefined,
): { suffix: string; over: boolean } {
	if (!cost) return { suffix: "", over: false };
	const suffix = `${cost.tokens > 0 ? ` · ${cost.tokens}tok` : ""}${
		cost.durationMs !== undefined && cost.durationMs >= 60_000 ? ` · ${formatTaskDuration(cost.durationMs)}` : ""
	}${cost.attempts > 1 ? ` · ×${cost.attempts}` : ""}`;
	return { suffix, over: cost.over === true };
}

/** Phases a worktree group can report, in descending priority. */
const GROUP_PHASES = ["investigating", "planning", "executing", "reviewing", "done"] as const;
type GroupPhase = (typeof GROUP_PHASES)[number];

/**
 * Phase of one agent, or undefined when its state does not describe active work. Active phases come
 * from the role; completion is a phase of its own, while stalled, failed, and cancelled agents do
 * not participate in the header badge.
 */
function agentPhase(agent: OrchestratorPanelAgent): GroupPhase | undefined {
	if (agent.status === "completed") return "done";
	if (agent.status !== "running" && agent.status !== "queued") return undefined;
	switch (agent.role) {
		case "scout":
			return "investigating";
		case "planner":
			return "planning";
		case "worker":
			return "executing";
		case "reviewer":
			return "reviewing";
		default:
			return undefined;
	}
}

/**
 * One-line phase badge for a group: the highest-priority active phase and how many agents are in it,
 * falling back to completed agents. A group with neither shows no badge.
 */
function groupPhaseBadge(agents: readonly OrchestratorPanelAgent[]): string | undefined {
	const counts = new Map<GroupPhase, number>();
	for (const agent of agents) {
		const phase = agentPhase(agent);
		if (phase !== undefined) counts.set(phase, (counts.get(phase) ?? 0) + 1);
	}
	for (const phase of GROUP_PHASES) {
		const count = counts.get(phase);
		if (count !== undefined) return t(`orchestrator.groupPhase.${phase}`, { count });
	}
	return undefined;
}

/**
 * Widest phase badge a group can show, so a changing phase never shifts the label budget on one
 * header. The widest count is the group size, since a phase cannot hold more agents than the group.
 */
function maxGroupBadgeWidth(groupSize: number): number {
	return Math.max(
		...GROUP_PHASES.map((phase) => visibleWidth(t(`orchestrator.groupPhase.${phase}`, { count: groupSize }))),
	);
}

const MAX_TASK_LENGTH = 48;
const MAX_TODO_LENGTH = 56;
const DEFAULT_MAX_TODOS = 4;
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
/** Single-view group header: agents nest one level below their worktree group header. */
export const GROUP_INDENT = "  ";
export const GROUP_GLYPH_COLLAPSED = "▸";
export const GROUP_GLYPH_EXPANDED = "▾";
export const MAX_GROUP_LABEL_LENGTH = 36;
/** Sidebar body width the group header budget is computed against. */
const GROUP_HEADER_WIDTH = 38;
/** Cells before the label: two prefix cells, the glyph, and its separating space. */
const GROUP_HEADER_LEAD = 4;
/** Last column of a task row's `▸`/`▾` hit area (cursor, space, glyph, space); clicks there toggle. */
const TASK_GLYPH_LAST_COLUMN = 3;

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
		case "stalled":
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
		case "stalled":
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
		case "stalled":
			return t("orchestrator.stalled");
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
		case "stalled":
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

/** Which kind of row owns the cursor, for the contextual key hint. */
export type OrchestratorPanelSelection = "main" | "pending" | "task" | "worktree" | "agent" | "none";

/**
 * Contextual key hint for the selected row. The sidebar body has no hint row, so the host shows
 * this when the panel takes focus. Key names come from the keybinding table, never from literals.
 */
export function panelHint(selection: OrchestratorPanelSelection, selectedWorktreeId?: string): string {
	const separator = theme.fg("dim", " · ");
	const hints = [
		keyHints(["tui.select.up", "tui.select.down"], t("orchestrator.panel.hint.select")),
		// On a worktree row the confirm key toggles expansion; every other row opens.
		keyHint(
			"tui.select.confirm",
			t(selection === "worktree" ? "orchestrator.panel.hint.toggle" : "orchestrator.panel.hint.open"),
		),
	];
	if (selection === "task" || selection === "worktree") {
		hints.push(
			keyHints(["app.orchestrator.collapse", "app.orchestrator.expand"], t("orchestrator.panel.hint.toggle")),
		);
	}
	if (selection === "agent") hints.push(keyHint("app.orchestrator.cancelAgent", t("orchestrator.panel.hint.cancel")));
	if (selection === "task" || selection === "worktree" || selection === "agent") {
		hints.push(keyHint("app.orchestrator.delete", t("orchestrator.panel.hint.delete")));
	}
	hints.push(keyHint("app.interrupt", t("orchestrator.panel.hint.cancelTurn")));
	// Worktree actions are contextual: they only exist while a worktree row owns the cursor.
	if (selection === "worktree") {
		hints.push(keyHint("app.orchestrator.worktree.create", t("orchestrator.worktree.hint.create")));
		if (selectedWorktreeId !== "root") {
			hints.push(keyHint("app.orchestrator.worktree.integrate", t("orchestrator.worktree.hint.integrate")));
			hints.push(keyHint("app.orchestrator.worktree.remove", t("orchestrator.worktree.hint.remove")));
		}
	}
	return hints.join(separator);
}

/**
 * Human label of a worktree row: the root label, the snapshot name, or the unnamed placeholder.
 * The internal `wt-` id is never shown, even before the worktree list has loaded.
 */
export function worktreeGroupLabel(
	worktreeId: string,
	worktrees: readonly { readonly id: string; readonly name: string }[],
	knownName?: string,
): string {
	if (worktreeId === "root") return truncateText(t("orchestrator.worktree.root"), MAX_GROUP_LABEL_LENGTH);
	const label =
		knownName?.trim() ||
		worktrees.find((worktree) => worktree.id === worktreeId)?.name.trim() ||
		t("orchestrator.worktree.unnamed");
	return truncateText(cleanText(label), MAX_GROUP_LABEL_LENGTH);
}

export interface WorktreeAgentGroup {
	worktreeId: string;
	label: string;
	agentIndices: number[];
}

/**
 * Group agent indices by worktree for the single-view hierarchy. Root is always first, then groups
 * with a running or queued agent, then other populated groups, then empty worktrees. Within a bucket
 * the best status tier wins, then the first agent appearance, then the worktree-list order.
 */
export function groupAgentsByWorktree(
	agents: readonly OrchestratorPanelAgent[],
	worktrees: readonly { readonly id: string; readonly name: string }[],
	enabled: boolean,
): WorktreeAgentGroup[] {
	if (!enabled) return [];
	const groups = new Map<string, number[]>();
	for (const [index, agent] of agents.entries()) {
		const worktreeId = agent.worktreeId ?? "root";
		const indices = groups.get(worktreeId);
		if (indices) indices.push(index);
		else groups.set(worktreeId, [index]);
	}
	// The root group exists even when no agent references it, so the hierarchy always has a root.
	if (!groups.has("root")) groups.set("root", []);
	for (const worktree of worktrees) {
		if (!groups.has(worktree.id)) groups.set(worktree.id, []);
	}
	const worktreeOrder = new Map(worktrees.map((worktree, index) => [worktree.id, index]));
	const entries = [...groups].map(([worktreeId, agentIndices]) => {
		const bestTier =
			agentIndices.length === 0
				? Number.POSITIVE_INFINITY
				: Math.min(...agentIndices.map((index) => agentStatusTier(agents[index]!.status)));
		const firstAppearance = agentIndices.length === 0 ? Number.POSITIVE_INFINITY : Math.min(...agentIndices);
		return { worktreeId, agentIndices, bestTier, firstAppearance };
	});
	const bucket = (group: (typeof entries)[number]): number => {
		if (group.worktreeId === "root") return 0;
		if (group.agentIndices.length === 0) return 3;
		return group.bestTier === 0 ? 1 : 2;
	};
	entries.sort((left, right) => {
		const bucketDiff = bucket(left) - bucket(right);
		if (bucketDiff !== 0) return bucketDiff;
		if (left.bestTier !== right.bestTier) return left.bestTier - right.bestTier;
		if (left.firstAppearance !== right.firstAppearance) return left.firstAppearance - right.firstAppearance;
		const leftOrder = worktreeOrder.get(left.worktreeId) ?? Number.POSITIVE_INFINITY;
		const rightOrder = worktreeOrder.get(right.worktreeId) ?? Number.POSITIVE_INFINITY;
		return leftOrder - rightOrder;
	});
	return entries.map(({ worktreeId, agentIndices }) => ({
		worktreeId,
		label: worktreeGroupLabel(worktreeId, worktrees),
		agentIndices,
	}));
}

/** Stuck facts shown on the health line before the rest collapse into a count. */
const MAX_HEALTH_FACTS = 3;

/**
 * Build the panel tree without touching session state, so rendering and tests share one path.
 * Order: orchestrator row, pending row, health line, then the tree (root worktree, tasks, other
 * worktrees). The metrics footer follows directly; no hint row sits between them.
 */
export function buildAgentRows(input: OrchestratorPanelInput, selectedTaskId?: string): OrchestratorPanelRow[] {
	const tasks = input.tasks ?? [];
	const mainSelected = input.mainSelected === true;
	const pendingSelected = input.pendingSelected === true;
	// The first row always returns to the main conversation, so the panel is never a dead end while
	// a child transcript is open. It reads the root session's own state, not its children's.
	const working = tasks.filter((task) => task.working === true).length;
	const rows: OrchestratorPanelRow[] = [
		{
			kind: "main",
			selected: mainSelected,
			prefix: "  ",
			text: `${mainSelected ? "›" : " "} ${t(input.rootRunning === true ? "orchestrator.panel.orchestratorRunning" : "orchestrator.panel.orchestratorIdle")}${tasks.length > 0 ? ` · ${t("orchestrator.panel.tasksWorking", { working, total: tasks.length })}` : ""}`,
		},
	];
	// The pending row is always there, so the window is reachable even before a question exists.
	const attention = input.attentionCount ?? 0;
	const attentionBadge = attention > 0 ? t("orchestrator.panel.attention", { count: attention }) : undefined;
	rows.push({
		kind: "pending",
		selected: pendingSelected,
		prefix: "  ",
		...(attentionBadge === undefined ? {} : { badge: attentionBadge }),
		text: `${pendingSelected ? "›" : " "} ${t("orchestrator.panel.pending", { count: input.pendingCount ?? 0 })}${attentionBadge === undefined ? "" : ` · ${attentionBadge}`}`,
	});
	const health = input.health ?? [];
	if (health.length > 0) {
		const facts = health
			.slice(0, MAX_HEALTH_FACTS)
			.map(
				(fact) =>
					`${truncateText(cleanText(fact.where), 24)} ${t(`orchestrator.panel.health.${fact.kind}`)} ${formatTaskDuration(fact.elapsedMs)}`,
			);
		const more = health.length > MAX_HEALTH_FACTS ? ` +${health.length - MAX_HEALTH_FACTS}` : "";
		rows.push({
			kind: "health",
			prefix: "    ",
			text: `  ! ${t("orchestrator.panel.stuck")}: ${facts.join(" · ")}${more}`,
		});
	}

	const grouped = input.worktreeGrouping === true || tasks.length > 0;
	if (!grouped && input.agents.length === 0) {
		rows.push({ kind: "empty", prefix: "  ", text: ` ${LAST_BRANCH} ${t("orchestrator.panel.empty")}` });
		return rows;
	}

	const maxTodos = input.maxTodosPerAgent ?? DEFAULT_MAX_TODOS;
	const selectedIndex = Math.max(0, Math.min(input.agents.length - 1, input.selectedIndex));
	// The selection names an input agent, while the rows are emitted in status-tier order. Any other
	// selected row owns the cursor, so no agent row is marked in that case.
	const selectedAgent =
		mainSelected ||
		pendingSelected ||
		input.selectedWorktreeId !== undefined ||
		input.selectedTaskTreeId !== undefined
			? undefined
			: input.agents[selectedIndex];

	function emitAgent(agent: OrchestratorPanelAgent, index: number, last: boolean, indent = ""): void {
		// Only one row carries the cursor, so a selected main row leaves the agents unmarked.
		const selected = selectedAgent !== undefined && agent === selectedAgent;
		const cursor = selected ? "›" : CURSOR_COLUMN;
		// The state stays a single colored character: the word would eat the width the task needs.
		const agentPrefix = `${indent}${CURSOR_COLUMN}${last ? " " : TRUNK} `;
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
			text: `${indent}${cursor}${last ? LAST_BRANCH : BRANCH} ${statusMarker(agent.status)} ${agent.role}${agent.reviewOutcome ? ` · ${t(`orchestrator.review.${agent.reviewOutcome}`)}` : ""} · ${taskText}`,
		});
		// Todos hang off their agent's branch, so they stay aligned under the agent row. The trunk is
		// only drawn while the agent has a following sibling; a closing branch aligns with spaces.
		const childPrefix = `${indent}${CURSOR_COLUMN}${last ? " " : TRUNK}${TODO_INDENT}`;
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
	}

	if (!grouped) {
		const ordered = orderAgentsByStatus(input.agents);
		for (const [index, agent] of ordered.entries()) emitAgent(agent, index, index === ordered.length - 1);
		return rows;
	}

	const knownWorktrees = input.worktrees ?? [];
	const expandedTasks = new Set(input.expandedTaskIds ?? []);
	const expandedWorktreeIds = new Set(input.expandedWorktreeIds ?? []);
	const agentById = new Map(input.agents.map((agent) => [agent.taskId, agent]));
	// Agents a task owns (its lead and its subtasks) render under the task; the rest stay under their
	// worktree row, so root scouts and other unassigned agents remain visible next to the tasks.
	const claimedAgents = new Set<string>();
	for (const task of tasks) {
		if (task.leadAssignmentId) claimedAgents.add(task.leadAssignmentId);
		for (const worktree of task.worktrees) {
			for (const subtask of worktree.subtasks) if (subtask.assignmentId) claimedAgents.add(subtask.assignmentId);
		}
	}
	const freeAgents = input.agents.filter((agent) => !claimedAgents.has(agent.taskId));
	const taskWorktrees = new Set(
		tasks.flatMap((task) => task.worktrees.map((worktree) => worktree.worktreeId)).filter((id) => id !== "root"),
	);

	const emitWorktreeGroup = (group: WorktreeAgentGroup): void => {
		const selected = input.selectedWorktreeId === group.worktreeId && input.selectedWorktreeTaskId === undefined;
		const expanded = expandedWorktreeIds.has(group.worktreeId);
		const prefix = selected ? "› " : GROUP_INDENT;
		// A group can be collapsed while its agents keep working, so the header names the phase
		// itself instead of only counting running agents.
		const badge = groupPhaseBadge(group.agentIndices.map((index) => freeAgents[index]!));
		// The badge is budgeted into the label so the header stays on one line at the sidebar width.
		// Reserving the widest phase keeps the label budget stable as the phase changes.
		const labelBudget =
			badge === undefined
				? MAX_GROUP_LABEL_LENGTH
				: Math.max(1, GROUP_HEADER_WIDTH - GROUP_HEADER_LEAD - 1 - maxGroupBadgeWidth(group.agentIndices.length));
		const label = truncateText(group.label, labelBudget);
		rows.push({
			kind: "worktreeGroup",
			worktreeId: group.worktreeId,
			selected,
			prefix,
			badge,
			text: `${prefix}${expanded ? GROUP_GLYPH_EXPANDED : GROUP_GLYPH_COLLAPSED} ${label}${badge === undefined ? "" : ` ${badge}`}`,
		});
		if (!expanded) return;
		const groupAgents = orderAgentsByStatus(group.agentIndices.map((index) => freeAgents[index]!));
		for (const [index, agent] of groupAgents.entries()) {
			emitAgent(agent, index, index === groupAgents.length - 1, GROUP_INDENT);
		}
	};

	const emitTask = (task: OrchestratorPanelTask): void => {
		const expanded = expandedTasks.has(task.taskId);
		const selected = !mainSelected && !pendingSelected && input.selectedTaskTreeId === task.taskId;
		// Progress counts the todos of the agents that work the task, lead included; nothing else.
		const taskAgentIds = new Set(
			[
				task.leadAssignmentId,
				...task.worktrees.flatMap((worktree) => worktree.subtasks.map((subtask) => subtask.assignmentId)),
			].filter((id): id is string => id !== undefined),
		);
		const todos = [...taskAgentIds].flatMap((id) => agentById.get(id)?.todos ?? []);
		const done = todos.filter((todo) => todo.status === "completed").length;
		const cost = taskRowCost(task.cost);
		rows.push({
			kind: "task",
			taskId: task.taskId,
			...(task.leadAssignmentId ? { leadAssignmentId: task.leadAssignmentId } : {}),
			selected,
			prefix: "  ",
			...(cost.suffix ? { costSuffix: cost.suffix, costOver: cost.over } : {}),
			text: `${selected ? "›" : " "} ${expanded ? GROUP_GLYPH_EXPANDED : GROUP_GLYPH_COLLAPSED} ${truncateText(cleanText(task.title), MAX_TASK_LENGTH)} ${t("orchestrator.panel.taskProgress", { done, total: todos.length })}${cost.suffix}`,
		});
		if (!expanded) return;
		for (const worktree of task.worktrees) {
			// A deleted worktree must stop rendering: the task store keeps `worktreeId` behind, so the
			// membership check against the snapshot is what drops the row once removal lands.
			if (
				worktree.worktreeId !== "root" &&
				knownWorktrees.length > 0 &&
				!knownWorktrees.some((known) => known.id === worktree.worktreeId)
			)
				continue;
			// The worktree row shows only its name; expanding it shows the agents and their todos.
			const rowSelected =
				!mainSelected &&
				!pendingSelected &&
				input.selectedWorktreeId === worktree.worktreeId &&
				input.selectedWorktreeTaskId === task.taskId;
			const open = expandedWorktreeIds.has(taskWorktreeKey(task.taskId, worktree.worktreeId));
			rows.push({
				kind: "worktreeGroup",
				taskId: task.taskId,
				worktreeId: worktree.worktreeId,
				selected: rowSelected,
				prefix: "    ",
				text: `${rowSelected ? "›" : " "}   ${open ? GROUP_GLYPH_EXPANDED : GROUP_GLYPH_COLLAPSED} ${worktreeGroupLabel(worktree.worktreeId, knownWorktrees, worktree.worktreeName)}`,
			});
			if (!open) continue;
			// Agents no task claims that still run in this task's worktree hang off the same row.
			const strays =
				worktree.worktreeId === "root"
					? []
					: freeAgents.filter((agent) => agent.worktreeId === worktree.worktreeId);
			const childCount = worktree.subtasks.length + strays.length;
			for (const [index, subtask] of worktree.subtasks.entries()) {
				const agent = subtask.assignmentId ? agentById.get(subtask.assignmentId) : undefined;
				if (!agent) {
					rows.push({
						kind: "taskDetail",
						taskId: task.taskId,
						worktreeId: worktree.worktreeId,
						prefix: "      ",
						text: `      ${subtask.role} ${subtask.state}`,
					});
					continue;
				}
				emitAgent(agent, index, index === childCount - 1, "      ");
			}
			for (const [index, agent] of strays.entries()) {
				const position = worktree.subtasks.length + index;
				emitAgent(agent, position, position === childCount - 1, "      ");
			}
		}
	};

	const groups = groupAgentsByWorktree(freeAgents, knownWorktrees, true);
	// The root worktree always comes first and stays visible, with its unassigned agents.
	for (const group of groups) if (group.worktreeId === "root") emitWorktreeGroup(group);
	for (const task of tasks) emitTask(task);
	// Worktrees no task claims (standalone creations) would otherwise be invisible.
	for (const group of groups) {
		if (group.worktreeId !== "root" && !taskWorktrees.has(group.worktreeId)) emitWorktreeGroup(group);
	}
	return rows;
}

export function worktreeActionBlockReason(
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
 * Next selectable row in `direction`: the main row, a worktree group header, or an agent. Todo and
 * empty rows are skipped. Returns -1 when no selectable row lies in that direction, so callers can
 * apply their own boundary behavior.
 */
export function nextSelectableRowIndex(
	rows: readonly OrchestratorPanelRow[],
	fromIndex: number,
	direction: 1 | -1,
): number {
	for (let index = fromIndex + direction; index >= 0 && index < rows.length; index += direction) {
		const row = rows[index];
		if (
			row?.kind === "main" ||
			row?.kind === "pending" ||
			row?.kind === "worktreeGroup" ||
			row?.kind === "agent" ||
			row?.kind === "task"
		)
			return index;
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

/**
 * Cache hit rate as a whole percentage. Unlike the other cells a measured 0% is a real reading, so
 * only an unknown history reads as an em dash.
 */
export function formatCacheHitRate(value: number | undefined): string {
	if (typeof value !== "number" || !Number.isFinite(value)) return "—";
	return `${Math.round(value)}%`;
}

/** Fixed four-cell footer: TTFT, context usage, output speed, and the session's prompt-cache hit rate. */
export function buildMetricsCells(metrics: OrchestratorPanelMetrics | undefined): [string, string, string, string] {
	return [
		`${t("orchestrator.panel.ttft")} ${formatTtft(metrics?.ttftMs)}`,
		`${t("orchestrator.panel.context")} ${formatContextPercent(metrics?.contextPercent)}`,
		`${t("orchestrator.panel.tps")} ${formatTokensPerSecond(metrics?.tokensPerSecond)}`,
		`${t("orchestrator.panel.cacheHit")} ${formatCacheHitRate(metrics?.cacheHitRate)}`,
	];
}

/**
 * The footer always shows all four cells. When the labelled line does not fit the sidebar, the
 * labels go first and the four readings stay, in the same order, separated by a dot.
 */
function renderMetricsLine(metrics: OrchestratorPanelMetrics | undefined, width: number): string {
	const lineWidth = Math.max(1, Math.floor(width));
	const full = buildMetricsCells(metrics).join(" ");
	if (visibleWidth(full) <= lineWidth) return full;
	const values = [
		formatTtft(metrics?.ttftMs),
		formatContextPercent(metrics?.contextPercent),
		formatTokensPerSecond(metrics?.tokensPerSecond),
		formatCacheHitRate(metrics?.cacheHitRate),
	].join("·");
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
	/** In-memory only: the worktree row that owns the cursor. */
	private selectedWorktreeId: string | undefined;
	/** In-memory only: the task owning the selected worktree row; undefined for unclaimed worktrees. */
	private selectedWorktreeTaskId: string | undefined;
	/**
	 * In-memory only: expanded worktree rows (worktree ids, or {@link taskWorktreeKey} keys for a
	 * task's worktree rows), independent of the cursor.
	 */
	private readonly expandedWorktreeIds = new Set<string>();
	private worktrees: WorktreeSnapshot[] = [];
	/** True while the main session row, not an agent row, is the highlighted entry. */
	private mainSelected = false;
	private pendingSelected = false;
	private _focused = false;
	private metrics: OrchestratorPanelMetrics | undefined;
	private tasks: OrchestratorPanelTask[] = [];
	private readonly expandedTaskIds = new Set<string>();
	private selectedTaskTreeId: string | undefined;
	private pendingCount = 0;
	private status: OrchestratorPanelStatus | undefined;
	private statusProvider?: () => OrchestratorPanelStatus | undefined;
	private dataProvider?: () => OrchestratorPanelAgent[];
	private worktreeProvider?: () => Promise<WorktreeSnapshot[]>;
	private worktreeInUseProvider?: (id: string) => boolean;
	private metricsProvider?: () => OrchestratorPanelMetrics | undefined;
	private taskProvider?: () => OrchestratorPanelTask[];
	private pendingProvider?: () => number;
	private worktreeRefreshTimer: ReturnType<typeof setTimeout> | undefined;
	private worktreeRefreshGeneration = 0;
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
	/** Open the pending-decision window for the row that counts them. */
	onOpenPending?: () => void;
	/** Delete the selected task node, worktree or sub agent. */
	onDeleteSelection?: (target: { taskId?: string; worktreeId?: string; assignmentId?: string }) => void;
	onClose?: () => void;
	/** Interrupt the orchestrator's current turn without leaving the panel. */
	onCancelTurn?: () => void;
	/** The panel took focus; the host shows the contextual key hint, which has no row of its own. */
	onFocusHint?: (hint: string) => void;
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
		const gained = value && !this._focused;
		this._focused = value;
		if (gained) this.onFocusHint?.(this.getHint());
	}

	/** Contextual key hint for the row under the cursor. */
	getHint(): string {
		return panelHint(this.selectionKind(), this.selectedWorktreeId);
	}

	private selectionKind(): OrchestratorPanelSelection {
		if (this.mainSelected) return "main";
		if (this.pendingSelected) return "pending";
		if (this.selectedTaskTreeId !== undefined) return "task";
		if (this.selectedWorktreeId !== undefined) return "worktree";
		if (this.selectedTaskId !== undefined) return "agent";
		return "none";
	}

	setDataProvider(provider: (() => OrchestratorPanelAgent[]) | undefined): void {
		this.dataProvider = provider;
	}

	/** Three-layer task trees and the count of decisions waiting on the user. */
	setTaskProvider(provider: (() => OrchestratorPanelTask[]) | undefined, pending?: () => number): void {
		this.taskProvider = provider;
		this.pendingProvider = pending;
	}

	/** Root state, attention count and stuck facts, pulled on every refresh. */
	setStatusProvider(provider: (() => OrchestratorPanelStatus | undefined) | undefined): void {
		this.statusProvider = provider;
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
			// Grouping is off, so a selected group header falls back to the main row while an agent
			// selection survives. Expansion only exists while groups are rendered.
			this.expandedWorktreeIds.clear();
			if (this.selectedWorktreeId !== undefined) {
				this.selectedWorktreeId = undefined;
				this.selectedWorktreeTaskId = undefined;
				if (this.selectedTaskId === undefined) this.mainSelected = true;
			}
			this.worktrees = [];
		} else {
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
		this.tasks = this.taskProvider?.() ?? [];
		const taskIds = new Set(this.tasks.map((task) => task.taskId));
		for (const id of [...this.expandedTaskIds]) if (!taskIds.has(id)) this.expandedTaskIds.delete(id);
		this.pendingCount = this.pendingProvider?.() ?? 0;
		this.status = this.statusProvider?.();
		if (this.dataProvider) this.applyAgents(this.dataProvider());
		else this.reconcileSelection();
		if (this.metricsProvider) {
			const metrics = this.metricsProvider();
			if (JSON.stringify(this.metrics) !== JSON.stringify(metrics)) this.textSelection.clear();
			this.metrics = metrics;
		}
		this.invalidate();
		this.onUpdate?.();
		// Agent, model, and host mutations of the worktree list do not flow through panel
		// actions, so piggyback a debounced re-pull onto every refresh cycle.
		this.refreshWorktrees();
	}

	/** Refresh worktree status after a completed create, integration, or removal action. */
	refreshWorktreesNow(): void {
		this.refreshWorktrees(true);
	}

	private applyAgents(agents: readonly OrchestratorPanelAgent[]): void {
		if (JSON.stringify(this.agents) !== JSON.stringify(agents)) this.textSelection.clear();
		const previousAgent = this.selectedTaskId
			? this.agents.find((agent) => agent.taskId === this.selectedTaskId)
			: undefined;
		this.agents = agents.map((agent) => ({ ...agent, todos: [...agent.todos] }));
		this.reconcileSelection(previousAgent);
	}

	/**
	 * Data refreshes never move the cursor while its node is still shown. Only a vanished node moves
	 * it: a task's worktree row falls back to its task, an agent to the row it hung off, anything
	 * else to the main row. Expansion is independent of selection and only forgets vanished rows.
	 */
	private reconcileSelection(previousAgent?: OrchestratorPanelAgent): void {
		const grouped = this.worktreeProvider !== undefined || this.tasks.length > 0;
		const expandable = new Set([
			...groupAgentsByWorktree(this.agents, this.worktrees, grouped).map((group) => group.worktreeId),
			...this.tasks.flatMap((task) =>
				task.worktrees.map((worktree) => taskWorktreeKey(task.taskId, worktree.worktreeId)),
			),
		]);
		for (const key of [...this.expandedWorktreeIds]) if (!expandable.has(key)) this.expandedWorktreeIds.delete(key);
		const nothingSelected =
			!this.mainSelected &&
			!this.pendingSelected &&
			this.selectedTaskId === undefined &&
			this.selectedWorktreeId === undefined &&
			this.selectedTaskTreeId === undefined;
		if (nothingSelected) {
			// Groups start collapsed, so the main row owns the first cursor; a flat list starts on its
			// first agent.
			const first = grouped ? undefined : this.agents[0];
			if (first) this.selectedTaskId = first.taskId;
			else this.mainSelected = true;
			return;
		}
		const rows = this.selectionRows();
		if (this.selectedRowIndex(rows) >= 0) return;
		const worktreeTask = this.selectedWorktreeTaskId;
		this.clearSelection();
		const fallback =
			(worktreeTask === undefined
				? undefined
				: rows.find((row) => row.kind === "task" && row.taskId === worktreeTask)) ??
			(previousAgent ? this.agentParentRow(rows, previousAgent) : undefined);
		if (fallback) this.selectRow(fallback);
		else this.mainSelected = true;
	}

	/** The worktree row (or, while collapsed, the task row) an agent hangs off. */
	private agentParentRow(
		rows: readonly OrchestratorPanelRow[],
		agent: OrchestratorPanelAgent,
	): OrchestratorPanelRow | undefined {
		for (const task of this.tasks) {
			const worktree = task.worktrees.find((candidate) =>
				candidate.subtasks.some((subtask) => subtask.assignmentId === agent.taskId),
			);
			if (!worktree && task.leadAssignmentId !== agent.taskId) continue;
			return (
				(worktree
					? rows.find(
							(row) =>
								row.kind === "worktreeGroup" &&
								row.taskId === task.taskId &&
								row.worktreeId === worktree.worktreeId,
						)
					: undefined) ?? rows.find((row) => row.kind === "task" && row.taskId === task.taskId)
			);
		}
		const worktreeId = agent.worktreeId ?? "root";
		return rows.find(
			(row) => row.kind === "worktreeGroup" && row.taskId === undefined && row.worktreeId === worktreeId,
		);
	}

	private clearSelection(): void {
		this.mainSelected = false;
		this.pendingSelected = false;
		this.selectedTaskId = undefined;
		this.selectedWorktreeId = undefined;
		this.selectedWorktreeTaskId = undefined;
		this.selectedTaskTreeId = undefined;
	}

	/** Index of the selected agent in the current list, or -1 when it is gone. */
	private selectedAgentIndex(): number {
		return this.selectedTaskId ? this.agents.findIndex((agent) => agent.taskId === this.selectedTaskId) : -1;
	}

	/** Worktree groups whose agents are currently expanded. */
	getExpandedWorktreeIds(): string[] {
		return [...this.expandedWorktreeIds];
	}

	/** Task tree nodes start collapsed and toggle independently of the cursor. */
	private toggleTaskExpansion(taskId: string): void {
		if (this.expandedTaskIds.has(taskId)) this.expandedTaskIds.delete(taskId);
		else this.expandedTaskIds.add(taskId);
		this.selectionChanged();
	}

	/** Toggle one worktree row's expansion without touching the cursor. */
	private toggleWorktreeExpansion(key: string): void {
		if (this.expandedWorktreeIds.has(key)) this.expandedWorktreeIds.delete(key);
		else this.expandedWorktreeIds.add(key);
		this.selectionChanged();
	}

	/** Row index of the selected entry in an already-built row list, or -1 when there is none. */
	private selectedRowIndex(rows: readonly OrchestratorPanelRow[]): number {
		if (this.pendingSelected) {
			const pendingIndex = rows.findIndex((row) => row.kind === "pending");
			if (pendingIndex >= 0) return pendingIndex;
		}
		if (this.selectedTaskTreeId !== undefined) {
			const taskIndex = rows.findIndex((row) => row.kind === "task" && row.taskId === this.selectedTaskTreeId);
			if (taskIndex >= 0) return taskIndex;
		}
		if (this.selectedWorktreeId !== undefined) {
			const groupIndex = rows.findIndex(
				(row) =>
					row.kind === "worktreeGroup" &&
					row.worktreeId === this.selectedWorktreeId &&
					row.taskId === this.selectedWorktreeTaskId,
			);
			if (groupIndex >= 0) return groupIndex;
		}
		if (this.selectedTaskId !== undefined) {
			const agentIndex = rows.findIndex((row) => row.kind === "agent" && row.taskId === this.selectedTaskId);
			if (agentIndex >= 0) return agentIndex;
		}
		if (this.mainSelected) return rows.findIndex((row) => row.kind === "main");
		return -1;
	}

	/** Rows for the current selection, shared by navigation, hit testing, and rendering. */
	private selectionRows(): OrchestratorPanelRow[] {
		return buildAgentRows(
			{
				agents: this.agents,
				selectedIndex: Math.max(0, this.selectedAgentIndex()),
				mainSelected: this.mainSelected,
				pendingSelected: this.pendingSelected,
				rootRunning: this.status?.rootRunning ?? false,
				attentionCount: this.status?.attention ?? 0,
				health: this.status?.health ?? [],
				// Grouping is enabled by the host wiring a provider, not by how many worktrees exist yet.
				worktreeGrouping: this.worktreeProvider !== undefined,
				worktrees: this.worktrees.map((worktree) => ({ id: worktree.id, name: worktree.name })),
				selectedWorktreeId: this.selectedWorktreeId,
				selectedWorktreeTaskId: this.selectedWorktreeTaskId,
				expandedWorktreeIds: [...this.expandedWorktreeIds],
				tasks: this.tasks,
				expandedTaskIds: [...this.expandedTaskIds],
				selectedTaskTreeId: this.selectedTaskTreeId,
				pendingCount: this.pendingCount,
			},
			this.getSelectedTaskId(),
		);
	}

	private applyWorktrees(worktrees: readonly WorktreeSnapshot[]): void {
		if (JSON.stringify(this.worktrees) !== JSON.stringify(worktrees)) this.textSelection.clear();
		this.worktrees = [...worktrees].sort((left, right) => Number(right.primary) - Number(left.primary));
	}

	private refreshWorktrees(immediate = false): void {
		if (!this.worktreeProvider) return;
		if (this.worktreeRefreshTimer) clearTimeout(this.worktreeRefreshTimer);
		const generation = ++this.worktreeRefreshGeneration;
		this.invalidate();
		this.onUpdate?.();
		this.worktreeRefreshTimer = setTimeout(
			() => {
				this.worktreeRefreshTimer = undefined;
				void this.worktreeProvider?.()
					.then((worktrees) => {
						if (generation !== this.worktreeRefreshGeneration) return;
						this.applyWorktrees(worktrees);
						this.invalidate();
						this.onUpdate?.();
					})
					.catch((error: unknown) => {
						if (generation !== this.worktreeRefreshGeneration) return;
						this.invalidate();
						this.onWorktreeError?.(error instanceof Error ? error.message : String(error));
						this.onUpdate?.();
					});
			},
			immediate ? 0 : 200,
		);
	}

	isWorktreeInUse(id: string): boolean | undefined {
		if (!this.worktreeInUseProvider) return undefined;
		try {
			return this.worktreeInUseProvider(id);
		} catch {
			return undefined;
		}
	}

	getSelectedTaskId(): string | undefined {
		return this.selectedTaskId;
	}

	getSelectedWorktreeId(): string | undefined {
		return this.selectedWorktreeId;
	}

	/**
	 * Integrate and remove act on the selected group header. The root group only supports create, so
	 * both actions report the same block reason the Worktrees view used for the primary worktree.
	 */
	private runWorktreeAction(action: "integrate" | "remove"): void {
		const worktreeId = this.selectedWorktreeId;
		if (worktreeId === undefined) return;
		if (worktreeId === "root") {
			this.onWorktreeBlocked?.(t("orchestrator.worktree.cannotRemoveRoot"));
			return;
		}
		const worktree = this.worktrees.find((candidate) => candidate.id === worktreeId);
		if (!worktree) {
			this.onWorktreeBlocked?.(t("orchestrator.worktree.missing"));
			return;
		}
		const reason = worktreeActionBlockReason(worktree, (id) => this.isWorktreeInUse(id), action);
		if (reason !== undefined) {
			this.onWorktreeBlocked?.(reason);
			return;
		}
		if (action === "integrate") this.onIntegrateWorktree?.(worktreeId);
		else this.onRemoveWorktree?.(worktreeId);
	}

	/** Expansion key of the selected worktree row, or undefined when no worktree row is selected. */
	private selectedWorktreeKey(): string | undefined {
		if (this.selectedWorktreeId === undefined) return undefined;
		return this.selectedWorktreeTaskId === undefined
			? this.selectedWorktreeId
			: taskWorktreeKey(this.selectedWorktreeTaskId, this.selectedWorktreeId);
	}

	/** Collapse the selected task or worktree row; a collapsed or leaf row moves to its parent. */
	private collapseOrSelectParent(): void {
		if (this.selectedTaskTreeId !== undefined) {
			if (this.expandedTaskIds.has(this.selectedTaskTreeId)) this.toggleTaskExpansion(this.selectedTaskTreeId);
			return;
		}
		const rows = this.selectionRows();
		const worktreeKey = this.selectedWorktreeKey();
		if (worktreeKey !== undefined) {
			if (this.expandedWorktreeIds.has(worktreeKey)) {
				this.toggleWorktreeExpansion(worktreeKey);
				return;
			}
			const task = rows.find((row) => row.kind === "task" && row.taskId === this.selectedWorktreeTaskId);
			if (this.selectedWorktreeTaskId !== undefined && task) this.selectRow(task);
			return;
		}
		const agent = this.agents.find((candidate) => candidate.taskId === this.selectedTaskId);
		const parent = agent ? this.agentParentRow(rows, agent) : undefined;
		if (parent) this.selectRow(parent);
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		if (kb.matches(data, "tui.select.up")) {
			const rows = this.selectionRows();
			const rowIndex = this.selectedRowIndex(rows);
			const nextIndex = rowIndex < 0 ? -1 : nextSelectableRowIndex(rows, rowIndex, -1);
			if (nextIndex < 0) return;
			this.selectRow(rows[nextIndex]!);
		} else if (kb.matches(data, "tui.select.down")) {
			const rows = this.selectionRows();
			const rowIndex = this.selectedRowIndex(rows);
			const nextIndex = rowIndex < 0 ? -1 : nextSelectableRowIndex(rows, rowIndex, 1);
			if (nextIndex < 0) return;
			this.selectRow(rows[nextIndex]!);
		} else if (kb.matches(data, "tui.select.confirm")) {
			if (this.mainSelected) {
				this.onOpenMain?.();
				return;
			}
			if (this.pendingSelected) {
				this.onOpenPending?.();
				return;
			}
			if (this.selectedTaskTreeId !== undefined) {
				const row = this.selectionRows().find(
					(row) => row.kind === "task" && row.taskId === this.selectedTaskTreeId,
				);
				if (row?.leadAssignmentId) this.onOpenAgent?.(row.leadAssignmentId);
				else this.toggleTaskExpansion(this.selectedTaskTreeId);
				return;
			}
			// A selected worktree row toggles its expansion; an agent row opens its transcript.
			const worktreeKey = this.selectedWorktreeKey();
			if (worktreeKey !== undefined) {
				this.toggleWorktreeExpansion(worktreeKey);
				return;
			}
			const taskId = this.getSelectedTaskId();
			if (taskId) this.onOpenAgent?.(taskId);
		} else if (kb.matches(data, "app.orchestrator.expand")) {
			if (this.selectedTaskTreeId !== undefined && !this.expandedTaskIds.has(this.selectedTaskTreeId)) {
				this.toggleTaskExpansion(this.selectedTaskTreeId);
				return;
			}
			const worktreeKey = this.selectedWorktreeKey();
			if (worktreeKey !== undefined && !this.expandedWorktreeIds.has(worktreeKey)) {
				this.toggleWorktreeExpansion(worktreeKey);
			}
		} else if (kb.matches(data, "app.orchestrator.collapse")) {
			this.collapseOrSelectParent();
		} else if (kb.matches(data, "app.orchestrator.delete")) {
			if (this.selectedTaskTreeId !== undefined) {
				this.onDeleteSelection?.({ taskId: this.selectedTaskTreeId });
			} else if (this.selectedTaskId !== undefined) {
				// An agent row names the assignment; the orchestrator maps it to its sub agent.
				this.onDeleteSelection?.({ assignmentId: this.selectedTaskId });
			} else if (this.selectedWorktreeId !== undefined) {
				this.onDeleteSelection?.({ worktreeId: this.selectedWorktreeId });
			}
		} else if (this.selectedWorktreeId !== undefined && kb.matches(data, "app.orchestrator.worktree.create")) {
			this.onCreateWorktree?.();
		} else if (this.selectedWorktreeId !== undefined && kb.matches(data, "app.orchestrator.worktree.integrate")) {
			this.runWorktreeAction("integrate");
		} else if (this.selectedWorktreeId !== undefined && kb.matches(data, "app.orchestrator.worktree.remove")) {
			this.runWorktreeAction("remove");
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
			if (row) this.selectRow(row);
			this.textSelection.press(event);
			return { handled: true, focus: true, capture: true, selectionCapture: true };
		}

		const pressed = this.pressedRow;
		this.pressedRow = undefined;
		const row = pressed ?? this.rowAt(event.y);
		const changed = row ? this.selectRow(row) : false;
		// Clicking a worktree row selects it and toggles its expansion, like the confirm key.
		if (row?.kind === "worktreeGroup" && row.worktreeId !== undefined) {
			this.toggleWorktreeExpansion(
				row.taskId === undefined ? row.worktreeId : taskWorktreeKey(row.taskId, row.worktreeId),
			);
		}
		// A task row matches the keyboard: its ▸/▾ glyph toggles like the expand and collapse keys, and
		// the rest of the row opens the lead like the confirm key. A task without a lead toggles.
		let opensLead = false;
		if (row?.kind === "task" && row.taskId !== undefined) {
			opensLead = row.leadAssignmentId !== undefined && event.x > TASK_GLYPH_LAST_COLUMN;
			if (!opensLead) this.toggleTaskExpansion(row.taskId);
		}
		// A row that opens another view hands the keyboard to that view, so the panel must not take
		// focus back after the click dispatched the action.
		const navigates =
			opensLead ||
			row?.kind === "main" ||
			row?.kind === "pending" ||
			(row?.kind === "agent" && row.taskId !== undefined);
		if (row?.kind === "main") this.onOpenMain?.();
		if (row?.kind === "pending") this.onOpenPending?.();
		if (opensLead && row?.leadAssignmentId) this.onOpenAgent?.(row.leadAssignmentId);
		if (row?.kind === "agent" && row.taskId) this.onOpenAgent?.(row.taskId);
		return {
			handled: true,
			...(navigates ? {} : { focus: true }),
			render: changed || row?.kind === "worktreeGroup" || row?.kind === "task",
		};
	}

	private currentMetrics(): OrchestratorPanelMetrics | undefined {
		return this.metrics;
	}

	private setMainSelected(): void {
		this.clearSelection();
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
		const rows = this.selectionRows();
		const index = this.rowIndexAtLine(rows, Math.floor(y) + Math.max(0, Math.trunc(this.rowsView.scrollTop)));
		const row = index === undefined ? undefined : rows[index];
		return row?.kind === "empty" ? undefined : row;
	}

	private selectRow(row: OrchestratorPanelRow): boolean {
		if (row.kind === "main") {
			if (this.mainSelected) return false;
			this.setMainSelected();
			return true;
		}
		if (row.kind === "pending") {
			if (this.pendingSelected) return false;
			this.clearSelection();
			this.pendingSelected = true;
			this.selectionChanged();
			return true;
		}
		if (row.kind === "task") {
			if (row.taskId === undefined) return false;
			if (this.selectedTaskTreeId === row.taskId) return false;
			this.clearSelection();
			this.selectedTaskTreeId = row.taskId;
			this.selectionChanged();
			return true;
		}
		if (row.kind === "worktreeGroup") {
			if (row.worktreeId === undefined) return false;
			// Selection never changes expansion; the click handler toggles it separately.
			if (this.selectedWorktreeId === row.worktreeId && this.selectedWorktreeTaskId === row.taskId) return false;
			this.clearSelection();
			this.selectedWorktreeId = row.worktreeId;
			this.selectedWorktreeTaskId = row.taskId;
			this.selectionChanged();
			return true;
		}
		// Todo rows carry their parent taskId, so clicking one selects the agent without opening it.
		if (row.agentIndex === undefined || row.taskId === undefined) return false;
		if (row.taskId === this.selectedTaskId && this.selectedWorktreeId === undefined) return false;
		this.clearSelection();
		this.selectedTaskId = row.taskId;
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
		for (const row of this.selectionRows()) {
			if (row.kind === "agent" && row.status) {
				lines.push(...this.renderAgentRow(row, row.status, lineWidth));
				continue;
			}
			if (row.kind === "main" || row.kind === "pending") {
				lines.push(...this.renderMainRow(row, lineWidth));
				continue;
			}
			if (row.kind === "task" && row.costSuffix && row.costOver) {
				// Over-threshold cost reads red at the end of the row; a wrapped continuation line that
				// does not carry the suffix keeps the plain color, like the badge branch below.
				for (const line of wrapRowText(row, lineWidth)) {
					const styled = line.endsWith(row.costSuffix)
						? `${theme.fg("text", line.slice(0, line.length - row.costSuffix.length))}${theme.fg("error", row.costSuffix)}`
						: theme.fg("text", line);
					lines.push(row.selected && this._focused ? theme.bg("selectedBg", styled) : styled);
				}
				continue;
			}
			if (row.kind === "worktreeGroup") {
				for (const line of wrapRowText(row, lineWidth)) {
					// The badge is a distinct span at the end of the header: the label keeps the header
					// accent while the count reads as healthy active work.
					const badge = row.badge;
					const badgeIndex = badge !== undefined && line.endsWith(badge) ? line.length - badge.length : -1;
					const styled =
						badgeIndex > 0
							? `${theme.fg("accent", line.slice(0, badgeIndex))}${theme.fg("success", line.slice(badgeIndex))}`
							: theme.fg("accent", line);
					lines.push(row.selected && this._focused ? theme.bg("selectedBg", styled) : styled);
				}
				continue;
			}
			if (row.kind === "task") {
				for (const line of wrapRowText(row, lineWidth)) {
					const styled = theme.fg("text", line);
					lines.push(row.selected && this._focused ? theme.bg("selectedBg", styled) : styled);
				}
				continue;
			}
			const color: ThemeColor =
				row.kind === "empty" ? "muted" : row.kind === "todo" ? "dim" : row.kind === "health" ? "warning" : "text";
			for (const line of wrapRowText(row, lineWidth)) lines.push(theme.fg(color, line));
		}
		this.sourceRows = lines;
		return this.textSelection.range ? this.textSelection.highlightLines(lines, 0) : lines;
	}

	private renderMainRow(row: OrchestratorPanelRow, width: number): string[] {
		const color: ThemeColor = row.selected ? "accent" : "text";
		return wrapRowText(row, width).map((line) => {
			// The pending row's attention count stands out from the count of decisions itself.
			const badge = row.badge;
			const text =
				badge !== undefined && line.endsWith(badge)
					? `${theme.fg(color, line.slice(0, line.length - badge.length))}${theme.fg("warning", badge)}`
					: theme.fg(color, line);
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
