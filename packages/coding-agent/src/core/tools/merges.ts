/** One tool for the merge queue: list what may land, and land it. */
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import { canLand, canRebase, canRequest, type MergeCandidate, mergeOrder } from "../merges.ts";

export interface MergeQueue {
	candidates(): MergeCandidate[];
	/** First gate: admit the branch to the landing flow. */
	request(landingId: string): Promise<void>;
	/** Rebase the admitted branch onto the current mainline; it then needs its own review. */
	rebase(landingId: string): Promise<{ state: "rebased" | "already_integrated"; message: string }>;
	/** Second gate: land a branch reviewed on the current mainline; returns the new commit. */
	land(landingId: string): Promise<{ commit: string }>;
}

export function createOrchestratorMergesTool(queue: MergeQueue) {
	return defineTool({
		name: "orchestrator_merges",
		label: "Orchestrator merges",
		description:
			"List the branches waiting to land, or act on one. `gate: request` admits a reviewed branch to the landing flow, `gate: rebase` moves it onto the current mainline so it can be reviewed again, and `gate: land` fast-forwards the mainline onto a branch reviewed on that mainline. Landing refuses a branch that was not checked after its rebase.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				action: Type.Union([Type.Literal("list"), Type.Literal("approve")]),
				/** Which gate: admit the branch, move it onto the mainline, or land it. */
				gate: Type.Optional(Type.Union([Type.Literal("request"), Type.Literal("rebase"), Type.Literal("land")])),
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
			const landingId = params.landingId;
			const candidate = queue.candidates().find((item) => item.landingId === landingId);
			const gate = params.gate ?? "land";
			if (gate === "request") {
				const admission = canRequest(candidate);
				if (!admission.admitted) throw new Error(admission.reason);
				await queue.request(landingId);
				return {
					content: [{ type: "text", text: JSON.stringify({ landingId, gate }) }],
					details: { landingId, gate },
				};
			}
			if (gate === "rebase") {
				const admission = canRebase(candidate);
				if (!admission.admitted) throw new Error(admission.reason);
				const rebased = await queue.rebase(landingId);
				return {
					content: [{ type: "text", text: JSON.stringify({ landingId, gate, state: rebased.state }) }],
					details: { landingId, gate, ...rebased },
				};
			}
			const admission = canLand(candidate);
			if (!admission.admitted) throw new Error(admission.reason);
			const landed = await queue.land(landingId);
			return {
				content: [{ type: "text", text: JSON.stringify({ landingId, commit: landed.commit }) }],
				details: landed,
			};
		},
	});
}
