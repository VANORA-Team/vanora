/**
 * Native goal tools. The definitions are registered by the session and are only declared while a
 * goal is active; the session owns persistence and continuation.
 */

import { type Static, Type } from "typebox";
import type { ToolDefinition } from "../extensions/types.ts";
import type { GoalState } from "../goal.ts";

const emptyParameters = Type.Object({}, { additionalProperties: false });

const createGoalParameters = Type.Object(
	{
		objective: Type.String({ description: "The concrete objective to pursue as an active thread goal." }),
	},
	{ additionalProperties: false },
);

const updateGoalParameters = Type.Object(
	{
		status: Type.Literal("complete", { description: "Only complete is accepted." }),
	},
	{ additionalProperties: false },
);

export type CreateGoalParameters = Static<typeof createGoalParameters>;
export type UpdateGoalParameters = Static<typeof updateGoalParameters>;

/** The session methods the goal tools call. */
export interface GoalToolHost {
	getGoal(): GoalState | null;
	createGoal(objective: string): GoalState;
	completeGoal(): GoalState | null;
}

function goalError(text: string) {
	return { content: [{ type: "text" as const, text }], details: undefined, isError: true as const };
}

export function createGoalToolDefinitions(host: GoalToolHost): ToolDefinition[] {
	return [
		{
			name: "get_goal",
			label: "Get Goal",
			description: "Read the current active thread goal.",
			promptSnippet: "Read the current goal objective",
			promptGuidelines: [
				"Only call get_goal when the current objective is needed; continuation messages already include it.",
			],
			parameters: emptyParameters,
			annotations: { readOnlyHint: true },
			defaultActive: false,
			async execute() {
				const goal = host.getGoal();
				if (!goal) return goalError("No goal is set.");
				return { content: [{ type: "text" as const, text: JSON.stringify(goal) }], details: { goal } };
			},
		},
		{
			name: "create_goal",
			label: "Create Goal",
			description:
				"Create or replace a goal only when explicitly requested. A goal must define an outcome, verification evidence, constraints, boundaries, iteration policy, and blocked stop condition.",
			promptSnippet: "Create a durable, evidence-checkable goal only when explicitly requested",
			promptGuidelines: [
				"Use create_goal only when the user explicitly asks to set, start, change, or replace a goal.",
				"Do not infer goals from ordinary one-off coding tasks.",
				"Make the objective self-contained and include outcome, verification surface, constraints, boundaries, iteration policy, and blocked stop condition.",
				"Use this shape when possible: <desired end state>, verified by <specific evidence>, while preserving <constraints>. Use <allowed scope/tools> and avoid <forbidden scope>. Between iterations, choose the next action and re-check evidence. If blocked, stop with evidence, attempted paths, blocker, and next input needed.",
				"Ask for clarification if missing success criteria or boundaries materially affect the contract.",
			],
			parameters: createGoalParameters,
			defaultActive: false,
			async execute(_toolCallId, params: CreateGoalParameters) {
				const objective = params.objective.trim();
				if (!objective) return goalError("objective is required.");
				const goal = host.createGoal(objective);
				return { content: [{ type: "text" as const, text: JSON.stringify(goal) }], details: { goal } };
			},
		},
		{
			name: "update_goal",
			label: "Update Goal",
			description: "Mark the current goal complete after a strict evidence-based completion audit.",
			promptSnippet: "Mark the current goal complete after verifying every requirement",
			promptGuidelines: [
				"Use update_goal only when the objective is fully achieved and verified against concrete evidence.",
				"Do not use update_goal to pause, resume, or abandon a goal.",
			],
			parameters: updateGoalParameters,
			defaultActive: false,
			async execute(_toolCallId, params: UpdateGoalParameters) {
				if (params.status !== "complete") return goalError("update_goal only accepts status=complete.");
				const goal = host.completeGoal();
				if (!goal) return goalError("No goal is set.");
				return {
					content: [{ type: "text" as const, text: JSON.stringify(goal) }],
					details: { goal },
				};
			},
		},
	];
}
