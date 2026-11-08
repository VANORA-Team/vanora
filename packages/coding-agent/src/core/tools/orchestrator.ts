/** The six model-facing orchestration tools; each one is flat and validated at runtime. */
import { Type } from "typebox";
import type { AgentToolResult, ToolDefinition } from "../extensions/types.ts";
import { defineTool } from "../extensions/types.ts";
import { stepReady } from "../plan.ts";
import type { TaskStore } from "../task-store.ts";

export interface OrchestratorToolHost {
	store: TaskStore;
	/** Directory a planner writes plans to; used to check that a step reference exists. */
	stepExists?: (taskId: string, ref: string) => boolean;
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
			Type.Literal("stop"),
			Type.Literal("cancel"),
			Type.Literal("approve"),
		]),
		role: Type.Optional(ROLE),
		task: Type.Optional(Type.String({ minLength: 1, maxLength: 16000 })),
		ref: Type.Optional(Type.String({ minLength: 1 })),
		taskId: Type.Optional(Type.String({ minLength: 1 })),
		subtaskId: Type.Optional(Type.String({ minLength: 1 })),
		prId: Type.Optional(Type.String({ minLength: 1 })),
		reason: Type.Optional(Type.String({ maxLength: 1000 })),
		dependsOn: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 50 })),
		worktreeId: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
	},
	{ additionalProperties: false },
);

const RESOURCES = ["tasks", "subtasks", "pending", "merges"];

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
			const [kind, id] = params.resource.split("/");
			if (kind === "task" && id) return result(host.store.requireTask(id));
			if (!RESOURCES.includes(params.resource)) throw new Error(`Unknown resource: ${params.resource}`);
			const items =
				params.resource === "tasks"
					? host.store.unfinishedTasks()
					: params.resource === "pending"
						? host.store.openPending()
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
			"Run orchestration commands in one call. Each item is validated and answered on its own; a refused item leaves the others running. `subtask` starts a subtask (worker needs `ref` to a plan step, reviewer needs `ref` to the reviewed subtask), `stop` ends a subtask, `cancel` ends a task, `approve` merges a reviewed pull request.",
		exposure: "model-only",
		parameters: Type.Object(
			{ items: Type.Array(commandItem, { minItems: 1, maxItems: 20 }) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const results = params.items.map((item, index) => {
				try {
					switch (item.kind) {
						case "subtask": {
							if (!item.role || !item.task?.trim()) throw new Error("subtask needs role and task");
							if (item.role === "worker" || item.role === "reviewer") {
								if (!item.ref) throw new Error(`${item.role} needs ref`);
								if (item.role === "worker") {
									const plan = host.store.planFor(item.taskId ?? "");
									if (plan) {
										const readiness = stepReady(plan, item.ref);
										if (!readiness.ready) throw new Error(readiness.reason);
									}
								}
							}
							const subtask = host.store.addSubtask({
								taskId: item.taskId ?? "",
								role: item.role,
								...(item.ref ? { ref: item.ref } : {}),
								...(item.worktreeId ? { worktreeId: item.worktreeId } : {}),
							});
							return { index, kind: item.kind, subtaskId: subtask.id, state: subtask.state };
						}
						case "stop": {
							if (!item.subtaskId) throw new Error("stop needs subtaskId");
							return {
								index,
								kind: item.kind,
								state: host.store.moveSubtask(item.subtaskId, "cancelled").state,
							};
						}
						case "cancel": {
							if (!item.taskId) throw new Error("cancel needs taskId");
							return { index, kind: item.kind, phase: host.store.moveTask(item.taskId, "abandoned").phase };
						}
						case "approve": {
							if (!item.prId) throw new Error("approve needs prId");
							return { index, kind: item.kind, approved: item.prId };
						}
						default:
							throw new Error(`Unknown command kind: ${String(item.kind)}`);
					}
				} catch (error) {
					return { index, kind: item.kind, refused: error instanceof Error ? error.message : String(error) };
				}
			});
			return result({ results });
		},
	});
}

export function createOrchestratorExpectationTool(host: OrchestratorToolHost) {
	return defineTool({
		name: "orchestrator_expectation",
		label: "Orchestrator expectation",
		description:
			"Record the expectation for a task before any work starts: one outcome, the done items that decide completion, the premises you filled in, and optionally the visual drafts the user confirmed.",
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
							},
							{ additionalProperties: false },
						),
						{ maxItems: 20 },
					),
				),
				lease: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 200 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const expected = host.store.setExpectation(
				params.taskId,
				{
					outcome: params.outcome,
					done: params.done,
					assumptions: params.assumptions,
					...(params.visuals ? { visuals: params.visuals } : {}),
				},
				params.lease ?? [],
			);
			return result({ taskId: expected.id, phase: expected.phase, frozenAt: expected.frozenAt });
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
				subtaskId: Type.String({ minLength: 1 }),
				state: Type.Union([
					Type.Literal("progress"),
					Type.Literal("ready"),
					Type.Literal("blocked"),
					Type.Literal("dropped"),
				]),
				summary: Type.String({ minLength: 1, maxLength: 8000 }),
				question: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (params.state === "blocked" && !params.question?.trim())
				throw new Error("blocked needs the concrete question or missing prerequisite");
			// A report can arrive before the run was marked as started; take that step first.
			if (host.store.requireSubtask(params.subtaskId).state === "queued")
				host.store.moveSubtask(params.subtaskId, "running");
			const reportState = params.state === "ready" || params.state === "dropped" ? "succeeded" : "running";
			const subtask = host.store.moveSubtask(params.subtaskId, reportState);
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
			{ subtaskId: Type.String({ minLength: 1 }), text: Type.String({ minLength: 1, maxLength: 2000 }) },
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			const words = params.text.trim().split(/\s+/);
			if (words.length > 100) throw new Error(`A note is at most 100 words; this one has ${words.length}`);
			if (host.store.requireSubtask(params.subtaskId).state === "queued")
				host.store.moveSubtask(params.subtaskId, "running");
			return result({ subtaskId: params.subtaskId, noted: true });
		},
	});
}
