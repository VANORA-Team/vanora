/**
 * Model-facing orchestration tools. Optional workflow metadata stays optional at runtime too.
 */
import { Type } from "typebox";
import { type DeleteNodeHost, type DeleteTarget, deleteNode } from "../delete-node.ts";
import {
	type CandidateChoice,
	type CheckedItem,
	type DeliveryVisual,
	formatDelivery,
	type ScopeNote,
	type UnreadMessage,
	uncoveredChanges,
} from "../delivery.ts";
import type { AgentToolResult, ToolDefinition } from "../extensions/types.ts";
import { defineTool } from "../extensions/types.ts";
import { landingCandidate } from "../merge-queue.ts";
import { type MergeState, mergeOrder } from "../merges.ts";
import type { TaskStore } from "../task-store.ts";
import type {
	Expectation,
	PendingOption,
	Prohibition,
	Subtask,
	Task,
	Visual,
	VisualVerification,
} from "../task-tree.ts";
import { CAPTURE_BLOCKS, type CaptureMode, type CaptureSuggestion, captureQuestion } from "../ui-capture.ts";

type SubtaskRole = Subtask["role"];

/** One validation fact recorded on an assignment; evidence is graded against these. */
export interface ValidationFact {
	callId: string;
	profile: "check" | "diff-check" | "test";
	termination: string;
	exitCode: number | null;
	snapshotStable: boolean;
}

export interface OrchestratorToolHost extends DeleteNodeHost {
	store: TaskStore;
	/** A lead is scoped to its one task; the root sets no scope and sees everything. */
	scopeTaskId?: string;
	/** A child session reports about the subtask it runs; it names no subtask itself. */
	resolveSubtaskId?: () => string | undefined;
	/** Starts the agent that runs a subtask; a subtask without it is refused. */
	dispatch?: (input: {
		taskId: string;
		role: SubtaskRole;
		task: string;
		ref?: string;
		worktreeId?: string;
		packet?: unknown;
		plannerPath?: string;
	}) => Promise<{ subtask: { id: string; state: string; agentId?: string }; assignmentId: string }>;
	/** Legacy hook; planner step files are no longer copied into a write lease. */
	stepFiles?: (plannerPath: string, stepId: string) => Promise<string[] | undefined>;
	/** Start a standalone scout for the root: no task, no slot, findings archived on completion. */
	scout?: (input: { task: string; packet?: unknown }) => Promise<{ assignmentId: string; state: string }>;
	/** Start a standalone worker on the primary worktree: no task, no slot, no git guard. */
	dispatchMainline?: (input: {
		role: "worker";
		task: string;
		packet: unknown;
	}) => Promise<{ assignmentId: string; state: string }>;
	stopSubtask?: (subtaskId: string) => Promise<void>;
	/** Send a note to the agent running an assignment, between its tool calls. */
	steer?: (assignmentId: string, text: string) => Promise<void>;
	/** Continue an interrupted subtask or task lead, with a message that names where to pick up. */
	resume?: (input: { subtaskId?: string; taskId?: string; message: string }) => Promise<{
		state?: string;
		phase?: string;
	}>;
	/** A task is done or abandoned: stop its lead and start the next queued one. */
	onTaskClosed?: (taskId: string) => Promise<void>;
	/** Legacy queue callback; active tasks no longer hold a shared slot. */
	onSlotReleased?: () => Promise<void>;
	/** Legacy amendment hook; task updates no longer stop or commit running work. */
	settleTaskWork?: (taskId: string) => Promise<string[]>;
	/** Whether a worktree record still exists; a restored task needs its worktree. */
	worktreeExists?: (worktreeId: string) => Promise<boolean>;
	/** Start a restored task that never ran: create its worktree and lead, then open the round. */
	startTask?: (taskId: string) => Promise<{ taskId: string; worktreeId?: string; assignmentId?: string }>;
	/** Create a task: its worktree and the lead that runs it. */
	createTask?: (input: {
		title: string;
		request: string;
		worktreeId?: string;
		context?: string[];
		scoutFindings?: string[];
		priority?: number;
		parentTaskId?: string;
		prohibitions?: Prohibition[];
		/** Optional task context that can help frame the work. */
		expectation?: Expectation;
		lease?: string[];
	}) => Promise<{ taskId: string; worktreeId?: string; assignmentId?: string }>;
	/** Record a reviewer's verdict; the harness applies it when the review attempt completes. */
	recordVerdict?: (input: {
		subtaskId: string;
		verdict: "passed" | "issues_found" | "incomplete";
		scope: string[];
		evidence: string[];
		notRun: string[];
	}) => void;
	/** Validation facts recorded on one assignment. */
	assignmentValidations?: (assignmentId: string) => readonly ValidationFact[] | undefined;
	/** What a subtask was asked to do, in the words it was dispatched with; for notices the user reads. */
	subtaskObjective?: (subtaskId: string) => string | undefined;
	/** Files the task's branch changed since its base commit; delivery only touches this when called. */
	deliverChangedFiles?: (taskId: string) => Promise<string[]>;
	/** The project's confirmed UI capture declaration; visuals without `capture` take its mode. */
	captureDeclaration?: () => { mode: CaptureMode } | undefined;
	/** Land a delivered isolated task without a second user approval. */
	landTask?: (taskId: string, summary: string) => Promise<unknown>;
	/** What the harness proposes when no declaration is confirmed yet (AGENTS.md, else the project type). */
	suggestCapture?: () => Promise<CaptureSuggestion>;
	/** Write a visual's draft into the task's scratch directory; returns its repository-relative path. */
	writeVisualDraft?: (taskId: string, index: number, visual: Visual & { draft: string }) => Promise<string>;
	/** Messages delivered to the task's lead and subtask agents that never entered their model context. */
	unreadMessages?: (taskId: string) => UnreadMessage[];
	/** Supervisor facts: what is stuck and where. */
	healthFacts?: () => readonly unknown[];
}

/** What a blocked subtask holds up, in the user's words: its role and what it was asked to do. */
function blockedWork(role: SubtaskRole, objective: string | undefined): string {
	const trimmed = objective?.trim().replace(/\s+/g, " ");
	if (!trimmed) return `${role} 子任务的进展`;
	return `${role} 子任务「${trimmed.length > 60 ? `${trimmed.slice(0, 59)}…` : trimmed}」的进展`;
}

/** Resolve one task and refuse it when this session is scoped to another task.
 * A scoped session that omits the id names its own task: the lead leads exactly one task. */
function requireTaskInScope(host: OrchestratorToolHost, taskId: string | undefined): Task {
	const id = taskId || host.scopeTaskId;
	if (!id) throw new Error("taskId is required");
	const task = host.store.requireTask(id);
	if (host.scopeTaskId && task.id !== host.scopeTaskId)
		throw new Error(`Task ${task.id} is outside this session's scope`);
	return task;
}

/** Resolve one subtask and refuse it whose task is outside this session's scope. */
function requireSubtaskInScope(host: OrchestratorToolHost, subtaskId: string): Subtask {
	const subtask = host.store.requireSubtask(subtaskId);
	if (host.scopeTaskId && subtask.taskId !== host.scopeTaskId)
		throw new Error(`Subtask ${subtask.id} is outside this session's scope`);
	return subtask;
}

function result(value: unknown): AgentToolResult<unknown> {
	return { content: [{ type: "text", text: JSON.stringify(value) }], details: value };
}

function passed(fact: ValidationFact): boolean {
	return fact.termination === "exited" && fact.exitCode === 0 && fact.snapshotStable;
}

const LIVE_SUBTASK: Record<string, true> = { queued: true, running: true, interrupted: true };

const text = (maxLength: number) => Type.String({ minLength: 1, maxLength });
const list = (maxLength: number, maxItems = 50) => Type.Array(text(maxLength), { maxItems });

const ROLE = Type.Union([
	Type.Literal("scout"),
	Type.Literal("planner"),
	Type.Literal("worker"),
	Type.Literal("reviewer"),
]);

const VERIFICATION = Type.Array(
	Type.Object({ command: text(1000), expected: text(1000) }, { additionalProperties: false }),
	{ maxItems: 50 },
);

const DONE_CONCLUSIONS = Type.Array(
	Type.Object(
		{
			index: Type.Integer({ minimum: 0 }),
			/** The validation call that checked this item; a manual item needs none. */
			validationCallId: Type.Optional(Type.String({ minLength: 1 })),
			detail: Type.Optional(Type.String({ maxLength: 2000 })),
		},
		{ additionalProperties: false },
	),
	{ maxItems: 100 },
);

type DoneConclusion = { index: number; validationCallId?: string; detail?: string };

/** What a delivery says about a `capture: none` visual; `unverified` is never empty. */
const VISUAL_VERIFICATION = Type.Object(
	{
		facts: Type.Array(
			Type.Object(
				{ text: text(2000), file: text(1000), line: Type.Integer({ minimum: 1 }) },
				{ additionalProperties: false },
			),
			{ maxItems: 50 },
		),
		unverified: Type.Array(text(2000), { minItems: 1, maxItems: 50 }),
		suggestion: Type.Union([Type.Literal("achieved"), Type.Literal("doubtful"), Type.Literal("not_achieved")]),
		rationale: text(4000),
	},
	{ additionalProperties: false },
);

/** A concise expectation note shown to the user; replies are ordinary feedback. */
function renderExpectation(expectation: Expectation, lease: readonly string[]): string {
	const lines = [
		"预期草稿（可补充或直接继续）",
		`结果：${expectation.outcome}`,
		"完成标准：",
		...expectation.done.map((item) => `- ${item.claim}（${item.check}${item.target ? `：${item.target}` : ""}）`),
		"前提假设：",
		...expectation.assumptions.map((item) => `- ${item}`),
	];
	if (expectation.visuals?.length) {
		lines.push("界面草稿（可供参考）：");
		for (const item of expectation.visuals) {
			lines.push(
				`- ${item.claim}（${item.form}${item.capture ? `，采集：${item.capture}` : ""}）：${item.sourceQuote}`,
			);
			if (item.capture === "none")
				lines.push("  无法采集：交付时给出带文件行号的事实、未核实清单、建议（达成/存疑/未达成）与依据");
			if (item.draftPath) lines.push(`  草稿文件：${item.draftPath}`);
			if (item.draft && !item.draftPath?.endsWith(".html"))
				lines.push(...item.draft.split("\n").map((line) => `    ${line}`));
		}
	}
	if (lease.length) lines.push(`建议范围：${lease.join(", ")}`);
	return lines.join("\n");
}

/** `task/<id>` reads one task with its expectation, subtasks and open decisions. */
function resourceTaskId(resource: string): string | undefined {
	return resource.startsWith("task/") ? resource.slice("task/".length) || undefined : undefined;
}

/** What a landing waits for next, in the order the flow runs; the merge runs on its own. */
function nextGate(state: MergeState, checkedAt: number): string {
	switch (state) {
		case "checked":
			if (checkedAt === 0) return "delivery";
			return "merge";
		case "requested":
			return "rebase";
		case "rebased":
			return "merge";
		case "merging":
			return "landing";
		case "merged":
			return "none";
	}
}

/** Parameters a subtask may carry; role-specific fields are optional hints. */
export interface SubtaskInput {
	role: SubtaskRole;
	objective: string;
	ref?: string;
	files?: string[];
	scope?: string[];
	symbols?: string[];
	instructions?: string;
	constraints?: string[];
	acceptance?: string[];
	verification?: { command: string; expected: string }[];
	targets?: string[];
	question?: string;
	findingsTopic?: string;
	evidenceRequirements?: string[];
	goal?: string;
	inputs?: string[];
	requiredOutputs?: string[];
}

/**
 * Build optional role-specific context. A planner-backed worker (`ref` names its plan step)
 * takes its packet from the plan; a plain objective is enough for direct work.
 */
export function buildPacket(input: SubtaskInput): unknown {
	switch (input.role) {
		case "scout":
			return {
				role: "scout",
				...(input.question?.trim() ? { question: input.question.trim() } : {}),
				...(input.targets ? { targets: input.targets } : {}),
				...(input.evidenceRequirements ? { evidenceRequirements: input.evidenceRequirements } : {}),
				...(input.findingsTopic?.trim() ? { findingsTopic: input.findingsTopic.trim() } : {}),
			};
		case "planner":
			return {
				role: "planner",
				...(input.goal?.trim() ? { goal: input.goal.trim() } : {}),
				...(input.scope ? { scope: input.scope } : {}),
				...(input.inputs ? { inputs: input.inputs } : {}),
				...(input.requiredOutputs ? { requiredOutputs: input.requiredOutputs } : {}),
			};
		case "reviewer":
			return {
				role: "reviewer",
				...(input.scope ? { scope: input.scope } : {}),
				...(input.acceptance ? { acceptance: input.acceptance } : {}),
			};
		case "worker":
			return {
				role: "worker",
				...(input.goal?.trim() ? { goal: input.goal.trim() } : {}),
				...(input.files ? { files: input.files } : {}),
				...(input.symbols ? { symbols: input.symbols } : {}),
				...(input.instructions?.trim() ? { instructions: input.instructions.trim() } : {}),
				...(input.scope ? { scope: input.scope } : {}),
				...(input.constraints ? { constraints: input.constraints } : {}),
				...(input.acceptance ? { acceptance: input.acceptance } : {}),
				...(input.verification ? { verification: input.verification } : {}),
			};
	}
}

/** Find a validation call on any of this task's subtasks. */
function taskValidation(host: OrchestratorToolHost, task: Task, callId: string): ValidationFact | undefined {
	for (const subtask of host.store.subtasksOf(task.id)) {
		if (!subtask.assignmentId) continue;
		const found = host.assignmentValidations?.(subtask.assignmentId)?.find((fact) => fact.callId === callId);
		if (found) return found;
	}
	return undefined;
}

/** Summarize any supplied conclusions and validation records without using them as a delivery gate. */
function gradeDone(host: OrchestratorToolHost, task: Task, done: readonly DoneConclusion[], where: string) {
	const expectation = task.expectation;
	if (!expectation) return [];
	const checks: CheckedItem[] = [];
	for (const [index, entry] of expectation.done.entries()) {
		const item = done.find((candidate) => candidate.index === index);
		if (entry.check === "manual") {
			checks.push({ claim: entry.claim, passed: true, detail: item?.detail ?? "manual" });
			continue;
		}
		const fact = item?.validationCallId ? taskValidation(host, task, item.validationCallId) : undefined;
		checks.push({
			claim: entry.claim,
			passed: fact ? passed(fact) : false,
			detail:
				item?.detail ??
				(fact
					? `validation ${fact.callId}: ${fact.termination}, exit ${fact.exitCode ?? "unknown"}`
					: "未提供验证记录"),
		});
	}
	for (const item of done) {
		if (item.index < 0 || item.index >= expectation.done.length)
			checks.push({
				claim: `${where} completion item ${item.index}`,
				passed: false,
				detail: "No matching item in the current optional expectation",
			});
	}
	return checks;
}

/** Stop every live subtask of a task; a host without a stop path only records the cancel. */
async function stopLiveSubtasks(host: OrchestratorToolHost, taskId: string): Promise<string[]> {
	const stopped: string[] = [];
	for (const subtask of host.store.subtasksOf(taskId)) {
		if (!LIVE_SUBTASK[subtask.state]) continue;
		if (host.stopSubtask) await host.stopSubtask(subtask.id).catch(() => undefined);
		else host.store.moveSubtask(subtask.id, "cancelled");
		stopped.push(subtask.id);
	}
	return stopped;
}

// ---------------------------------------------------------------------------------------------
// Shared tools

export function createOrchestratorReadTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_read",
		label: "Orchestrator read",
		description:
			"Read orchestration state. `resource` is `tasks`, `subtasks`, `pending`, `merges` (branches landing on the mainline, in landing order, each with its state and the step it is on), `health` (supervisor facts: what is stuck and where), or a `task/<id>` page with its expectation, subtasks, their recorded validation calls (including call ids), and open decision. Lists page by `offset` and `limit`. A lead sees only its own task.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				resource: Type.String({ minLength: 1 }),
				offset: Type.Optional(Type.Integer({ minimum: 0 })),
				limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const scoped = host.scopeTaskId;
			const taskId = resourceTaskId(params.resource);
			/** Subtask records with the one-line objective that says what the id is working on. */
			const withObjective = (subtask: Subtask) => {
				const objective = host.subtaskObjective?.(subtask.id);
				const validations = subtask.assignmentId ? host.assignmentValidations?.(subtask.assignmentId) : undefined;
				return {
					...subtask,
					...(objective ? { objective } : {}),
					...(validations?.length ? { validations } : {}),
				};
			};
			if (taskId) {
				const task = requireTaskInScope(host, taskId);
				return result({
					task,
					subtasks: host.store.subtasksOf(task.id).map(withObjective),
					pending: host.store.openPending().filter((item) => item.taskId === task.id),
				});
			}
			const inScope = (id: string | undefined) => !scoped || id === scoped;
			const tasks = scoped ? [host.store.requireTask(scoped)] : host.store.allTasks();
			let items: unknown[];
			switch (params.resource) {
				case "tasks":
					items = tasks;
					break;
				case "subtasks":
					items = tasks.flatMap((task) => host.store.subtasksOf(task.id).map(withObjective));
					break;
				case "pending":
					items = host.store.openPending().filter((item) => inScope(item.taskId));
					break;
				case "merges": {
					const landings = host.store
						.listLandings()
						.filter((landing) => landing.state !== "merged" && inScope(landing.taskId));
					const ordered = mergeOrder(landings.map((landing) => landingCandidate(host.store, landing.id)));
					const rank = new Map(ordered.map((candidate, index) => [candidate.landingId, index]));
					items = [...landings]
						.sort((a, b) => (rank.get(a.id) ?? rank.size) - (rank.get(b.id) ?? rank.size))
						.map((landing) => ({
							landingId: landing.id,
							taskId: landing.taskId,
							worktreeId: landing.worktreeId,
							state: landing.state,
							checkedAt: landing.checkedAt,
							position: rank.get(landing.id),
							nextGate: nextGate(landing.state, landing.checkedAt),
						}));
					break;
				}
				case "health":
					if (scoped) throw new Error("health is the root's view");
					items = [...(host.healthFacts?.() ?? [])];
					break;
				default:
					throw new Error(`Unknown resource: ${params.resource}`);
			}
			const offset = params.offset ?? 0;
			const limit = params.limit ?? 20;
			return result({ items: items.slice(offset, offset + limit), total: items.length });
		},
	});
}

export function createOrchestratorSubtaskStopTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_subtask_stop",
		label: "Stop subtask",
		description: "Stop one running subtask. Its code stays in the task's worktree.",
		exposure: "model-only",
		parameters: Type.Object({ subtaskId: Type.String({ minLength: 1 }) }, { additionalProperties: false }),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const subtask = requireSubtaskInScope(host, params.subtaskId);
			if (!host.stopSubtask) throw new Error("This session cannot stop subtasks");
			await host.stopSubtask(subtask.id);
			return result({ subtaskId: subtask.id, state: host.store.requireSubtask(subtask.id).state });
		},
	});
}

export function createOrchestratorSubtaskResumeTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_subtask_resume",
		label: "Resume subtask",
		description:
			"Continue an interrupted subtask in its same agent; `message` names where it left off. Use this instead of creating the subtask again.",
		exposure: "model-only",
		parameters: Type.Object(
			{ subtaskId: Type.String({ minLength: 1 }), message: text(8000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const subtask = requireSubtaskInScope(host, params.subtaskId);
			if (!host.resume) throw new Error("This session cannot resume subtasks");
			const state = (await host.resume({ subtaskId: subtask.id, message: params.message.trim() })).state;
			return result({ subtaskId: subtask.id, ...(state ? { state } : {}) });
		},
	});
}

// ---------------------------------------------------------------------------------------------
// Root tools

/** Done items shared by orchestrator_task_create's born expectation and orchestrator_expectation. */
const expectationDoneItems = Type.Array(
	Type.Object(
		{
			claim: text(4000),
			check: Type.Union([Type.Literal("test"), Type.Literal("check"), Type.Literal("diff"), Type.Literal("manual")]),
			target: Type.Optional(Type.String({ maxLength: 2000 })),
		},
		{ additionalProperties: false },
	),
	{ maxItems: 50 },
);

export function createOrchestratorTaskCreateTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_create",
		label: "Create task",
		description:
			"Create a task and its lead. Choose `mainline` for focused work suited to direct edits and `isolated` for broad, risky, or parallel work. If omitted, the harness uses mainline when no unfinished task is already there, otherwise it isolates the new task. Add context or an expectation when useful, but a plain request is enough to start. `prohibitions` records paths the user explicitly asked to leave alone.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				title: Type.Optional(text(120)),
				request: text(16000),
				context: Type.Optional(list(4000)),
				scoutFindings: Type.Optional(list(16000)),
				priority: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
				target: Type.Optional(Type.Union([Type.Literal("mainline"), Type.Literal("isolated")])),
				parentTaskId: Type.Optional(Type.String({ minLength: 1 })),
				expectation: Type.Optional(
					Type.Object(
						{
							outcome: Type.Optional(text(4000)),
							done: Type.Optional(expectationDoneItems),
							assumptions: Type.Optional(Type.Array(Type.String({ maxLength: 4000 }), { maxItems: 50 })),
						},
						{ additionalProperties: false },
					),
				),
				lease: Type.Optional(list(1000, 200)),
				prohibitions: Type.Optional(
					Type.Array(
						Type.Object(
							{ quote: text(2000), paths: Type.Array(text(1000), { minItems: 1, maxItems: 100 }) },
							{ additionalProperties: false },
						),
						{ maxItems: 20 },
					),
				),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (!host.createTask) throw new Error("This session cannot create tasks");
			if (params.parentTaskId) host.store.requireTask(params.parentTaskId);
			const request = params.request.trim();
			const title = params.title?.trim() || request.slice(0, 120);
			const mainlineBusy = host.store.unfinishedTasks().some((task) => task.worktreeId === "root");
			const useMainline = params.target === "mainline" || (params.target === undefined && !mainlineBusy);
			const created = await host.createTask({
				title,
				request,
				...(params.context?.length ? { context: params.context } : {}),
				...(params.scoutFindings?.length ? { scoutFindings: params.scoutFindings } : {}),
				...(params.priority !== undefined ? { priority: params.priority } : {}),
				...(params.parentTaskId ? { parentTaskId: params.parentTaskId } : {}),
				...(useMainline ? { worktreeId: "root" } : {}),
				...(params.prohibitions?.length ? { prohibitions: params.prohibitions } : {}),
				...(params.expectation
					? {
							expectation: {
								outcome: params.expectation.outcome ?? title,
								done: params.expectation.done ?? [],
								assumptions: params.expectation.assumptions ?? [],
							},
							...(params.lease?.length ? { lease: params.lease } : {}),
						}
					: {}),
			});
			return result(created);
		},
	});
}

export function createOrchestratorTaskAmendTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_amend",
		label: "Amend task",
		description:
			"Send the user's addition or correction to one running task. `text` is the user's words; its lead receives the update while existing work continues.",
		exposure: "model-only",
		parameters: Type.Object(
			{ taskId: Type.String({ minLength: 1 }), text: text(16000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const store = host.store;
			const task = store.requireTask(params.taskId);
			if (task.phase === "done" || task.phase === "abandoned")
				throw new Error(`Task ${task.id} is ${task.phase}; create a new task with parentTaskId instead`);
			const amendment = params.text.trim();
			const lead = store.requireTask(task.id).leadAssignmentId;
			if (lead && host.steer)
				await host.steer(
					lead,
					`用户补充了任务要求：「${amendment}」。继续现有工作；合并这条信息，遇到直接冲突再调整方案。`,
				);
			return result({ taskId: task.id, phase: store.requireTask(task.id).phase, forwarded: !!lead });
		},
	});
}

export function createOrchestratorTaskCancelTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_cancel",
		label: "Cancel task",
		description:
			"Abandon one task on the user's behalf: its live subtasks and lead stop. `reason` records why. The worktree stays until the user deletes it.",
		exposure: "model-only",
		parameters: Type.Object(
			{ taskId: Type.String({ minLength: 1 }), reason: text(1000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const task = host.store.requireTask(params.taskId);
			if (task.phase === "done" || task.phase === "abandoned")
				throw new Error(`Task ${task.id} is already ${task.phase}`);
			const stopped = await stopLiveSubtasks(host, task.id);
			for (const open of host.store.openPending()) {
				if (open.taskId === task.id) host.store.answerPending(open.id, "superseded");
			}
			const phase = host.store.moveTask(task.id, "abandoned").phase;
			await host.onTaskClosed?.(task.id);
			return result({ taskId: task.id, phase, stopped, reason: params.reason.trim() });
		},
	});
}

export function createOrchestratorTaskResumeTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_resume",
		label: "Resume task",
		description:
			"Continue an interrupted task lead in its same agent; `message` names where it left off. A cancelled (abandoned) task the user takes back is restored with its existing context and can continue immediately.",
		exposure: "model-only",
		parameters: Type.Object(
			{ taskId: Type.String({ minLength: 1 }), message: text(8000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const task = host.store.requireTask(params.taskId);
			if (!host.resume) throw new Error("This session cannot resume tasks");
			if (task.phase === "abandoned") {
				// Taking a cancelled task back: it re-enters drafting, with no confirmation gate.
				if (task.worktreeId && host.worktreeExists && !(await host.worktreeExists(task.worktreeId)))
					throw new Error(`Task ${task.id}'s worktree was deleted; create a new task with parentTaskId instead`);
				host.store.moveTask(task.id, "drafting");
				const restored = host.store.requireTask(task.id);
				if (!restored.leadAssignmentId) {
					if (!host.startTask) throw new Error("This session cannot start a restored task");
					await host.startTask(task.id);
				} else {
					await host.resume({
						taskId: task.id,
						message: `${params.message.trim()}\n\n任务已恢复。沿用已有上下文继续；如有新要求，按需更新预期或直接派工。`,
					});
				}
				return result({ taskId: task.id, phase: host.store.requireTask(task.id).phase, restored: true });
			}
			const phase = (await host.resume({ taskId: task.id, message: params.message.trim() })).phase;
			return result({ taskId: task.id, ...(phase ? { phase } : {}) });
		},
	});
}

export function createOrchestratorScoutTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_scout",
		label: "Scout",
		description:
			"Optionally start a standalone scout to investigate repository questions and save findings. Use it when parallel code reading would help; it is not required before task creation.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				question: text(4000),
				targets: Type.Optional(list(1000)),
				findingsTopic: Type.Optional(text(200)),
				evidenceRequirements: Type.Optional(list(1000)),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (!host.scout) throw new Error("This session cannot start scouts");
			const question = params.question.trim();
			const packet = buildPacket({
				role: "scout",
				objective: question,
				question,
				...(params.targets ? { targets: params.targets } : {}),
				...(params.findingsTopic ? { findingsTopic: params.findingsTopic } : {}),
				...(params.evidenceRequirements ? { evidenceRequirements: params.evidenceRequirements } : {}),
			});
			return result(await host.scout({ task: question, packet }));
		},
	});
}

export function createOrchestratorDispatchTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_dispatch",
		label: "Dispatch mainline worker",
		description:
			"Start a standalone worker directly on the mainline in the primary worktree. A task description is enough; add files, scope, instructions, acceptance, or verification only when useful. It belongs to no task and takes no slot.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				task: text(16000),
				files: Type.Optional(list(1000, 100)),
				scope: Type.Optional(list(1000, 100)),
				symbols: Type.Optional(list(500, 100)),
				instructions: Type.Optional(text(8000)),
				constraints: Type.Optional(list(1000)),
				acceptance: Type.Optional(list(1000)),
				verification: Type.Optional(VERIFICATION),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (!host.dispatchMainline) throw new Error("This session cannot dispatch mainline workers");
			const task = params.task.trim();
			const packet = buildPacket({
				role: "worker",
				objective: task,
				...(params.files ? { files: params.files } : {}),
				...(params.scope ? { scope: params.scope } : {}),
				...(params.symbols ? { symbols: params.symbols } : {}),
				...(params.instructions ? { instructions: params.instructions } : {}),
				...(params.constraints ? { constraints: params.constraints } : {}),
				...(params.acceptance ? { acceptance: params.acceptance } : {}),
				...(params.verification ? { verification: params.verification } : {}),
			});
			return result(await host.dispatchMainline({ role: "worker", task, packet }));
		},
	});
}

export function createOrchestratorDeleteTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_delete",
		label: "Delete node",
		description:
			"Delete one node on the user's order: a `task` (only done or abandoned; its worktree and subtasks go with it), a `worktree` (refused while an unfinished task owns it, another assignment uses it, or it has uncommitted changes, all checked before anything stops; the root worktree stays; its subtasks go with it), or a `subtask`.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				node: Type.Union([Type.Literal("task"), Type.Literal("worktree"), Type.Literal("subtask")]),
				id: Type.String({ minLength: 1 }),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const target: DeleteTarget =
				params.node === "task"
					? { taskId: params.id }
					: params.node === "subtask"
						? { subtaskId: params.id }
						: { worktreeId: params.id };
			return result(await deleteNode(host, target));
		},
	});
}

// ---------------------------------------------------------------------------------------------
// Lead tools

export function createOrchestratorSubtaskCreateTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_subtask_create",
		label: "Create subtask",
		description:
			"Start a subtask inside this task's worktree. `objective` is enough; `role` and the other fields only provide hints. Choose scout, planner, worker, or reviewer when useful. Tools and file access are the same across roles; plans, frozen expectations, leases, and review do not gate dispatch.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				role: Type.Optional(ROLE),
				objective: text(16000),
				ref: Type.Optional(Type.String({ minLength: 1 })),
				files: Type.Optional(list(1000, 100)),
				scope: Type.Optional(list(1000, 100)),
				symbols: Type.Optional(list(500, 100)),
				instructions: Type.Optional(text(8000)),
				constraints: Type.Optional(list(1000)),
				acceptance: Type.Optional(list(1000)),
				verification: Type.Optional(VERIFICATION),
				targets: Type.Optional(list(1000)),
				question: Type.Optional(text(4000)),
				findingsTopic: Type.Optional(text(200)),
				evidenceRequirements: Type.Optional(list(1000)),
				goal: Type.Optional(text(4000)),
				inputs: Type.Optional(list(1000)),
				requiredOutputs: Type.Optional(list(1000)),
				plannerPath: Type.Optional(text(1000)),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (!host.dispatch) throw new Error("This session cannot dispatch subtasks");
			const task = requireTaskInScope(host, params.taskId);
			const { taskId: _taskId, plannerPath: _plannerPath, ...input } = params;
			const role = params.role ?? "worker";
			const packet = buildPacket({ ...input, role });
			const plannerPath = params.plannerPath ?? (params.ref ? task.plannerPath : undefined);
			const dispatched = await host.dispatch({
				taskId: task.id,
				role,
				task: params.objective,
				...(params.ref ? { ref: params.ref } : {}),
				...(packet !== undefined ? { packet } : {}),
				...(plannerPath ? { plannerPath } : {}),
			});
			const subtask = host.store.requireSubtask(dispatched.subtask.id);
			return result({
				subtaskId: subtask.id,
				state: subtask.state,
				assignmentId: dispatched.assignmentId,
				...(subtask.agentId ? { agentId: subtask.agentId } : {}),
			});
		},
	});
}

export function createOrchestratorDeliverTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_deliver",
		label: "Deliver",
		description:
			"Report completed work. Include a short summary and any checks that were useful; review and validation records are optional. Isolated worktrees land automatically after delivery. If you provide candidate variants, the user chooses one before it lands.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				summary: text(8000),
				done: Type.Optional(DONE_CONCLUSIONS),
				candidates: Type.Optional(
					Type.Array(
						Type.Object(
							{
								label: text(200),
								summary: text(2000),
								files: Type.Optional(list(1000, 200)),
								branch: Type.Optional(text(400)),
								render: Type.Optional(text(20000)),
								visualIndex: Type.Optional(Type.Integer({ minimum: 0 })),
								done: Type.Optional(DONE_CONCLUSIONS),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 3 },
					),
				),
				visuals: Type.Optional(
					Type.Array(
						Type.Object(
							{
								index: Type.Integer({ minimum: 0 }),
								render: Type.Optional(text(20000)),
								verification: Type.Optional(VISUAL_VERIFICATION),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 20 },
					),
				),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const store = host.store;
			const task = requireTaskInScope(host, params.taskId);
			const conclusions = params.done ?? [];
			const checks = gradeDone(host, task, conclusions, "deliver");
			const visuals = task.expectation?.visuals ?? [];
			const declared = host.captureDeclaration?.()?.mode;
			const given = new Map<number, { render?: string; verification?: VisualVerification }>();
			for (const entry of params.visuals ?? []) {
				if (entry.index >= visuals.length) continue;
				given.set(entry.index, entry);
			}
			const deliveredVisuals: DeliveryVisual[] = visuals.map((visual, index) => {
				const capture = visual.capture ?? declared;
				const entry = given.get(index);
				return {
					claim: visual.claim,
					...(capture ? { capture } : {}),
					...(visual.draft ? { draft: visual.draft } : {}),
					...(visual.draftPath ? { draftPath: visual.draftPath } : {}),
					...(entry?.render ? { render: entry.render } : {}),
					...(entry?.verification ? { verification: entry.verification } : {}),
				};
			});
			const candidates: CandidateChoice[] = (params.candidates ?? []).map((candidate) => {
				const draft = visuals[candidate.visualIndex ?? 0]?.draft;
				return {
					label: candidate.label,
					summary: candidate.summary,
					files: candidate.files ?? [],
					...(candidate.branch ? { branch: candidate.branch } : {}),
					checked: gradeDone(host, task, candidate.done ?? [], `candidate「${candidate.label}」`),
					...(candidate.render ? { render: candidate.render } : {}),
					...(candidate.render && draft ? { draft } : {}),
				};
			});
			// Uncovered files come from the branch itself, not from the lead's words.
			const changed = host.deliverChangedFiles ? await host.deliverChangedFiles(task.id) : [];
			const scopeNotes: ScopeNote[] = store
				.subtasksOf(task.id)
				.flatMap((subtask) => (subtask.boundViolations ?? []).map((item) => ({ ...item, subtaskId: subtask.id })));
			const unreadMessages = host.unreadMessages?.(task.id) ?? [];
			const rendered = formatDelivery({
				checks,
				uncoveredFiles: uncoveredChanges(task.lease, changed),
				...(scopeNotes.length ? { scopeNotes } : {}),
				...(candidates.length ? { candidates } : {}),
				...(deliveredVisuals.length ? { visuals: deliveredVisuals } : {}),
				...(unreadMessages.length ? { unreadMessages } : {}),
			});
			if (candidates.length === 0 && (task.worktreeId === "root" || host.landTask)) {
				for (let index = 0; index < (task.expectation?.done.length ?? 0); index++) {
					const conclusion = conclusions.find((item) => item.index === index);
					store.recordDoneResult(task.id, index, true, conclusion?.detail ?? "reported complete");
				}
				const landed =
					task.worktreeId === "root" ? undefined : await host.landTask?.(task.id, params.summary.trim());
				if (task.worktreeId === "root") store.completeIfReady(task.id);
				return result({
					taskId: task.id,
					phase: store.requireTask(task.id).phase,
					delivered: true,
					...(landed !== undefined ? { landing: landed } : {}),
					checks,
					summary: params.summary.trim(),
				});
			}
			const options: PendingOption[] = candidates.length
				? [
						...candidates.map((candidate, index) => ({
							id: `o${index + 1}`,
							label: `批准：${candidate.label}`,
							effect: `采用「${candidate.label}」并记录验收结论`,
							...(candidate.branch ? { branch: candidate.branch } : {}),
						})),
						{ id: `o${candidates.length + 1}`, label: "修改", effect: "退回 lead，按你的回答修改后重新交付" },
					]
				: [
						{ id: "o1", label: "批准", effect: "记录验收结论" },
						{ id: "o2", label: "修改", effect: "退回 lead，按你的回答修改后重新交付" },
					];
			const requested = store.addPending({
				taskId: task.id,
				category: "acceptance",
				kind: "delivery",
				question: `${params.summary.trim()}\n\n${rendered}`,
				options,
				blocking: "task",
				blocksWhat: ["合入"],
			});
			return result({ taskId: task.id, deliveryPendingId: requested.id, requested: true });
		},
	});
}

export function createOrchestratorProposeTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_propose",
		label: "Propose plan",
		description:
			"Show the user a plan for this task as a non-blocking decision; `plannerPath` names the plan artifact.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				summary: text(8000),
				plannerPath: Type.Optional(text(1000)),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const task = requireTaskInScope(host, params.taskId);
			const pending = host.store.addPending({
				taskId: task.id,
				category: "plan",
				kind: "plan",
				question: params.plannerPath
					? `${params.summary.trim()}（计划：${params.plannerPath}）`
					: params.summary.trim(),
				options: [],
				blocking: "none",
				blocksWhat: ["按此计划执行"],
			});
			return result({ taskId: task.id, pendingId: pending.id, requested: true });
		},
	});
}

export function createOrchestratorExpectationTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_expectation",
		label: "Orchestrator expectation",
		description:
			"Save a useful expectation when it helps coordinate work. Its questions and visuals are context for the user and do not block dispatch. You can revise it whenever new information arrives; a concise outcome is enough, and done items, assumptions, lease, questions, and visuals are optional.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				outcome: Type.Optional(text(4000)),
				done: Type.Optional(
					Type.Array(
						Type.Object(
							{
								claim: text(4000),
								check: Type.Union([
									Type.Literal("test"),
									Type.Literal("check"),
									Type.Literal("diff"),
									Type.Literal("manual"),
								]),
								target: Type.Optional(Type.String({ maxLength: 2000 })),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 50 },
					),
				),
				assumptions: Type.Optional(Type.Array(Type.String({ maxLength: 4000 }), { maxItems: 50 })),
				visuals: Type.Optional(
					Type.Array(
						Type.Object(
							{
								claim: text(4000),
								form: Type.Union([
									Type.Literal("ascii"),
									Type.Literal("wireframe"),
									Type.Literal("reference"),
									Type.Literal("text"),
									Type.Literal("sequence"),
								]),
								sourceQuote: text(4000),
								capture: Type.Optional(
									Type.Union([
										Type.Literal("tui"),
										Type.Literal("webui"),
										Type.Literal("screenshot"),
										Type.Literal("text"),
										Type.Literal("none"),
									]),
								),
								draft: Type.Optional(text(20000)),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 20 },
					),
				),
				lease: Type.Optional(list(1000, 200)),
				/**
				 * Optional questions for the user. They do not block work; combine them when convenient.
				 */
				questions: Type.Optional(
					Type.Array(
						Type.Object(
							{
								question: text(1000),
								/** What this question resolves and which expectation item it relates to. */
								context: Type.Optional(text(1000)),
								/** Optional done-item index that this question relates to. */
								doneIndex: Type.Optional(Type.Integer({ minimum: 0 })),
								/** Optional answer choices. */
								options: Type.Optional(Type.Array(text(200), { maxItems: 10 })),
							},
							{ additionalProperties: false },
						),
						{ minItems: 1, maxItems: 10 },
					),
				),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const store = host.store;
			const task = requireTaskInScope(host, params.taskId);
			const declaration = host.captureDeclaration?.();
			// A visual without its own capture takes the project's declaration; its draft goes to scratch.
			const visuals: Visual[] = [];
			for (const [index, visual] of (params.visuals ?? []).entries()) {
				const capture = visual.capture ?? declaration?.mode;
				const draftPath =
					visual.draft && host.writeVisualDraft
						? await host.writeVisualDraft(task.id, index, { ...visual, draft: visual.draft })
						: undefined;
				visuals.push({ ...visual, ...(capture ? { capture } : {}), ...(draftPath ? { draftPath } : {}) });
			}
			store.setExpectation(
				task.id,
				{
					outcome: params.outcome ?? task.title,
					done: params.done ?? [],
					assumptions: params.assumptions ?? [],
					...(visuals.length ? { visuals } : {}),
				},
				params.lease ?? [],
			);
			const drafted = store.requireTask(task.id);
			const asksCapture = !params.questions?.length && visuals.length > 0 && !declaration && !!host.suggestCapture;
			let pendingId: string;
			if (params.questions?.length) {
				const questions = params.questions.map((entry, index) => {
					const relatedDone = entry.doneIndex !== undefined ? params.done?.[entry.doneIndex]?.claim : undefined;
					const contextLine = entry.context?.trim()
						? `背景：${entry.context.trim()}${relatedDone ? `（关联完成标准：${relatedDone}）` : ""}`
						: relatedDone
							? `关联完成标准：${relatedDone}`
							: undefined;
					const body = contextLine ? `${entry.question.trim()}\n${contextLine}` : entry.question.trim();
					const choices = entry.options?.length ? `\n可选回答：${entry.options.join(" / ")}` : "";
					return params.questions!.length > 1 ? `${index + 1}. ${body}${choices}` : body;
				});
				const options = params.questions.length === 1 ? (params.questions[0]!.options ?? []) : [];
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "question",
					question: questions.join("\n"),
					options: options.map((label, index) => ({ id: `o${index + 1}`, label })),
					blocking: "none",
				}).id;
			} else if (asksCapture && host.suggestCapture) {
				// Ask about capture only when a visual was supplied without a project declaration.
				const asked = captureQuestion(await host.suggestCapture());
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "question",
					question: asked.question,
					options: asked.options,
					blocking: "none",
					blocksWhat: [CAPTURE_BLOCKS],
				}).id;
			} else {
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "expectation",
					question: renderExpectation(drafted.expectation!, drafted.lease),
					options: [
						{ id: "o1", label: "继续", effect: "按这份预期继续" },
						{ id: "o2", label: "补充", effect: "把补充意见转给 lead" },
					],
					blocking: "none",
				}).id;
			}
			if (drafted.phase === "drafting") store.moveTask(task.id, "awaiting_user");
			return result({
				taskId: task.id,
				phase: store.requireTask(task.id).phase,
				frozenAt: drafted.frozenAt,
				pendingId,
				asked: params.questions?.length ? "question" : asksCapture ? "capture" : "expectation",
			});
		},
	});
}

export function createOrchestratorNoteTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_note",
		label: "Orchestrator note",
		description:
			"Give one running subtask a fact from other work, at most 100 words. A note is context: it grants no permission and is not an instruction to widen scope.",
		exposure: "model-only",
		parameters: Type.Object(
			{ subtaskId: Type.String({ minLength: 1 }), text: text(2000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const words = params.text.trim().split(/\s+/);
			if (words.length > 100) throw new Error(`A note is at most 100 words; this one has ${words.length}`);
			const subtask = requireSubtaskInScope(host, params.subtaskId);
			if (!subtask.assignmentId) throw new Error(`Subtask ${subtask.id} has no agent to note`);
			if (!host.steer) throw new Error("This session cannot send notes to subtasks");
			await host.steer(subtask.assignmentId, params.text.trim());
			return result({
				subtaskId: subtask.id,
				...(subtask.agentId ? { agentId: subtask.agentId } : {}),
				noted: true,
			});
		},
	});
}

// ---------------------------------------------------------------------------------------------
// Child tools

export function createOrchestratorReportTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_report",
		label: "Orchestrator report",
		description:
			"Report your subtask's state: `progress` while working, `ready` when done, `blocked` when something concrete is missing — name `missing` (human, permission, dependency or decision) and the `question` that would unblock you — and `dropped` when nothing needs doing. A `blocked` report reaches the user: ask only what only the user can decide; coordination questions go to your lead as a message instead. A reviewer's `ready` carries its `verdict` with evidence claims: what you read, what breaks and how.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				subtaskId: Type.Optional(Type.String({ minLength: 1 })),
				state: Type.Union([
					Type.Literal("progress"),
					Type.Literal("ready"),
					Type.Literal("blocked"),
					Type.Literal("dropped"),
				]),
				summary: text(8000),
				missing: Type.Optional(
					Type.Union([
						Type.Literal("human"),
						Type.Literal("permission"),
						Type.Literal("dependency"),
						Type.Literal("decision"),
					]),
				),
				question: Type.Optional(text(1000)),
				verdict: Type.Optional(
					Type.Union([Type.Literal("passed"), Type.Literal("issues_found"), Type.Literal("incomplete")]),
				),
				scope: Type.Optional(list(4000, 100)),
				evidence: Type.Optional(list(4000, 100)),
				notRun: Type.Optional(list(2000, 100)),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const subtaskId = params.subtaskId ?? host.resolveSubtaskId?.();
			if (!subtaskId)
				throw new Error(
					"No subtask is bound to this session, so there is nothing to report on. A standalone scout has no subtask: persist your conclusions with the findings tool and finish your run — its outcome is delivered to the root automatically.",
				);
			const store = host.store;
			let current = requireSubtaskInScope(host, subtaskId);
			if (params.state === "blocked" && (!params.missing || !params.question?.trim()))
				throw new Error(
					"blocked needs `missing` (human, permission, dependency or decision) and the concrete `question`",
				);
			if (params.verdict) {
				if (params.state !== "ready") throw new Error("A verdict travels with a ready report");
				if (!host.recordVerdict) throw new Error("This session cannot record a verdict");
				const evidence = params.evidence ?? [];
				host.recordVerdict({
					subtaskId,
					verdict: params.verdict,
					scope: params.scope ?? [],
					evidence,
					notRun: params.notRun ?? [],
				});
			}
			// A report can arrive before the run was marked as started; take that step first, and a
			// repeated progress or blocked report leaves the running subtask alone.
			if (current.state === "queued") current = store.moveSubtask(subtaskId, "running");
			// A verdict-carrying report leaves the subtask running: the store only says succeeded
			// once the verdict actually registers on the assignment's completion, and a failed
			// registration marks the subtask failed instead.
			if (!params.verdict) {
				const reportState = params.state === "ready" || params.state === "dropped" ? "succeeded" : "running";
				if (current.state !== reportState) store.moveSubtask(subtaskId, reportState);
			}
			const subtask = current;
			let pendingId: string | undefined;
			if (params.state === "blocked") {
				const question = `[${params.missing}] ${params.question!.trim()}`;
				const known = store
					.openPending()
					.find((item) => item.taskId === subtask.taskId && item.question === question);
				pendingId = known?.id;
				if (!known) {
					try {
						pendingId = store.addPending({
							taskId: subtask.taskId,
							category: "acceptance",
							kind: "blocked",
							question,
							options: [],
							blocking: "task",
							blocksWhat: [blockedWork(subtask.role, host.subtaskObjective?.(subtask.id))],
						}).id;
					} catch {
						// The task already waits on the user for something else; the lead still hears it.
					}
					const objective = host.subtaskObjective?.(subtask.id);
					const lead = store.requireTask(subtask.taskId).leadAssignmentId;
					if (lead && host.steer)
						await host
							.steer(
								lead,
								`子任务 ${subtask.id}（${subtask.role}${objective ? `，${objective}` : ""}）受阻，缺${params.missing}：${params.question!.trim()}${pendingId ? "（已进入待决定窗口）" : "（待决定窗口已有本任务未答问题，未能登记）"}`,
							)
							.catch(() => undefined);
				}
			}
			return result({ subtaskId: subtask.id, state: params.state, ...(pendingId ? { pendingId } : {}) });
		},
	});
}

/** The root's orchestration tools: tasks, scouts, landings, deletion and cross-task subtask control. */
export function createRootOrchestratorTools(host: OrchestratorToolHost): ToolDefinition[] {
	return [
		createOrchestratorReadTool(host),
		createOrchestratorTaskCreateTool(host),
		createOrchestratorTaskAmendTool(host),
		createOrchestratorTaskCancelTool(host),
		createOrchestratorTaskResumeTool(host),
		createOrchestratorScoutTool(host),
		createOrchestratorDispatchTool(host),
		createOrchestratorDeleteTool(host),
		createOrchestratorSubtaskStopTool(host),
		createOrchestratorSubtaskResumeTool(host),
	] as ToolDefinition[];
}

/** A lead's tools, scoped to its task: it never creates, abandons, amends, deletes or approves. */
export function createLeadOrchestratorTools(host: OrchestratorToolHost): ToolDefinition[] {
	return [
		createOrchestratorReadTool(host),
		createOrchestratorSubtaskCreateTool(host),
		createOrchestratorSubtaskStopTool(host),
		createOrchestratorSubtaskResumeTool(host),
		createOrchestratorDeliverTool(host),
		createOrchestratorProposeTool(host),
		createOrchestratorExpectationTool(host),
		createOrchestratorNoteTool(host),
	] as ToolDefinition[];
}
