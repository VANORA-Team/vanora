import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import type { PlannerPlanAction, PlannerPlanArtifact, PlannerPlanIdentity, PlannerPlanStore } from "../planner-plan.ts";

const ALL_ACTIONS = ["write", "list", "inspect"] as const;

function rejectUnexpectedFields(
	action: string,
	params: Record<string, unknown>,
	allowedFields: readonly string[],
): void {
	const unexpected = Object.keys(params).filter(
		(field) => field !== "action" && !allowedFields.includes(field) && params[field] !== undefined,
	);
	if (unexpected.length > 0) {
		throw new Error(
			`${action} does not accept field(s): ${unexpected.join(", ")}. Accepted fields: ${allowedFields.join(", ")}.`,
		);
	}
}

const VerificationSchema = Type.Object(
	{
		command: Type.String({ minLength: 1, maxLength: 2000 }),
		expected: Type.String({ minLength: 1, maxLength: 4000 }),
	},
	{ additionalProperties: false },
);

const StepInputSchema = Type.Object(
	{
		id: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
		readiness: Type.Optional(StringEnum(["ready", "needs_root_decision"] as const)),
		rootDecisionIds: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 100 }), { maxItems: 100 })),
		goal: Type.String({ minLength: 1, maxLength: 4000 }),
		files: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
		symbols: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
		instructions: Type.Optional(Type.String({ maxLength: 4000 })),
		scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
		constraints: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
		dependencies: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 100 }), { maxItems: 100 })),
		acceptance: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
		verification: Type.Optional(Type.Array(VerificationSchema, { maxItems: 100 })),
	},
	{ additionalProperties: false },
);

const RootDecisionSchema = Type.Object(
	{
		id: Type.String({ minLength: 1, maxLength: 100 }),
		kind: StringEnum(["missing_evidence", "ambiguous_intent"] as const),
		issue: Type.String({ minLength: 1, maxLength: 4000 }),
		whyBlocked: Type.String({ minLength: 1, maxLength: 4000 }),
		rootAction: StringEnum(["gather_evidence", "clarify_intent"] as const),
		requiredInput: Type.String({ minLength: 1, maxLength: 4000 }),
		evidence: Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 }),
	},
	{ additionalProperties: false },
);

const writeParameters = Type.Object(
	{
		action: Type.Literal("write"),
		goal: Type.String({ minLength: 1, maxLength: 4000 }),
		steps: Type.Optional(Type.Array(StepInputSchema, { maxItems: 200 })),
		rootDecisions: Type.Optional(Type.Array(RootDecisionSchema, { maxItems: 100 })),
		risks: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
		evidence: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
	},
	{ additionalProperties: false },
);
const listParameters = Type.Object(
	{
		action: Type.Literal("list"),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
	},
	{ additionalProperties: false },
);
const inspectParameters = Type.Object(
	{ action: Type.Literal("inspect"), path: Type.String({ minLength: 1, maxLength: 500 }) },
	{ additionalProperties: false },
);
const allParameters = Type.Union([writeParameters, listParameters, inspectParameters]);

export function createPlannerPlanTool(
	store: PlannerPlanStore,
	identity: PlannerPlanIdentity | (() => PlannerPlanIdentity),
	actions: readonly PlannerPlanAction[] = ALL_ACTIONS,
	onWrite?: (plan: PlannerPlanArtifact) => void,
) {
	const actionSchemas = [];
	if (actions.includes("write")) actionSchemas.push(writeParameters);
	if (actions.includes("list")) actionSchemas.push(listParameters);
	if (actions.includes("inspect")) actionSchemas.push(inspectParameters);
	if (actionSchemas.length === 0) throw new Error("Planner plan tools require at least one allowed action");
	const parameters = Type.Union(actionSchemas) as typeof allParameters;
	return defineTool<typeof parameters, unknown>({
		name: "planner_plan",
		label: "Planner plan",
		description: actions.includes("write")
			? "Plans are optional. Write a goal and any useful steps, then use list or inspect to read the result. A saved plan does not block other work. Same title overwrites; normalized filename collisions get a numeric suffix."
			: "Use list with optional offset/limit or inspect with a path to read a plan.",
		...(actions.includes("write")
			? {
					promptGuidelines: [
						"Include only the detail that helps execute this task; workers can fill gaps from the request and repository context.",
					],
				}
			: {}),
		exposure: "model-only",
		parameters,
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			const caller = typeof identity === "function" ? identity() : identity;
			if (!actions.includes(params.action)) {
				throw new Error(`Action ${params.action} is unavailable; allowed actions: ${actions.join(", ")}.`);
			}
			switch (params.action) {
				case "write": {
					rejectUnexpectedFields(params.action, params, ["goal", "steps", "rootDecisions", "risks", "evidence"]);
					const plan = store.write(caller, {
						goal: params.goal,
						steps: params.steps ?? [],
						rootDecisions: params.rootDecisions ?? [],
						risks: params.risks ?? [],
						evidence: params.evidence ?? [],
					});
					onWrite?.(plan);
					const summary = {
						title: plan.title,
						path: plan.path,
						updatedAt: plan.updatedAt,
						status: plan.status,
						steps: plan.steps.length,
						blockedSteps: plan.steps.filter((step) => step.readiness === "needs_root_decision").length,
					};
					return { content: [{ type: "text", text: JSON.stringify(summary) }], details: summary };
				}
				case "list": {
					rejectUnexpectedFields(params.action, params, ["offset", "limit"]);
					const plans = store.list(caller);
					const offset = params.offset ?? 0;
					const limit = params.limit ?? 20;
					const items = plans.slice(offset, offset + limit);
					const page = {
						total: plans.length,
						offset,
						limit,
						nextOffset: offset + items.length < plans.length ? offset + items.length : null,
						items,
					};
					return { content: [{ type: "text", text: JSON.stringify(page) }], details: page };
				}
				case "inspect": {
					if (!params.path) throw new Error("inspect requires path");
					rejectUnexpectedFields(params.action, params, ["path"]);
					const plan = store.inspect(caller, params.path);
					return plan
						? { content: [{ type: "text", text: plan.markdown }], details: plan }
						: { content: [{ type: "text", text: "null" }], details: undefined };
				}
			}
		},
	});
}
