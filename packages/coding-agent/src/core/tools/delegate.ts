import { StringEnum } from "@vanora/ai";
import { type TProperties, Type } from "typebox";
import { AGENT_ROLE_SCHEMAS, AgentRoleSchema } from "../agent-roles.ts";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import {
	type Assignment,
	PlannerAssignmentPacketSchema,
	ReviewerAssignmentPacketSchema,
	ScoutAssignmentPacketSchema,
	type TaskScheduler,
	WorkerExecutionPacketSchema,
} from "../task-scheduler.ts";

function result<T>(value: T): AgentToolResult<T> {
	return { content: [{ type: "text", text: JSON.stringify(value) }], details: value };
}

function preview(value: string | undefined, limit = 1800): { preview?: string; truncated?: true } {
	if (!value) return {};
	return value.length > limit ? { preview: value.slice(0, limit), truncated: true } : { preview: value };
}

/** Summarizes one assignment; taskId is the assignment id. */
function assignmentSummary(task: Assignment, includeResult = false) {
	const errorPreview = task.error?.slice(0, includeResult ? 1000 : 240);
	return {
		taskId: task.id,
		role: task.request.role,
		status: task.status,
		title: task.request.title,
		task: task.request.task,
		...(task.agentId ? { agentId: task.agentId } : {}),
		...(task.worktreeId ? { worktreeId: task.worktreeId } : {}),
		...(task.plannerPath ? { plannerPath: task.plannerPath } : {}),
		...(task.planStepId ? { planStepId: task.planStepId } : {}),
		dependsOn: task.request.dependsOn ?? [],
		...(task.reviewOutcome ? { reviewOutcome: task.reviewOutcome } : {}),
		attempt: task.attempt,
		...(errorPreview
			? { error: errorPreview, ...(task.error!.length > errorPreview.length ? { errorTruncated: true } : {}) }
			: {}),
		...(includeResult ? { assignmentPacket: task.assignmentPacket } : {}),
		...(includeResult ? preview(task.result, 4000) : {}),
	};
}

function page<T>(items: T[], offset = 0, limit = 10) {
	const selected = items.slice(offset, offset + limit);
	return {
		items: selected,
		pagination: {
			offset,
			limit,
			total: items.length,
			nextOffset: offset + selected.length < items.length ? offset + selected.length : null,
		},
	};
}

function rejectUnexpectedFields(action: string, params: object, allowedFields: readonly string[]): void {
	const unexpected = Object.keys(params).filter(
		(field) =>
			field !== "action" &&
			!allowedFields.includes(field) &&
			(params as Record<string, unknown>)[field] !== undefined,
	);
	if (unexpected.length > 0) {
		throw new Error(`${action} does not accept field(s): ${unexpected.join(", ")}`);
	}
}

const ASSIGNMENT_STATUSES = [
	"created",
	"queued",
	"running",
	"reported",
	"completed",
	"failed",
	"cancelled",
	"interrupted",
	"stalled",
] as const;

const taskListParameters = Type.Object(
	{
		action: Type.Literal("list"),
		status: Type.Optional(StringEnum(ASSIGNMENT_STATUSES, { description: "Optional task status filter." })),
		role: Type.Optional(AgentRoleSchema),
		worktreeId: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 20 })),
	},
	{ additionalProperties: false },
);
const taskInspectParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		taskId: Type.String({ minLength: 1, description: "Task id (the assignment id) to inspect." }),
	},
	{ additionalProperties: false },
);
const taskParameters = Type.Union([taskListParameters, taskInspectParameters]);

/** Read-only task view. */
export function createTasksTool(getScheduler: () => TaskScheduler) {
	return defineTool({
		name: "tasks",
		label: "Tasks",
		description:
			"Read-only view of tasks (one task per assignment). `list` pages task summaries and optionally filters by status, role, or worktreeId; `inspect` returns one task by taskId. Create and operate tasks with subagents.create and subagents.send; subagents.stop cancels execution and subagents.close releases the agent session. Link planner-backed tasks with plannerPath; set skipPlanningReason when a direct worker needs no plan. Do not create a worker task for a blocked planner step. Every worker and planner assignment requires a passing reviewer assignment before its dependents release; after issues_found or incomplete, send the evidence to the same assignment with subagents.send, then create a new reviewer assignment and review again. Agent completion is separate from user acceptance.",
		exposure: "model-only",
		parameters: taskParameters,
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			const scheduler = getScheduler();
			switch (params.action) {
				case "list": {
					rejectUnexpectedFields(params.action, params, ["status", "role", "worktreeId", "offset", "limit"]);
					const tasks = scheduler
						.list()
						.filter(
							(task) =>
								(!params.status || task.status === params.status) &&
								(!params.role || task.request.role === params.role) &&
								(!params.worktreeId || task.worktreeId === params.worktreeId),
						);
					return result(
						page(
							tasks.map((task) => assignmentSummary(task)),
							params.offset,
							params.limit,
						),
					);
				}
				case "inspect": {
					rejectUnexpectedFields(params.action, params, ["taskId"]);
					if (!params.taskId) throw new Error("taskId is required");
					return result(assignmentSummary(scheduler.inspect(params.taskId), true));
				}
			}
		},
	});
}

function createSubagentParameters<TTaskFields extends TProperties>(taskFields: TTaskFields) {
	const subagentCreateScout = Type.Object(
		{
			action: Type.Literal("create"),
			...taskFields,
			role: AGENT_ROLE_SCHEMAS.scout,
			assignmentPacket: ScoutAssignmentPacketSchema,
		},
		{ additionalProperties: false },
	);
	const subagentCreatePlanner = Type.Object(
		{
			action: Type.Literal("create"),
			...taskFields,
			role: AGENT_ROLE_SCHEMAS.planner,
			assignmentPacket: PlannerAssignmentPacketSchema,
		},
		{ additionalProperties: false },
	);
	const subagentCreateReviewer = Type.Object(
		{
			action: Type.Literal("create"),
			...taskFields,
			role: AGENT_ROLE_SCHEMAS.reviewer,
			assignmentPacket: ReviewerCreatePacketSchema,
		},
		{ additionalProperties: false },
	);
	const subagentCreateDirectWorker = Type.Object(
		{
			action: Type.Literal("create"),
			...taskFields,
			role: AGENT_ROLE_SCHEMAS.worker,
			assignmentPacket: WorkerExecutionPacketSchema,
		},
		{ additionalProperties: false },
	);
	const subagentCreatePlannerWorker = Type.Object(
		{
			action: Type.Literal("create"),
			...taskFields,
			role: AGENT_ROLE_SCHEMAS.worker,
			planStepId: Type.String({ minLength: 1, maxLength: 100 }),
		},
		{ additionalProperties: false },
	);
	return Type.Union([
		subagentCreateScout,
		subagentCreatePlanner,
		subagentCreateReviewer,
		subagentCreateDirectWorker,
		subagentCreatePlannerWorker,
		subagentSendParameters,
		subagentStopParameters,
		subagentCloseParameters,
	]);
}

const optionalWorktreeTaskFields = {
	task: Type.String({ minLength: 1, maxLength: 16000 }),
	title: Type.Optional(Type.String({ minLength: 1, maxLength: 160 })),
	context: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	acceptance: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	dependsOn: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	plannerPath: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	skipPlanningReason: Type.Optional(
		Type.String({
			maxLength: 500,
			description:
				"Why this task needs no planner-backed plan. Only when creating the task; the declaration is persisted for review.",
		}),
	),
	scope: Type.Optional(Type.String({ maxLength: 4000 })),
	worktreeId: Type.Optional(
		Type.String({
			minLength: 1,
			maxLength: 200,
			description: "Worktree ID from worktree.list; omit only when worktree management is unavailable.",
		}),
	),
};
const requiredWorktreeTaskFields = {
	...optionalWorktreeTaskFields,
	worktreeId: Type.String({
		minLength: 1,
		maxLength: 200,
		description: "Required. Choose an ID from worktree.list; use root for the primary worktree.",
	}),
};
const subagentSendParameters = Type.Object(
	{
		action: Type.Literal("send"),
		taskId: Type.String({ minLength: 1, description: "Task id (the assignment id) to start or continue." }),
		message: Type.Optional(Type.String({ minLength: 1, maxLength: 16000 })),
		mode: Type.Optional(
			StringEnum(["steer", "queue"] as const, {
				description:
					"How a running assignment receives the message: steer injects it between tool calls (default), queue starts a new attempt after the current one ends.",
			}),
		),
	},
	{ additionalProperties: false },
);
const subagentStopParameters = Type.Object(
	{
		action: Type.Literal("stop"),
		taskId: Type.String({ minLength: 1, description: "Task id (the assignment id) to stop." }),
	},
	{ additionalProperties: false },
);
const subagentCloseParameters = Type.Object(
	{
		action: Type.Literal("close"),
		taskId: Type.String({ minLength: 1, description: "Task id (the assignment id) to close." }),
	},
	{ additionalProperties: false },
);
/** Reviewer packet with a model-facing description for its required review target. */
const ReviewerCreatePacketSchema = Type.Object(
	{
		...ReviewerAssignmentPacketSchema.properties,
		reviewedAssignmentId: Type.String({
			minLength: 1,
			description:
				"Task id (the assignment id) of the worker or planner task being reviewed; must be completed before the reviewer's report records the verdict.",
		}),
	},
	{ additionalProperties: false },
);

const subagentParameters = createSubagentParameters(optionalWorktreeTaskFields);
const subagentRequiredWorktreeParameters = createSubagentParameters(requiredWorktreeTaskFields);

/** Creates and operates tasks; each task is one assignment with one agent. */
export function createTaskSubagentTool(
	getScheduler: () => TaskScheduler,
	options: { requireWorktreeId?: boolean } = {},
) {
	const requireWorktreeId = options.requireWorktreeId === true;
	const parameters = requireWorktreeId ? subagentRequiredWorktreeParameters : subagentParameters;
	return defineTool({
		name: "subagents",
		label: "Subagent",
		description: requireWorktreeId
			? "Create and manage tasks, one assignment per task. Every `create` requires task, role, worktreeId from worktree.list, and a role-matched packet. Use worktreeId=root for the primary worktree. Scouts need a question, targets, evidence requirements, and findings topic; planners need goal, scope, inputs, and required outputs; for review, use role=reviewer with reviewedAssignmentId naming the worker or planner assignment, plus target/scope/acceptance/evidenceRequirements; use the reviewed assignment's worktree; the reviewer's report records the verdict instead of self-reporting; direct workers need a complete execution packet and skipPlanningReason when no plan is needed. `create` also accepts title, context, acceptance, dependsOn (task ids), plannerPath, and skipPlanningReason. For a planner-backed worker task, use role=worker and planStepId; omit assignmentPacket because the scheduler resolves it and rejects blocked steps or incomplete dependencies. `create` persists the child session but does not start a model run. `send` requires taskId; omit message to start a created task, or provide feedback to start or continue it. `stop` cancels execution; `close` releases the agent session without completing the task. Use the `tasks` tool to list or inspect tasks. Worker and planner tasks need a passing reviewer verdict before their dependents run; scout and reviewer tasks are not reviewed."
			: "Create and manage tasks, one assignment per task. Use `create` with task and role plus a role-matched packet: scouts need a question, targets, evidence requirements, and findings topic; planners need goal, scope, inputs, and required outputs; for review, use role=reviewer with reviewedAssignmentId naming the worker or planner assignment, plus target/scope/acceptance/evidenceRequirements; use the reviewed assignment's worktree; the reviewer's report records the verdict instead of self-reporting; direct workers need a complete execution packet and skipPlanningReason when no plan is needed. `create` also accepts title, context, acceptance, dependsOn (task ids), plannerPath, and skipPlanningReason. Optional scope narrows the task. Optional worktreeId selects its worktree; if omitted, the parent session's working directory is used. For a planner-backed worker task, use role=worker and planStepId; omit assignmentPacket because the scheduler resolves it and rejects blocked steps or incomplete dependencies. `create` persists the child session but does not start a model run. `send` requires taskId; omit message to start a created task, or provide feedback to start or continue it. `stop` cancels execution; `close` releases the agent session without completing the task. Use the `tasks` tool to list or inspect tasks. Worker and planner tasks need a passing reviewer verdict before their dependents run; scout and reviewer tasks are not reviewed.",
		exposure: "model-only",
		parameters,
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			const scheduler = getScheduler();
			switch (params.action) {
				case "create": {
					if (requireWorktreeId && !params.worktreeId) {
						throw new Error(
							"worktreeId is required; call worktree.list and choose an ID, or use root for the primary worktree",
						);
					}
					rejectUnexpectedFields(params.action, params, [
						"task",
						"title",
						"context",
						"acceptance",
						"dependsOn",
						"plannerPath",
						"skipPlanningReason",
						"role",
						"scope",
						"worktreeId",
						"planStepId",
						"assignmentPacket",
					]);
					if (!params.task?.trim()) throw new Error("task is required");
					if ("planStepId" in params === "assignmentPacket" in params)
						throw new Error("create requires either a planner-backed planStepId or a direct assignmentPacket");
					const task = await scheduler.createAssignment(
						{
							role: params.role,
							task: params.task,
							title: params.title,
							context: params.context,
							acceptance: params.acceptance,
							dependsOn: params.dependsOn,
							plannerPath: params.plannerPath,
							skipPlanningReason: params.skipPlanningReason,
							scope: params.scope,
							worktreeId: params.worktreeId,
							...(params.role === "worker" && "planStepId" in params ? { planStepId: params.planStepId } : {}),
							...("assignmentPacket" in params ? { assignmentPacket: params.assignmentPacket } : {}),
						},
						signal,
					);
					return result(assignmentSummary(task));
				}
				case "send": {
					rejectUnexpectedFields(params.action, params, ["taskId", "message"]);
					if (!params.taskId) throw new Error("taskId is required");
					const task = await scheduler.sendAssignment(
						params.taskId,
						params.message,
						signal,
						"mode" in params ? params.mode : undefined,
					);
					return result(assignmentSummary(task));
				}
				case "stop": {
					rejectUnexpectedFields(params.action, params, ["taskId"]);
					if (!params.taskId) throw new Error("taskId is required");
					return result(assignmentSummary(await scheduler.cancel(params.taskId)));
				}
				case "close": {
					rejectUnexpectedFields(params.action, params, ["taskId"]);
					if (!params.taskId) throw new Error("taskId is required");
					return result(assignmentSummary(await scheduler.closeAssignment(params.taskId)));
				}
			}
		},
	});
}
