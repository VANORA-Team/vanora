/** One tool for the merge queue: list what may land, and ask the user to approve it. */
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import { canLand, canRequest, type MergeCandidate, mergeOrder } from "../merges.ts";
import type { TaskStore } from "../task-store.ts";
import type { PendingItem } from "../task-tree.ts";

export interface MergeQueue {
	candidates(): MergeCandidate[];
	/** First gate: admit the branch to the landing flow. */
	request(landingId: string): Promise<void>;
	/** Rebase the admitted branch onto the current mainline; it then needs its own review. */
	rebase(landingId: string): Promise<{ state: "rebased" | "already_integrated"; message: string }>;
	/** Second gate: land a branch reviewed on the current mainline; returns the new commit. */
	land(landingId: string): Promise<{ commit: string }>;
}

/**
 * Ask the user to approve a landing's next gate; nothing executes until they answer. Which gate
 * follows is decided by the landing, not the caller: a branch the user never admitted asks for
 * `landing_request`, a branch that re-checked after its rebase asks for `landing_land`.
 */
export function raiseLandingApproval(store: TaskStore, landingId: string): PendingItem {
	const landing = store.requireLanding(landingId);
	for (const open of store.openPending()) {
		if (open.landingId === landingId && (open.kind === "landing_request" || open.kind === "landing_land"))
			throw new Error(`Landing ${landingId} is already waiting for the user's approval`);
	}
	const kind = landing.requestedAt ? "landing_land" : "landing_request";
	const candidate: MergeCandidate = {
		landingId: landing.id,
		taskId: landing.taskId,
		priority: store.requireTask(landing.taskId).priority,
		checkedAt: landing.checkedAt,
		state: landing.state,
	};
	const admission = kind === "landing_request" ? canRequest(candidate) : canLand(candidate);
	if (!admission.admitted) throw new Error(admission.reason);
	const task = store.requireTask(landing.taskId);
	return store.addPending({
		taskId: landing.taskId,
		category: "acceptance",
		kind,
		landingId: landing.id,
		question:
			kind === "landing_request"
				? `第一道合并闸门：批准把任务「${task.title}」的分支（landing ${landing.id}）纳入合并流程？批准后会自动 rebase 并派 reviewer 复查。`
				: `第二道合并闸门：任务「${task.title}」的分支（landing ${landing.id}）复查已通过，批准合并进主线？`,
		options: [
			{ id: "o1", label: "批准" },
			{ id: "o2", label: "修改" },
		],
		blocking: "task",
	});
}

export function createOrchestratorMergesTool(queue: MergeQueue, store: TaskStore) {
	return defineTool({
		name: "orchestrator_merges",
		label: "Orchestrator merges",
		description:
			"List the branches waiting to land, or ask the user to approve one. Approval is a decision the user makes, not something this tool executes: `approve` raises the pending decision for the landing's next gate. Once approved, the flow runs on its own — rebase, a reviewer re-check, then the second approval that lands the branch.",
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
			const pending = raiseLandingApproval(store, params.landingId);
			return {
				content: [{ type: "text", text: JSON.stringify({ landingId: pending.landingId, gate: pending.kind }) }],
				details: { landingId: pending.landingId, gate: pending.kind, pendingId: pending.id },
			};
		},
	});
}
