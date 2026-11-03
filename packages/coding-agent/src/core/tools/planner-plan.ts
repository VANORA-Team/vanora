import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import type { PlannerPlan, PlannerPlanIdentity, PlannerPlanStore } from "../planner-plan.ts";

const StepInputSchema = Type.Object(
	{
		id: Type.String({ minLength: 1, maxLength: 100 }),
		description: Type.String({ minLength: 1, maxLength: 4000 }),
		dependencies: Type.Array(Type.String({ minLength: 1, maxLength: 100 }), { maxItems: 100 }),
	},
	{ additionalProperties: false },
);

export function createPlannerPlanTool(
	store: PlannerPlanStore,
	identity: PlannerPlanIdentity | (() => PlannerPlanIdentity),
) {
	return defineTool({
		name: "planner_plan",
		label: "Planner plan",
		description:
			"Create an append-only plan or a new version on the current root-session branch. Only the planner identity that owns this tool may write; every role may list or inspect plans. Persisting a plan does not approve it or authorize task execution. Use list/inspect to cite earlier plans.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				action: StringEnum(["write", "list", "inspect"] as const),
				planId: Type.Optional(Type.String({ minLength: 1 })),
				id: Type.Optional(Type.String({ minLength: 1 })),
				goal: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
				steps: Type.Optional(Type.Array(StepInputSchema, { minItems: 1, maxItems: 200 })),
				risks: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
				evidence: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal): Promise<AgentToolResult<PlannerPlan | PlannerPlan[] | undefined>> {
			signal?.throwIfAborted();
			const caller = typeof identity === "function" ? identity() : identity;
			let result: PlannerPlan | PlannerPlan[] | undefined;
			switch (params.action) {
				case "write":
					if (!params.goal || !params.steps || !params.risks || !params.evidence) {
						throw new Error("write requires goal, steps, risks, and evidence");
					}
					result = store.write(
						caller,
						{ goal: params.goal, steps: params.steps, risks: params.risks, evidence: params.evidence },
						params.planId,
					);
					break;
				case "list":
					if (params.id || params.goal || params.steps || params.risks || params.evidence || params.planId) {
						throw new Error("list accepts no plan fields");
					}
					result = store.list(caller);
					break;
				case "inspect":
					if (!params.id) throw new Error("inspect requires id");
					result = store.inspect(caller, params.id);
					break;
			}
			return { content: [{ type: "text", text: JSON.stringify(result ?? null) }], details: result };
		},
	});
}
