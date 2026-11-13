/**
 * The model-facing orchestration tools. Each tool does one thing with flat parameters; what a
 * role or state additionally requires is checked at run time with a clear refusal.
 */
import { Type } from "typebox";
import { type DeleteNodeHost, type DeleteTarget, deleteNode } from "../delete-node.ts";
import {
	type CandidateChoice,
	type CheckedItem,
	type DeliveryVisual,
	formatDelivery,
	type OutOfBoundsItem,
	type UnreadMessage,
	uncoveredChanges,
} from "../delivery.ts";
import type { AgentToolResult, ToolDefinition } from "../extensions/types.ts";
import { defineTool } from "../extensions/types.ts";
import { landingCandidate, raiseLandingApproval } from "../merge-queue.ts";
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
		claims?: string[];
	}) => Promise<{ subtask: { id: string; state: string; agentId?: string }; assignmentId: string }>;
	/** The files one plan step writes; a planner-backed worker leases exactly these. */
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
	/** A confirmed task went back to drafting: its slot frees for the queue head. */
	onSlotReleased?: () => Promise<void>;
	/**
	 * A started task's amendment keeps the task: its subtasks have already stopped, so wait for
	 * their runs to end and commit what they left in the worktree on the task branch. The lead
	 * keeps running. Returns what the caller has to hear, empty when all went through.
	 */
	settleTaskWork?: (taskId: string) => Promise<string[]>;
	/** Whether a worktree record still exists; a restored task needs its worktree. */
	worktreeExists?: (worktreeId: string) => Promise<boolean>;
	/** Start a restored task that never ran: create its worktree and lead, then open the round. */
	startTask?: (taskId: string) => Promise<{ taskId: string; worktreeId?: string; assignmentId?: string }>;
	/** Create a task: its worktree and the lead that runs it. */
	createTask?: (input: {
		title: string;
		request: string;
		context?: string[];
		scoutFindings?: string[];
		priority?: number;
		parentTaskId?: string;
		prohibitions?: Prohibition[];
		/** With the user-confirmed expectation the task is born frozen and never drafts. */
		expectation?: Expectation;
		lease?: string[];
	}) => Promise<{ taskId: string; worktreeId?: string; assignmentId?: string }>;
	/** Record a reviewer's verdict; the harness applies it when the review attempt completes. */
	recordVerdict?: (input: {
		subtaskId: string;
		verdict: "passed" | "issues_found" | "incomplete";
		scope: string[];
		evidence: { claim: string; validationCallId?: string }[];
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

/** The human-readable draft the user sees in the pending window; answering 确认 freezes it. */
function renderExpectation(expectation: Expectation, lease: readonly string[]): string {
	const lines = [
		"预期草稿（回答「确认」冻结；其他回答转给 lead 修改）",
		`结果：${expectation.outcome}`,
		"完成标准：",
		...expectation.done.map((item) => `- ${item.claim}（${item.check}${item.target ? `：${item.target}` : ""}）`),
		"前提假设：",
		...expectation.assumptions.map((item) => `- ${item}`),
	];
	if (expectation.visuals?.length) {
		lines.push("界面草稿（不符合也不阻塞，只供确认）：");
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
	if (lease.length) lines.push(`拟写入：${lease.join(", ")}`);
	return lines.join("\n");
}

/** `task/<id>` reads one task with its expectation, subtasks and open decisions. */
function resourceTaskId(resource: string): string | undefined {
	return resource.startsWith("task/") ? resource.slice("task/".length) || undefined : undefined;
}

/** What a landing waits for next, in the order the flow runs. */
function nextGate(state: MergeState, requestedAt: number | undefined, checkedAt: number): string {
	switch (state) {
		case "checked":
			if (checkedAt === 0) return "recheck";
			return requestedAt ? "landing_land" : "landing_request";
		case "requested":
			return "rebase";
		case "rebased":
			return "review";
		case "merging":
			return "landing";
		case "merged":
			return "none";
	}
}

/** Every parameter a subtask may carry; which ones are required depends on the role. */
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
 * The role-matched contract a lead derives. A planner-backed worker (`ref` names its plan step)
 * carries no packet: the step is its contract. A direct-implementation worker must spell out its
 * instructions, scope (the files it writes), acceptance and verification.
 */
export function buildPacket(input: SubtaskInput): unknown {
	const objective = input.objective.trim();
	switch (input.role) {
		case "scout":
			return {
				role: "scout",
				question: input.question?.trim() || objective,
				targets: input.targets?.length ? input.targets : [objective],
				evidenceRequirements: input.evidenceRequirements?.length
					? input.evidenceRequirements
					: ["cite concrete paths and what they show"],
				findingsTopic: input.findingsTopic?.trim() || objective.slice(0, 80),
				deliverable: "persistent_findings_with_concrete_evidence",
			};
		case "planner":
			return {
				role: "planner",
				goal: input.goal?.trim() || objective,
				scope: input.scope?.length ? input.scope : [objective],
				inputs: input.inputs?.length ? input.inputs : ["the task text"],
				requiredOutputs: input.requiredOutputs?.length ? input.requiredOutputs : ["decision-closed plan steps"],
			};
		case "reviewer":
			if (!input.ref) throw new Error("reviewer needs ref naming the reviewed subtask");
			return {
				role: "reviewer",
				reviewedAssignmentId: input.ref,
				target: objective,
				scope: input.scope?.length ? input.scope : [objective],
				acceptance: input.acceptance?.length ? input.acceptance : ["the attempt matches its packet"],
				evidenceRequirements: input.evidenceRequirements?.length
					? input.evidenceRequirements
					: ["cite the concrete result or validation evidence"],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
		case "worker": {
			if (input.ref) return undefined;
			const missing = [
				...(input.instructions?.trim() ? [] : ["instructions"]),
				...(input.scope?.length ? [] : ["scope (the files it writes)"]),
				...(input.acceptance?.length ? [] : ["acceptance"]),
				...(input.verification?.length ? [] : ["verification"]),
			];
			if (missing.length)
				throw new Error(`worker needs ref to a plan step, or a direct implementation with ${missing.join(", ")}`);
			return {
				role: "worker",
				goal: input.goal?.trim() || objective,
				files: input.files?.length ? input.files : input.scope,
				symbols: input.symbols ?? [],
				instructions: input.instructions!.trim(),
				scope: input.scope,
				constraints: input.constraints ?? [],
				acceptance: input.acceptance,
				verification: input.verification,
			};
		}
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

/**
 * Grade one set of done conclusions against the frozen expectation: every item needs one, and
 * each automatic item cites a passing validation call recorded on this task's subtasks.
 */
function gradeDone(host: OrchestratorToolHost, task: Task, done: readonly DoneConclusion[], where: string) {
	const expectation = task.expectation!;
	for (let goal = 0; goal < expectation.done.length; goal++) {
		if (!done.some((item) => item.index === goal))
			throw new Error(`${where} lacks a conclusion for done item ${goal}`);
	}
	const checks: CheckedItem[] = [];
	for (const item of done) {
		const entry = expectation.done[item.index];
		if (!entry) throw new Error(`${where} names done item ${item.index}, which the expectation does not have`);
		if (entry.check === "manual") {
			checks.push({ claim: entry.claim, passed: true, detail: item.detail ?? "manual，交付批准时由用户确认" });
			continue;
		}
		if (!item.validationCallId)
			throw new Error(
				`${where}: done item ${item.index}（${entry.claim}，${entry.check}）must cite a validationCallId`,
			);
		const fact = taskValidation(host, task, item.validationCallId);
		if (!fact) throw new Error(`${where}: validation call ${item.validationCallId} is not on this task's subtasks`);
		if (!passed(fact))
			throw new Error(
				`${where}: validation call ${fact.callId} did not pass: ${fact.termination}, exit ${fact.exitCode ?? "unknown"}, snapshot ${fact.snapshotStable ? "stable" : "unstable"}`,
			);
		checks.push({ claim: entry.claim, passed: true, detail: item.detail ?? `validation ${fact.callId}` });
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
			"Read orchestration state. `resource` is `tasks`, `subtasks`, `pending`, `merges` (branches waiting to land, in landing order, each with its state and next gate), `health` (supervisor facts: what is stuck and where), or a `task/<id>` page with its expectation, subtasks and open decision. Lists page by `offset` and `limit`. A lead sees only its own task.",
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
				return objective ? { ...subtask, objective } : subtask;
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
							nextGate: nextGate(landing.state, landing.requestedAt, landing.checkedAt),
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
	{ minItems: 1, maxItems: 50 },
);

export function createOrchestratorTaskCreateTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_create",
		label: "Create task",
		description:
			"Create one task and the lead that runs it in its own worktree. `request` is the user's own words for this task; `context` is what the user confirmed, `scoutFindings` what a scout already established. Use `parentTaskId` when this is a related but different request that continues another task's lineage. `prohibitions` carries only what the user explicitly forbade: each `quote` must be copied verbatim from `request`, and `paths` lists the files, directories (`dir/`) or globs it forbids touching; never add what you merely infer should stay untouched. When the user's request is already concrete, attach the full `expectation` they confirmed (outcome, done items, assumptions, optional lease): the task is born with a frozen expectation and its lead executes without another alignment round. Without it, the lead aligns the expectation with the user; past the five-task limit the task waits in the queue.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				title: text(120),
				request: text(16000),
				context: Type.Optional(list(4000)),
				scoutFindings: Type.Optional(list(16000)),
				priority: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
				parentTaskId: Type.Optional(Type.String({ minLength: 1 })),
				expectation: Type.Optional(
					Type.Object(
						{
							outcome: text(4000),
							done: expectationDoneItems,
							assumptions: Type.Array(Type.String({ maxLength: 4000 }), { minItems: 1, maxItems: 50 }),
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
			// Only the user's own words can forbid something; a quote not in them is the model's inference.
			for (const prohibition of params.prohibitions ?? []) {
				if (!request.includes(prohibition.quote))
					throw new Error(
						`Prohibition quote 「${prohibition.quote}」 is not verbatim in the request; quote the user's exact words or drop it`,
					);
			}
			const created = await host.createTask({
				title: params.title.trim(),
				request,
				...(params.context?.length ? { context: params.context } : {}),
				...(params.scoutFindings?.length ? { scoutFindings: params.scoutFindings } : {}),
				...(params.priority !== undefined ? { priority: params.priority } : {}),
				...(params.parentTaskId ? { parentTaskId: params.parentTaskId } : {}),
				...(params.prohibitions?.length ? { prohibitions: params.prohibitions } : {}),
				...(params.expectation
					? { expectation: params.expectation, ...(params.lease?.length ? { lease: params.lease } : {}) }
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
			"Route the user's addition or correction to one task's expectation; `text` is the user's words. The task keeps its identity, lead, branch and worktree: it pauses, its lead redrafts and asks only what is new or conflicting, and the user re-freezes. A started task's subtasks stop and their leftover work is committed to the task branch first.",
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
			const started =
				task.phase === "active" ||
				task.phase === "integrating" ||
				store.subtasksOf(task.id).some((subtask) => subtask.role === "worker" && subtask.assignmentId);
			let stopped: string[] = [];
			let notes: string[] = [];
			if (started) {
				// Everything the task's agents did stays on the task branch: subtasks stop and the
				// harness commits what they left before the lead re-enters the expectation round.
				if (!host.settleTaskWork) throw new Error("This session cannot amend a started task");
				stopped = await stopLiveSubtasks(host, task.id);
				notes = await host.settleTaskWork(task.id);
			}
			const heldSlot = task.phase === "ready" || started;
			if (task.phase !== "drafting") store.moveTask(task.id, "drafting");
			// The draft under confirmation is stale; answered questions stay as history.
			for (const open of store.openPending()) {
				if (open.taskId === task.id) store.answerPending(open.id, "superseded");
			}
			// A started task may carry graded conclusions from the old expectation round.
			store.clearDoneResults(task.id);
			if (heldSlot) await host.onSlotReleased?.();
			const answered = store.answeredPending(task.id).filter((item) => item.kind === "question");
			const lead = store.requireTask(task.id).leadAssignmentId;
			if (lead && host.steer)
				await host.steer(
					lead,
					[
						`用户追加/修正了预期：「${amendment}」`,
						stopped.length
							? "任务已停止派工，回到预期草拟；子任务停止前留在 worktree 的改动已提交到本任务分支，分支与工作区不变。"
							: "任务已暂停派工，回到预期草拟。",
						...(notes.length ? [`需要知悉：\n${notes.join("\n")}`] : []),
						answered.length
							? `已回答过的问题（不要重复问）：\n${answered.map((item) => `- ${item.question} → ${item.answer}`).join("\n")}`
							: "此前没有已回答的问题。",
						"只就新增项与冲突项提问，把所有问题合并进一次 orchestrator_expectation 的 questions 批次，然后重新提交预期草稿。",
					].join("\n"),
				);
			return result({
				taskId: task.id,
				phase: store.requireTask(task.id).phase,
				redrafting: true,
				...(stopped.length ? { stopped } : {}),
				...(notes.length ? { notes } : {}),
			});
		},
	});
}

export function createOrchestratorTaskCancelTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_task_cancel",
		label: "Cancel task",
		description:
			"Abandon one task on the user's behalf: its live subtasks and lead stop and its slot frees. `reason` records why. The worktree stays until the user deletes it.",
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
			"Continue an interrupted task lead in its same agent; `message` names where it left off. A cancelled (abandoned) task the user takes back is restored to drafting first and its lead reopens the expectation round.",
		exposure: "model-only",
		parameters: Type.Object(
			{ taskId: Type.String({ minLength: 1 }), message: text(8000) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const task = host.store.requireTask(params.taskId);
			if (!host.resume) throw new Error("This session cannot resume tasks");
			if (task.phase === "abandoned") {
				// Taking a cancelled task back: it re-enters drafting and re-freezes through the user.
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
						message: `${params.message.trim()}\n\n任务已从废弃撤回，回到预期草拟。与用户增量对齐预期（已回答过的问题不重复问），确认冻结后再派工。`,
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
			"Start a standalone scout for the root before tasks exist: it investigates `question` read-only and archives its findings. It belongs to no task and takes no slot.",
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
			"Start a standalone worker that works directly on the mainline in the primary worktree — the user's own checkout, under no git guard. Use it for mainline work the user asked for directly (small fixes, version bumps, cleanup); confirm in conversation what will change there before dispatching. It belongs to no task and takes no slot.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				task: text(16000),
				files: Type.Optional(list(1000, 100)),
				scope: list(1000, 100),
				symbols: Type.Optional(list(500, 100)),
				instructions: text(8000),
				constraints: Type.Optional(list(1000)),
				acceptance: list(1000),
				verification: VERIFICATION,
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
				scope: params.scope,
				...(params.symbols ? { symbols: params.symbols } : {}),
				instructions: params.instructions,
				...(params.constraints ? { constraints: params.constraints } : {}),
				acceptance: params.acceptance,
				verification: params.verification,
			});
			if (!packet) throw new Error("worker packet could not be built");
			return result(await host.dispatchMainline({ role: "worker", task, packet }));
		},
	});
}

export function createOrchestratorApproveTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_approve",
		label: "Approve landing",
		description:
			"Ask the user to approve a landing's next merge gate. Approval is the user's decision, not something this executes: it raises the pending decision, and once answered the flow runs on its own — rebase, a reviewer re-check, then the second gate that lands the branch. `orchestrator_read merges` lists what waits.",
		exposure: "model-only",
		parameters: Type.Object({ landingId: Type.String({ minLength: 1 }) }, { additionalProperties: false }),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			// A first-gate raise on a checked landing with no pending rebase requests a reviewer
			// re-check after approval; without a dispatched worker or planner to anchor that re-check,
			// the approval would be consumed and the landing could never move. Refuse before asking.
			const landing = host.store.listLandings().find((candidate) => candidate.id === params.landingId);
			if (landing && landing.state === "checked" && !landing.requestedAt) {
				const anchor = host.store
					.subtasksOf(landing.taskId)
					.reverse()
					.find((subtask) => subtask.assignmentId && (subtask.role === "worker" || subtask.role === "planner"));
				if (!anchor)
					throw new Error(
						`Landing ${landing.id} has no dispatched worker or planner subtask to re-check against; dispatch a worker or planner for its task first, then raise the approval again`,
					);
			}
			const pending = raiseLandingApproval(host.store, params.landingId);
			return result({ landingId: params.landingId, gate: pending.kind, pendingId: pending.id });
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
			"Start one subtask inside this task's worktree. `objective` says what it is for. scout: `question`, `targets`, `findingsTopic`, `evidenceRequirements`. planner: `goal`, `scope`, `inputs`, `requiredOutputs`. worker: either `ref` naming a ready plan step, or a direct implementation with `instructions`, `scope` (the files it writes), `acceptance`, `verification` (and optionally `files`, `symbols`, `constraints`); workers start only after the user froze the expectation, and an open plan proposal waits for the user's decision on the plan. reviewer: `ref` naming the reviewed subtask, `scope`, `acceptance`. The files a worker writes are leased: one writer per file across tasks.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				role: ROLE,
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
			if (params.role === "worker") {
				const plan = host.store.openPending().find((item) => item.taskId === task.id && item.kind === "plan");
				if (plan)
					throw new Error(
						`This task's plan proposal is unanswered (${plan.id}); workers wait for the user's decision on the plan`,
					);
			}
			const { taskId: _taskId, plannerPath: _plannerPath, ...input } = params;
			let packet: unknown;
			let claims: string[] | undefined;
			if (params.role === "reviewer") {
				if (!params.ref) throw new Error("reviewer needs ref naming the reviewed subtask");
				// The reviewer names a subtask; the scheduler only knows assignment ids.
				const reviewed = requireSubtaskInScope(host, params.ref);
				if (!reviewed.assignmentId) throw new Error(`reviewer ref ${params.ref} names no dispatched subtask`);
				packet = buildPacket({ ...input, ref: reviewed.assignmentId });
			} else {
				packet = buildPacket(input);
			}
			if (params.role === "worker") {
				if (params.ref) {
					const plannerPath = params.plannerPath ?? task.plannerPath;
					if (!plannerPath)
						throw new Error(`worker ref ${params.ref} needs a plan: this task has no planner path`);
					claims = (await host.stepFiles?.(plannerPath, params.ref)) ?? [];
				} else {
					claims = params.files?.length ? params.files : params.scope;
				}
			}
			const dispatched = await host.dispatch({
				taskId: task.id,
				role: params.role,
				task: params.objective,
				...(params.ref ? { ref: params.ref } : {}),
				...(packet !== undefined ? { packet } : {}),
				...(params.plannerPath ? { plannerPath: params.plannerPath } : {}),
				...(claims?.length ? { claims } : {}),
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
			"Ask the user to accept this task's work. `done` gives a conclusion for every done item: automatic items cite a passing validationCallId from this task's subtasks, manual items need none. `candidates` (at most 3) lists the variants you built for an ambiguity, each graded on every done item the same way; the user picks one, and a candidate's `render` is shown beside the confirmed draft of visual `visualIndex` (default 0). `visuals` speaks to the expectation's visuals by index: `render` is the actual render shown beside the confirmed draft (no verdict), and every `capture: none` visual requires `verification` — facts with file and line, a non-empty unverified list, a suggestion (achieved/doubtful/not_achieved) and the rationale. The summary the user sees has three parts: the checks, the candidate choice, and changes outside the expectation; out-of-bounds changes the harness recorded are listed separately.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				summary: text(8000),
				done: DONE_CONCLUSIONS,
				candidates: Type.Optional(
					Type.Array(
						Type.Object(
							{
								label: text(200),
								summary: text(2000),
								files: list(1000, 200),
								branch: Type.Optional(text(400)),
								render: Type.Optional(text(20000)),
								visualIndex: Type.Optional(Type.Integer({ minimum: 0 })),
								done: DONE_CONCLUSIONS,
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
			if (task.frozenAt === 0) throw new Error("deliver needs an expectation frozen by the user");
			const checks = gradeDone(host, task, params.done, "deliver");
			const visuals = task.expectation?.visuals ?? [];
			const declared = host.captureDeclaration?.()?.mode;
			const given = new Map<number, { render?: string; verification?: VisualVerification }>();
			for (const entry of params.visuals ?? []) {
				if (entry.index >= visuals.length) throw new Error(`Visual ${entry.index} is outside the expectation`);
				given.set(entry.index, entry);
			}
			const deliveredVisuals: DeliveryVisual[] = visuals.map((visual, index) => {
				const capture = visual.capture ?? declared;
				const entry = given.get(index);
				// Nothing can be rendered, so the delivery has to say what the code shows and what it could not check.
				if (capture === "none" && !entry?.verification)
					throw new Error(
						`Visual ${index}（${visual.claim}）has capture none; deliver needs visuals[].verification for it: facts with file and line, unverified items, a suggestion and the rationale`,
					);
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
					files: candidate.files,
					...(candidate.branch ? { branch: candidate.branch } : {}),
					checked: gradeDone(host, task, candidate.done, `candidate「${candidate.label}」`),
					...(candidate.render ? { render: candidate.render } : {}),
					...(candidate.render && draft ? { draft } : {}),
				};
			});
			// Uncovered files come from the branch itself, not from the lead's words.
			const changed = host.deliverChangedFiles ? await host.deliverChangedFiles(task.id) : [];
			const outOfBounds: OutOfBoundsItem[] = store
				.subtasksOf(task.id)
				.flatMap((subtask) => (subtask.boundViolations ?? []).map((item) => ({ ...item, subtaskId: subtask.id })));
			const unreadMessages = host.unreadMessages?.(task.id) ?? [];
			const rendered = formatDelivery({
				checks,
				uncoveredFiles: uncoveredChanges(task.lease, changed),
				...(outOfBounds.length ? { outOfBounds } : {}),
				...(candidates.length ? { candidates } : {}),
				...(deliveredVisuals.length ? { visuals: deliveredVisuals } : {}),
				...(unreadMessages.length ? { unreadMessages } : {}),
			});
			const options: PendingOption[] = candidates.length
				? [
						...candidates.map((candidate, index) => ({
							id: `o${index + 1}`,
							label: `批准：${candidate.label}`,
							effect: `采用「${candidate.label}」，记录验收结论并登记分支等待合入闸门`,
							...(candidate.branch ? { branch: candidate.branch } : {}),
						})),
						{ id: `o${candidates.length + 1}`, label: "修改", effect: "退回 lead，按你的回答修改后重新交付" },
					]
				: [
						{ id: "o1", label: "批准", effect: "记录验收结论并登记分支等待合入闸门" },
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
			"Draft one round of the task's expectation; the user freezes it by confirming, never you. The draft is stored before it is shown, so one round is enough: gather everything first, then submit. With `questions`, the draft is stored and only the questions go to the user — every open question in ONE call as a `questions` batch, each entry saying what it resolves (`context`) and which done item it touches (`doneIndex`); ask a second batch only if the answer changes the draft. Without `questions`, the draft goes to the user for confirmation. `visuals[].draft` is the interface you understood (ASCII, text or an HTML wireframe); the harness keeps it in the repository's scratch directory and shows it for confirmation, and a mismatch never blocks. A visual without `capture` takes the project's confirmed capture declaration; while the project has none, submitting visuals for confirmation first asks the user to confirm one, and you resubmit after the answer. A frozen expectation is final: changes go through the root's orchestrator_task_amend.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.Optional(Type.String({ minLength: 1 })),
				outcome: text(4000),
				done: Type.Array(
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
					{ minItems: 1, maxItems: 50 },
				),
				assumptions: Type.Array(Type.String({ maxLength: 4000 }), { minItems: 1, maxItems: 50 }),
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
				 * Every open question for the user, batched into ONE call; they become a single pending
				 * decision and never block. Ask again only after the batch's answer changes the draft.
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
								/** Preset answers for the user; only a single-question batch may carry them. */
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
			if (task.frozenAt > 0)
				throw new Error(
					`Task ${task.id}'s expectation is frozen; changes go through the root's orchestrator_task_amend`,
				);
			// One open question per task: a stale draft confirmation gives way, anything else waits.
			const open = store.openPending().find((item) => item.taskId === task.id);
			if (open && open.kind !== "expectation")
				throw new Error(
					`Wait for the user to answer the current ${open.kind ?? "decision"} (${open.id}) before drafting again`,
				);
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
			try {
				store.setExpectation(
					task.id,
					{
						outcome: params.outcome,
						done: params.done,
						assumptions: params.assumptions,
						...(visuals.length ? { visuals } : {}),
					},
					params.lease ?? [],
				);
			} catch (error) {
				const message = error instanceof Error ? error.message : String(error);
				// Who keeps the file is the root's call: raise a cross-task decision instead of failing.
				if (!message.startsWith("Lease conflicts with task")) throw error;
				const pending = store.addPending({
					category: "plan",
					kind: "blocked",
					question: `任务 ${task.id}「${task.title}」：${message}`,
					options: [],
					blocking: "global",
					blocksWhat: ["预期确认"],
				});
				return result({ taskId: task.id, conflict: true, conflictPendingId: pending.id });
			}
			if (open) store.answerPending(open.id, "superseded");
			const drafted = store.requireTask(task.id);
			const asksCapture = !params.questions?.length && visuals.length > 0 && !declaration && !!host.suggestCapture;
			let pendingId: string;
			if (params.questions?.length) {
				// Preset answers need a single question to map to; a batch of them takes free text.
				const multiWithOptions = params.questions.length > 1 && params.questions.some((q) => q.options?.length);
				if (multiWithOptions)
					throw new Error(
						"`options` applies to a single question; a batch of questions is answered in the user's own words",
					);
				const questions = params.questions.map((entry, index) => {
					const relatedDone = entry.doneIndex !== undefined ? params.done[entry.doneIndex]?.claim : undefined;
					const contextLine = entry.context?.trim()
						? `背景：${entry.context.trim()}${relatedDone ? `（关联完成标准：${relatedDone}）` : ""}`
						: relatedDone
							? `关联完成标准：${relatedDone}`
							: undefined;
					const body = contextLine ? `${entry.question.trim()}\n${contextLine}` : entry.question.trim();
					return params.questions!.length > 1 ? `${index + 1}. ${body}` : body;
				});
				const options = params.questions.length === 1 ? (params.questions[0]!.options ?? []) : [];
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "question",
					question: questions.join("\n"),
					options: options.map((label, index) => ({ id: `o${index + 1}`, label })),
					blocking: "task",
					blocksWhat: ["预期确认"],
				}).id;
			} else if (asksCapture && host.suggestCapture) {
				// The project has no confirmed capture yet: that is settled before the draft is confirmed.
				const asked = captureQuestion(await host.suggestCapture());
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "question",
					question: asked.question,
					options: asked.options,
					blocking: "task",
					blocksWhat: [CAPTURE_BLOCKS],
				}).id;
			} else {
				pendingId = store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind: "expectation",
					question: renderExpectation(drafted.expectation!, drafted.lease),
					options: [
						{ id: "o1", label: "确认", effect: "冻结预期，任务可以开工" },
						{ id: "o2", label: "修改", effect: "把你的回答转给 lead 修改草稿" },
					],
					blocking: "task",
					blocksWhat: ["开工"],
				}).id;
			}
			if (drafted.phase === "drafting") store.moveTask(task.id, "awaiting_user");
			return result({
				taskId: task.id,
				phase: store.requireTask(task.id).phase,
				frozenAt: drafted.frozenAt,
				pendingId,
				asked: params.questions?.length ? "question" : asksCapture ? "capture" : "confirmation",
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
			"Report your subtask's state: `progress` while working, `ready` when done, `blocked` when something concrete is missing — name `missing` (human, permission, dependency or decision) and the `question` that would unblock you — and `dropped` when nothing needs doing. A `blocked` report reaches the user: ask only what only the user can decide; coordination questions go to your lead as a message instead. A reviewer's `ready` carries its `verdict`; every evidence item cites a validationCallId from your own validation runs, and `passed` needs at least one that exited 0 on a stable snapshot.",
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
				evidence: Type.Optional(
					Type.Array(
						Type.Object(
							{ claim: text(4000), validationCallId: Type.Optional(Type.String({ minLength: 1 })) },
							{ additionalProperties: false },
						),
						{ maxItems: 100 },
					),
				),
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
				if (current.role !== "reviewer") throw new Error("Only a reviewer reports a verdict");
				if (params.state !== "ready") throw new Error("A verdict travels with a ready report");
				if (!host.recordVerdict) throw new Error("This session cannot record a verdict");
				// Each claim points at a real call of this review attempt; a pass needs a passing one.
				const facts = current.assignmentId ? (host.assignmentValidations?.(current.assignmentId) ?? []) : [];
				const evidence = params.evidence ?? [];
				if (params.verdict !== "incomplete" && evidence.length === 0)
					throw new Error(
						"A conclusive verdict needs at least one evidence claim — an issue report or a passing run",
					);
				const cited: ValidationFact[] = [];
				for (const item of evidence) {
					if (!item.validationCallId)
						throw new Error(
							`Evidence「${item.claim}」must cite the validationCallId of one of your validation runs`,
						);
					const fact = facts.find((candidate) => candidate.callId === item.validationCallId);
					if (!fact)
						throw new Error(`validation call ${item.validationCallId} is not recorded on this review attempt`);
					cited.push(fact);
				}
				if (params.verdict === "passed" && !cited.some(passed))
					throw new Error(
						"A passed verdict needs at least one cited validation that exited 0 on a stable snapshot",
					);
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
		createOrchestratorApproveTool(host),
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
