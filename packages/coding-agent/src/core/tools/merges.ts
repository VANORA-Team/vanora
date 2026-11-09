/** One tool for the merge queue: list what may land, and land it. */
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import { canLand, type MergeCandidate, mergeOrder } from "../merges.ts";

export interface MergeQueue {
	candidates(): MergeCandidate[];
	/** Land a checked branch; returns the new mainline commit or throws. */
	land(landingId: string): Promise<{ commit: string }>;
}

export function createOrchestratorMergesTool(queue: MergeQueue) {
	return defineTool({
		name: "orchestrator_merges",
		label: "Orchestrator merges",
		description:
			"List the branches waiting to land, or land one. Landing rebases onto the current mainline, fast-forwards it, and refuses a branch that was not checked on that mainline.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				action: Type.Union([Type.Literal("list"), Type.Literal("approve")]),
				landingId: Type.Optional(Type.String({ minLength: 1 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params): Promise<AgentToolResult<unknown>> {
			if (params.action === "list") {
				const order = mergeOrder(queue.candidates());
				return { content: [{ type: "text", text: JSON.stringify({ items: order }) }], details: { items: order } };
			}
			if (!params.landingId) throw new Error("approve needs landingId");
			const candidate = queue.candidates().find((item) => item.landingId === params.landingId);
			const admission = canLand(candidate);
			if (!admission.admitted) throw new Error(admission.reason);
			const landed = await queue.land(params.landingId);
			return {
				content: [{ type: "text", text: JSON.stringify({ landingId: params.landingId, commit: landed.commit }) }],
				details: landed,
			};
		},
	});
}
