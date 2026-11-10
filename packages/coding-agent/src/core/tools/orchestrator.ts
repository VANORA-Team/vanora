/** The six model-facing orchestration tools; each one is flat and validated at runtime. */
import { Type } from "typebox";
import { type DeleteNodeHost, type DeleteTarget, deleteNode } from "../delete-node.ts";
import { type CheckedItem, formatDelivery, uncoveredChanges } from "../delivery.ts";
import type { AgentToolResult, ToolDefinition } from "../extensions/types.ts";
import { defineTool } from "../extensions/types.ts";
import type { TaskStore } from "../task-store.ts";
import type { Expectation, Subtask, Task } from "../task-tree.ts";
import { raiseLandingApproval } from "./merges.ts";

export interface OrchestratorToolHost extends DeleteNodeHost {
	store: TaskStore;
	/** A lead is scoped to its one task; the root sets no scope and sees everything. */
	scopeTaskId?: string;
	/** A child session reports about the subtask it runs; it names no subtask itself. */
	resolveSubtaskId?: () => string | undefined;
	/** Starts the agent that runs a subtask; a subtask without it is refused. */
	dispatch?: (input: {
		taskId: string;
		role: "scout" | "planner" | "worker" | "reviewer";
		task: string;
		ref?: string;
		worktreeId?: string;
		packet?: unknown;
		plannerPath?: string;
	}) => Promise<{ subtask: { id: string; state: string }; assignmentId: string }>;
	/** Start a standalone scout for the root: no task, no slot, findings archived on completion. */
	scout?: (input: { task: string; packet?: unknown }) => Promise<{ assignmentId: string; state: string }>;
	stopSubtask?: (subtaskId: string) => Promise<void>;
	/** Send a note to the agent running an assignment, between its tool calls. */
	steer?: (assignmentId: string, text: string) => Promise<void>;
	/** Continue an interrupted subtask or task lead, with a message that names where to pick up. */
	resume?: (input: {
		subtaskId?: string;
		taskId?: string;
		message: string;
	}) => Promise<{ state?: string; phase?: string }>;
	removeWorktree?: (worktreeId: string) => Promise<void>;
	cancelTask?: (requestId: string) => Promise<void>;
	/** A task is done or abandoned: stop its lead and start the next queued one. */
	onTaskClosed?: (taskId: string) => Promise<void>;
	/** Re-drafting an already-frozen task frees its execution slot for the queue head. */
	onSlotReleased?: () => Promise<void>;
	/** Create a task: its worktree and the lead that runs it in that worktree. */
	createTask?: (input: {
		title: string;
		request?: string;
		worktreeId?: string;
		context?: string[];
		scoutFindings?: string[];
	}) => Promise<{
		taskId: string;
		worktreeId?: string;
		assignmentId?: string;
	}>;
	/** Record a reviewer's verdict; the harness applies it when the review attempt completes. */
	recordVerdict?: (input: {
		subtaskId: string;
		verdict: "passed" | "issues_found" | "incomplete";
		scope: string[];
		evidence: { claim: string; validationCallId?: string }[];
		notRun: string[];
	}) => void;
	/** Validation facts recorded on one assignment; delivery evidence is graded against these. */
	assignmentValidations?: (
		assignmentId: string,
	) =>
		| readonly { callId: string; termination: string; exitCode: number | null; snapshotStable: boolean }[]
		| undefined;
	/** Files the task's branch changed against the mainline; delivery only touches this when called. */
	deliverChangedFiles?: (worktreeId: string) => Promise<string[]>;
}

/** Resolve one task and refuse it when this session is scoped to another task.
 * A scoped session that omits the id names its own task: the lead leads exactly one task. */
function requireTaskInScope(host: OrchestratorToolHost, taskId: string): Task {
	const task = host.store.requireTask(taskId || host.scopeTaskId || "");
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

const ROLE = Type.Union([
	Type.Literal("scout"),
	Type.Literal("planner"),
	Type.Literal("worker"),
	Type.Literal("reviewer"),
]);

const commandItem = Type.Object(
	{
		kind: Type.Union([
			Type.Literal("subtask"),
			Type.Literal("scout"),
			Type.Literal("stop"),
			Type.Literal("cancel"),
			Type.Literal("approve"),
			Type.Literal("deliver"),
			Type.Literal("propose"),
			Type.Literal("resume"),
			Type.Literal("delete"),
			Type.Literal("task"),
		]),
		role: Type.Optional(ROLE),
		task: Type.Optional(Type.String({ minLength: 1, maxLength: 16000 })),
		ref: Type.Optional(Type.String({ minLength: 1 })),
		taskId: Type.Optional(Type.String({ minLength: 1 })),
		subtaskId: Type.Optional(Type.String({ minLength: 1 })),
		landingId: Type.Optional(Type.String({ minLength: 1 })),
		question: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		targets: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		findingsTopic: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
		goal: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		scopeItems: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		inputs: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		requiredOutputs: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		acceptanceItems: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		evidenceRequirements: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		target: Type.Optional(Type.String({ minLength: 1, maxLength: 2000 })),
		plannerPath: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
		instructions: Type.Optional(Type.String({ minLength: 1, maxLength: 8000 })),
		files: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
		symbols: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 500 }), { maxItems: 100 })),
		constraints: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		verification: Type.Optional(
			Type.Array(
				Type.Object(
					{
						command: Type.String({ minLength: 1, maxLength: 1000 }),
						expected: Type.String({ minLength: 1, maxLength: 1000 }),
					},
					{ additionalProperties: false },
				),
				{ maxItems: 50 },
			),
		),
		verdict: Type.Optional(
			Type.Union([Type.Literal("passed"), Type.Literal("issues_found"), Type.Literal("incomplete")]),
		),
		scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
		evidence: Type.Optional(
			Type.Array(
				Type.Object(
					{
						claim: Type.String({ minLength: 1, maxLength: 4000 }),
						validationCallId: Type.Optional(Type.String({ minLength: 1 })),
					},
					{ additionalProperties: false },
				),
				{ maxItems: 100 },
			),
		),
		notRun: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 2000 }), { maxItems: 100 })),
		done: Type.Optional(
			Type.Array(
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
			),
		),
		/** The ambiguous choices the lead made while working, shown with the delivery. */
		candidates: Type.Optional(
			Type.Array(
				Type.Object(
					{
						label: Type.String({ minLength: 1, maxLength: 200 }),
						summary: Type.String({ minLength: 1, maxLength: 2000 }),
						files: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 200 })),
					},
					{ additionalProperties: false },
				),
				{ maxItems: 10 },
			),
		),
		reason: Type.Optional(Type.String({ maxLength: 1000 })),
		dependsOn: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 50 })),
		worktreeId: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
		context: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 50 })),
		scoutFindings: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 16000 }), { maxItems: 50 })),
	},
	{ additionalProperties: false },
);

const RESOURCES = ["tasks", "subtasks", "pending", "merges"];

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
		lines.push("界面草稿（非阻塞确认）：");
		lines.push(
			...expectation.visuals.map((item) => {
				const capture = item.capture
					? item.capture === "none" && item.captureSuggestion
						? `，采集：none — 建议：${item.captureSuggestion}`
						: `，采集：${item.capture}`
					: "";
				return `- ${item.claim}（${item.form}${capture}）：${item.sourceQuote}`;
			}),
		);
	}
	if (lease.length) lines.push(`拟写入：${lease.join(", ")}`);
	return lines.join("\n");
}

/** `task/<id>` reads one task with its expectation, subtasks and open decisions. */
function resourceTaskId(resource: string): string | undefined {
	return resource.startsWith("task/") ? resource.slice("task/".length) || undefined : undefined;
}

type CommandItem = {
	role?: "scout" | "planner" | "worker" | "reviewer";
	task?: string;
	ref?: string;
	question?: string;
	targets?: string[];
	findingsTopic?: string;
	goal?: string;
	scopeItems?: string[];
	inputs?: string[];
	requiredOutputs?: string[];
	acceptanceItems?: string[];
	evidenceRequirements?: string[];
	target?: string;
	plannerPath?: string;
	instructions?: string;
	files?: string[];
	symbols?: string[];
	constraints?: string[];
	verification?: { command: string; expected: string }[];
	verdict?: "passed" | "issues_found" | "incomplete";
	scope?: string[];
	evidence?: { claim: string; validationCallId?: string }[];
	notRun?: string[];
	done?: { index: number; validationCallId?: string; detail?: string }[];
	candidates?: { label: string; summary: string; files?: string[] }[];
	context?: string[];
	scoutFindings?: string[];
};

/** The role-matched contract a lead derives; a worker's contract comes from its plan step. */
export function buildPacket(item: CommandItem): unknown {
	const task = item.task ?? "";
	switch (item.role) {
		case "scout":
			return {
				role: "scout",
				question: item.question?.trim() || task,
				targets: item.targets?.length ? item.targets : [task],
				evidenceRequirements: item.evidenceRequirements?.length
					? item.evidenceRequirements
					: ["cite concrete paths and what they show"],
				findingsTopic: item.findingsTopic?.trim() || task.slice(0, 80),
				deliverable: "persistent_findings_with_concrete_evidence",
			};
		case "planner":
			return {
				role: "planner",
				goal: item.goal?.trim() || task,
				scope: item.scopeItems?.length ? item.scopeItems : [task],
				inputs: item.inputs?.length ? item.inputs : ["the task text"],
				requiredOutputs: item.requiredOutputs?.length ? item.requiredOutputs : ["decision-closed plan steps"],
			};
		case "reviewer":
			if (!item.ref) throw new Error("reviewer needs ref naming the reviewed subtask");
			return {
				role: "reviewer",
				reviewedAssignmentId: item.ref,
				target: item.target?.trim() || task,
				scope: item.scopeItems?.length ? item.scopeItems : [task],
				acceptance: item.acceptanceItems?.length ? item.acceptanceItems : ["the attempt matches its packet"],
				evidenceRequirements: item.evidenceRequirements?.length
					? item.evidenceRequirements
					: ["cite the concrete result or validation evidence"],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
		case "worker":
			return undefined;
		default:
			throw new Error("subtask needs a known role");
	}
}

export function createOrchestratorReadTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_read",
		label: "Orchestrator read",
		description:
			"Read orchestration state. `resource` is one of `tasks`, `subtasks`, `pending` or `merges`, or a `task/<id>` page. Paged by `offset` and `limit`.",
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
			if (taskId) {
				const task = requireTaskInScope(host, taskId);
				return result({
					task,
					subtasks: host.store.subtasksOf(task.id),
					pending: host.store.openPending().filter((item) => item.taskId === task.id),
				});
			}
			if (!RESOURCES.includes(params.resource)) throw new Error(`Unknown resource: ${params.resource}`);
			const tasks = scoped ? [host.store.requireTask(scoped)] : host.store.allTasks();
			const items =
				params.resource === "tasks"
					? tasks
					: params.resource === "pending"
						? host.store.openPending().filter((item) => !scoped || item.taskId === scoped)
						: params.resource === "subtasks"
							? tasks.flatMap((task) => host.store.subtasksOf(task.id))
							: [];
			const offset = params.offset ?? 0;
			const limit = params.limit ?? 20;
			return result({ items: items.slice(offset, offset + limit), total: items.length });
		},
	});
}

export function createOrchestratorCommandTool(host: OrchestratorToolHost): ToolDefinition<any, unknown> {
	return defineTool({
		name: "orchestrator_command",
		label: "Orchestrator command",
		description:
			"Run orchestration commands in one call. Each item is validated and answered on its own; a refused item leaves the others running. `subtask` starts a subtask (worker needs `ref` to a plan step, reviewer needs `ref` to the reviewed subtask), `scout` starts a standalone scout for the root, `task` creates a task and its lead, `stop` ends a subtask, `cancel` ends a task, `resume` continues an interrupted subtask or task lead in its same agent (`task` may carry the message naming where it left off), `approve` asks the user to approve a landing's next merge gate.",
		exposure: "model-only",
		parameters: Type.Object(
			{ items: Type.Array(commandItem, { minItems: 1, maxItems: 20 }) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const results = await Promise.all(
				params.items.map(async (item, index) => {
					try {
						switch (item.kind) {
							case "subtask": {
								if (!item.role || !item.task?.trim()) throw new Error("subtask needs role and task");
								if (!host.dispatch) throw new Error("This session cannot dispatch subtasks");
								const task = requireTaskInScope(host, item.taskId ?? "");
								if (item.role === "worker" || item.role === "reviewer") {
									if (!item.ref) throw new Error(`${item.role} needs ref`);
								}
								// The reviewer names a subtask; the scheduler only knows assignment ids.
								let packet: unknown;
								if (item.role === "reviewer") {
									if (!item.ref) throw new Error("reviewer needs ref");
									const reviewed = requireSubtaskInScope(host, item.ref);
									if (!reviewed.assignmentId)
										throw new Error(`reviewer ref ${item.ref} names no dispatched subtask`);
									packet = buildPacket({ ...item, ref: reviewed.assignmentId });
								} else {
									packet = buildPacket(item);
								}
								const dispatched = await host.dispatch({
									taskId: task.id,
									role: item.role,
									task: item.task,
									...(item.ref ? { ref: item.ref } : {}),
									...(item.worktreeId ? { worktreeId: item.worktreeId } : {}),
									...(packet !== undefined ? { packet } : {}),
									...(item.plannerPath ? { plannerPath: item.plannerPath } : {}),
								});
								return {
									index,
									kind: item.kind,
									subtaskId: dispatched.subtask.id,
									assignmentId: dispatched.assignmentId,
									state: dispatched.subtask.state,
								};
							}
							case "scout": {
								if (!item.task?.trim()) throw new Error("scout needs the question to investigate");
								if (!host.scout) throw new Error("This session cannot start scouts");
								const packet = buildPacket({ ...item, role: "scout" });
								const started = await host.scout({ task: item.task, packet });
								return {
									index,
									kind: item.kind,
									assignmentId: started.assignmentId,
									state: started.state,
								};
							}
							case "stop": {
								if (!item.subtaskId) throw new Error("stop needs subtaskId");
								const subtask = requireSubtaskInScope(host, item.subtaskId);
								if (!host.stopSubtask) throw new Error("This session cannot stop subtasks");
								await host.stopSubtask(subtask.id);
								return {
									index,
									kind: item.kind,
									state: host.store.requireSubtask(subtask.id).state,
								};
							}
							case "deliver": {
								if (!item.taskId || !item.task) throw new Error("deliver needs taskId and summary");
								const store = host.store;
								const task = requireTaskInScope(host, item.taskId);
								if (task.frozenAt === 0) throw new Error("deliver needs an expectation frozen by the user");
								const expectation = task.expectation!;
								const doneItems = item.done ?? [];
								// The user decides the exit, so every expectation item carries a conclusion here.
								for (let goal = 0; goal < expectation.done.length; goal++) {
									if (!doneItems.some((done) => done.index === goal))
										throw new Error(`deliver lacks a conclusion for done item ${goal}`);
								}
								// Evidence is graded, not claimed: each automatic item cites a validation call one
								// of this task's subtasks recorded, and that call must have passed.
								const checks: CheckedItem[] = [];
								for (const done of doneItems) {
									const entry = expectation.done[done.index]!;
									if (entry.check === "manual") {
										checks.push({
											claim: entry.claim,
											passed: true,
											detail: done.detail ?? "manual，交付批准时由用户确认",
										});
										continue;
									}
									if (!done.validationCallId)
										throw new Error(
											`done item ${done.index}（${entry.claim}，${entry.check}）must cite a validationCallId`,
										);
									let fact:
										| {
												callId: string;
												termination: string;
												exitCode: number | null;
												snapshotStable: boolean;
										  }
										| undefined;
									for (const subtask of store.subtasksOf(task.id)) {
										if (!subtask.assignmentId) continue;
										const found = host
											.assignmentValidations?.(subtask.assignmentId)
											?.find((candidate) => candidate.callId === done.validationCallId);
										if (found) {
											fact = found;
											break;
										}
									}
									if (!fact)
										throw new Error(
											`validation call ${done.validationCallId} is not on this task's subtasks`,
										);
									if (!(fact.termination === "exited" && fact.exitCode === 0 && fact.snapshotStable))
										throw new Error(
											`validation call ${fact.callId} did not pass: ${fact.termination}, exit ${fact.exitCode ?? "unknown"}`,
										);
									checks.push({
										claim: entry.claim,
										passed: true,
										detail: done.detail ?? `validation ${fact.callId}`,
									});
								}
								// A newer delivery request supersedes the older one waiting for the user.
								for (const open of store.openPending()) {
									if (open.taskId === task.id && open.kind === "delivery")
										store.answerPending(open.id, "superseded");
								}
								// Uncovered files come from the branch itself, not from the lead's words.
								const changed = host.deliverChangedFiles
									? await host.deliverChangedFiles(task.worktreeId ?? "root")
									: [];
								const summary = formatDelivery({
									checks,
									uncoveredFiles: uncoveredChanges(task.lease, changed),
									...(item.candidates?.length
										? {
												candidates: item.candidates.map((candidate) => ({
													label: candidate.label,
													summary: candidate.summary,
													files: candidate.files ?? [],
													checked: [],
												})),
											}
										: {}),
								});
								const deliveryOptions = item.candidates?.length
									? [
											...item.candidates.map((candidate, optionIndex) => ({
												id: `o${optionIndex + 1}`,
												label: `批准：${candidate.label}`,
											})),
											{ id: `o${item.candidates.length + 1}`, label: "修改" },
										]
									: [
											{ id: "o1", label: "批准" },
											{ id: "o2", label: "修改" },
										];
								const requested = store.addPending({
									taskId: task.id,
									category: "acceptance",
									kind: "delivery",
									question: `${item.task.trim()}\n\n${summary}`,
									options: deliveryOptions,
									blocking: "task",
								});
								return {
									index,
									kind: item.kind,
									taskId: task.id,
									deliveryPendingId: requested.id,
									requested: true,
								};
							}
							case "resume": {
								// An interrupted agent keeps its context; a message names where to pick up.
								const message = item.task?.trim() || "Continue the interrupted work from where it left off.";
								if (item.subtaskId) {
									if (!host.resume) throw new Error("This session cannot resume subtasks");
									const subtask = requireSubtaskInScope(host, item.subtaskId);
									const state = (await host.resume({ subtaskId: subtask.id, message })).state;
									return { index, kind: item.kind, subtaskId: subtask.id, ...(state ? { state } : {}) };
								}
								if (item.taskId) {
									if (!host.resume) throw new Error("This session cannot resume tasks");
									const task = requireTaskInScope(host, item.taskId);
									const phase = (await host.resume({ taskId: task.id, message })).phase;
									return { index, kind: item.kind, taskId: task.id, ...(phase ? { phase } : {}) };
								}
								throw new Error("resume needs subtaskId or taskId");
							}
							case "propose": {
								if (!item.taskId || !item.task) throw new Error("propose needs taskId and summary");
								const store = host.store;
								const task = requireTaskInScope(host, item.taskId);
								store.addPending({
									taskId: task.id,
									category: "plan",
									question: item.ref ? `${item.task.trim()}（计划：${item.ref}）` : item.task.trim(),
									options: [],
									blocking: "task",
								});
								return { index, kind: item.kind, taskId: task.id, requested: true };
							}
							case "delete": {
								let target: DeleteTarget | undefined;
								if (item.taskId) target = { taskId: item.taskId };
								else if (item.subtaskId) target = { subtaskId: item.subtaskId };
								else if (item.worktreeId) target = { worktreeId: item.worktreeId };
								if (!target) throw new Error("delete needs taskId, subtaskId or worktreeId");
								if ("taskId" in target) requireTaskInScope(host, target.taskId);
								if ("subtaskId" in target) requireSubtaskInScope(host, target.subtaskId);
								const deleted = await deleteNode(host, target);
								return { index, kind: item.kind, ...deleted };
							}
							case "cancel": {
								if (!item.taskId) throw new Error("cancel needs taskId");
								requireTaskInScope(host, item.taskId);
								// Stop the live agents first, then release the slot so the queue can advance.
								for (const subtask of host.store.subtasksOf(item.taskId)) {
									if (
										subtask.state !== "running" &&
										subtask.state !== "queued" &&
										subtask.state !== "interrupted"
									)
										continue;
									if (host.stopSubtask) await host.stopSubtask(subtask.id).catch(() => undefined);
									else host.store.moveSubtask(subtask.id, "cancelled");
								}
								const phase = host.store.moveTask(item.taskId, "abandoned").phase;
								await host.onTaskClosed?.(item.taskId);
								return { index, kind: item.kind, phase };
							}
							case "approve": {
								// The two merge gates are the user's: raise the decision, never execute.
								if (!item.landingId) throw new Error("approve needs landingId");
								const pending = raiseLandingApproval(host.store, item.landingId);
								return {
									index,
									kind: item.kind,
									approved: item.landingId,
									gate: pending.kind,
									pendingId: pending.id,
								};
							}
							case "task": {
								if (!item.task?.trim()) throw new Error("task needs the request text");
								if (!host.createTask) throw new Error("This session cannot create tasks");
								const created = await host.createTask({
									title: item.task.slice(0, 120),
									request: item.task,
									...(item.worktreeId ? { worktreeId: item.worktreeId } : {}),
									...(item.context?.length ? { context: item.context } : {}),
									...(item.scoutFindings?.length ? { scoutFindings: item.scoutFindings } : {}),
								});
								return { index, kind: item.kind, ...created };
							}
							default:
								throw new Error(`Unknown command kind: ${String(item.kind)}`);
						}
					} catch (error) {
						return { index, kind: item.kind, refused: error instanceof Error ? error.message : String(error) };
					}
				}),
			);
			return result({ results });
		},
	});
}

export function createOrchestratorExpectationTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_expectation",
		label: "Orchestrator expectation",
		description:
			"Draft one round of the task's expectation; the model never freezes it — the user does, by answering the decision this raises. Call it before any code evidence exists from the user's words, then again with what a scout found; each draft stays amendable by another round. Each round carries one outcome, the done items that decide completion, and the premises you filled in. Pass `question` for anything only the user can settle; one question waits at a time, and a second one is refused until the first is answered.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				taskId: Type.String({ minLength: 1 }),
				outcome: Type.String({ minLength: 1, maxLength: 4000 }),
				done: Type.Array(
					Type.Object(
						{
							claim: Type.String({ minLength: 1, maxLength: 4000 }),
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
								claim: Type.String({ minLength: 1, maxLength: 4000 }),
								form: Type.Union([
									Type.Literal("ascii"),
									Type.Literal("wireframe"),
									Type.Literal("reference"),
									Type.Literal("text"),
									Type.Literal("sequence"),
								]),
								sourceQuote: Type.String({ minLength: 1, maxLength: 4000 }),
								capture: Type.Optional(
									Type.Union([
										Type.Literal("tui"),
										Type.Literal("webui"),
										Type.Literal("screenshot"),
										Type.Literal("text"),
										Type.Literal("none"),
									]),
								),
								captureSuggestion: Type.Optional(Type.String({ minLength: 1, maxLength: 2000 })),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 20 },
					),
				),
				lease: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 200 })),
				/** One question at a time for the user; it becomes a pending decision and never blocks. */
				question: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
				/** Context explaining what this question resolves and which expectation item it relates to. */
				questionContext: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
				/** Optional done-item index that `question` relates to. */
				questionDoneIndex: Type.Optional(Type.Integer({ minimum: 0 })),
				options: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 200 }), { maxItems: 10 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			// Drafts and questions change a task's fate, so they honor the session's scope.
			if (host.scopeTaskId && params.taskId !== host.scopeTaskId)
				throw new Error(`Task ${params.taskId} is outside this session's scope`);
			if (params.question?.trim()) {
				const openQuestion = host.store
					.openPending()
					.some((item) => item.taskId === params.taskId && (item.kind === "question" || item.kind === "blocked"));
				if (openQuestion) throw new Error("Wait for the user to answer the current question before asking another");
				const relatedDone =
					params.questionDoneIndex !== undefined ? params.done[params.questionDoneIndex]?.claim : undefined;
				const contextLine = params.questionContext?.trim()
					? `背景：${params.questionContext.trim()}${relatedDone ? `（关联完成标准：${relatedDone}）` : ""}`
					: relatedDone
						? `关联完成标准：${relatedDone}`
						: undefined;
				host.store.addPending({
					taskId: params.taskId,
					category: "acceptance",
					kind: "question",
					question: contextLine ? `${params.question.trim()}\n${contextLine}` : params.question.trim(),
					options: (params.options ?? []).map((label, index) => ({ id: `o${index + 1}`, label })),
					blocking: "task",
				});
			}
			const priorPhase = host.store.requireTask(params.taskId).phase;
			const wasInFlight = priorPhase === "ready" || priorPhase === "active" || priorPhase === "integrating";
			try {
				host.store.setExpectation(
					params.taskId,
					{
						outcome: params.outcome,
						done: params.done,
						assumptions: params.assumptions,
						...(params.visuals ? { visuals: params.visuals } : {}),
					},
					params.lease ?? [],
				);
			} catch (error) {
				const message = error instanceof Error ? error.message : String(error);
				// Who keeps the file is the root's call: raise a cross-task decision instead of failing.
				if (!message.startsWith("Lease conflicts with task")) throw error;
				const pending = host.store.addPending({
					category: "plan",
					kind: "blocked",
					question: message,
					options: [],
					blocking: "global",
				});
				return result({ taskId: params.taskId, conflict: true, conflictPendingId: pending.id });
			}
			for (const visual of params.visuals ?? []) {
				if (visual.capture === "none" && visual.captureSuggestion?.trim()) {
					host.store.addPending({
						taskId: params.taskId,
						category: "acceptance",
						kind: "question",
						question: `界面预览与采集方式确认（${visual.claim}）：当前无法自动采集（capture: none），建议方式：「${visual.captureSuggestion.trim()}」。确认或给出其他方式？\n关联界面预期：${visual.sourceQuote}`,
						options: [
							{ id: "o1", label: "按建议方式" },
							{ id: "o2", label: "无需额外采集" },
						],
						blocking: "none",
					});
				}
			}
			// A newer draft supersedes the older decision waiting for the user.
			for (const item of host.store.openPending()) {
				if (item.taskId === params.taskId && item.kind === "expectation")
					host.store.answerPending(item.id, "superseded");
			}
			const task = host.store.requireTask(params.taskId);
			const expectationPending = host.store.addPending({
				taskId: params.taskId,
				category: "acceptance",
				kind: "expectation",
				question: renderExpectation(task.expectation!, task.lease),
				options: [
					{ id: "o1", label: "确认" },
					{ id: "o2", label: "修改" },
				],
				blocking: "task",
			});
			if (task.phase === "drafting") host.store.moveTask(params.taskId, "awaiting_user");
			if (wasInFlight) await host.onSlotReleased?.();
			return result({
				taskId: params.taskId,
				phase: host.store.requireTask(params.taskId).phase,
				frozenAt: task.frozenAt,
				expectationPendingId: expectationPending.id,
			});
		},
	});
}

export function createOrchestratorReportTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_report",
		label: "Orchestrator report",
		description:
			"Report a subtask's state: `progress` while working, `ready` when done, `blocked` when a concrete external condition is missing (include `question`), `dropped` when nothing needs doing. Report what is missing instead of a bare failure.",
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
				summary: Type.String({ minLength: 1, maxLength: 8000 }),
				question: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
				verdict: Type.Optional(
					Type.Union([Type.Literal("passed"), Type.Literal("issues_found"), Type.Literal("incomplete")]),
				),
				scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
				evidence: Type.Optional(
					Type.Array(
						Type.Object(
							{
								claim: Type.String({ minLength: 1, maxLength: 4000 }),
								validationCallId: Type.Optional(Type.String({ minLength: 1 })),
							},
							{ additionalProperties: false },
						),
						{ maxItems: 100 },
					),
				),
				notRun: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 2000 }), { maxItems: 100 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const subtaskId = params.subtaskId ?? host.resolveSubtaskId?.();
			if (!subtaskId) throw new Error("report needs subtaskId");
			const store = host.store;
			let current = requireSubtaskInScope(host, subtaskId);
			if (params.state === "blocked" && !params.question?.trim())
				throw new Error("blocked needs the concrete question or missing prerequisite");
			// A report can arrive before the run was marked as started; take that step first, and a
			// repeated progress or blocked report leaves the running subtask alone.
			if (params.verdict) {
				if (current.role !== "reviewer") throw new Error("Only a reviewer reports a verdict");
				if (params.state !== "ready") throw new Error("A verdict travels with a ready report");
				if (!host.recordVerdict) throw new Error("This session cannot record a verdict");
				host.recordVerdict({
					subtaskId,
					verdict: params.verdict,
					scope: params.scope ?? [],
					evidence: params.evidence ?? [],
					notRun: params.notRun ?? [],
				});
			}
			if (current.state === "queued") current = store.moveSubtask(subtaskId, "running");
			const reportState = params.state === "ready" || params.state === "dropped" ? "succeeded" : "running";
			const subtask = current.state === reportState ? current : store.moveSubtask(subtaskId, reportState);
			if (params.state === "blocked") {
				const question = params.question!.trim();
				const known = store
					.openPending()
					.some((item) => item.taskId === subtask.taskId && item.question === question);
				if (!known) {
					store.addPending({
						...(subtask.taskId ? { taskId: subtask.taskId } : {}),
						category: "acceptance",
						kind: "blocked",
						question,
						options: [],
						blocking: "task",
					});
				}
			}
			return result({ subtaskId: subtask.id, state: params.state });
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
			{ agentId: Type.String({ minLength: 1 }), text: Type.String({ minLength: 1, maxLength: 2000 }) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const words = params.text.trim().split(/\s+/);
			if (words.length > 100) throw new Error(`A note is at most 100 words; this one has ${words.length}`);
			const subtask = host.store.subtaskByAgent(params.agentId);
			if (!subtask) throw new Error(`Unknown agent: ${params.agentId}`);
			if (host.scopeTaskId && subtask.taskId !== host.scopeTaskId)
				throw new Error(`Agent ${params.agentId} is outside this session's scope`);
			if (!subtask.assignmentId) throw new Error(`Agent ${params.agentId} has no assignment to steer`);
			if (!host.steer) throw new Error("This session cannot send notes to subtasks");
			if (subtask.state === "queued") host.store.moveSubtask(subtask.id, "running");
			await host.steer(subtask.assignmentId, params.text.trim());
			return result({ agentId: params.agentId, subtaskId: subtask.id, noted: true });
		},
	});
}
