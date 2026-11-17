/** The real gateway: turns a subtask the lead dispatched into a scheduler assignment. */

import type { AssignmentGateway } from "./task-bridge.ts";
import type { Assignment, TaskRequest } from "./task-scheduler.ts";

/** What the gateway reads back from an assignment to start it again. */
export type RecreatableAssignment = Pick<
	Assignment,
	| "status"
	| "request"
	| "worktreeId"
	| "scope"
	| "plannerPath"
	| "planStepId"
	| "skipPlanningReason"
	| "assignmentPacket"
>;

/** The scheduler surface the gateway needs; the real TaskScheduler satisfies it. */
export interface SchedulerSurface {
	createAssignment(request: TaskRequest): Promise<{ id: string; agentId?: string }>;
	sendAssignment(id: string, message?: string, options?: { continueIdle?: boolean }): Promise<unknown>;
	cancel(id: string): Promise<unknown>;
	inspect(id: string): RecreatableAssignment;
}

/**
 * The request that created an assignment. The stored `request` only keeps the brief; the worktree,
 * plan link and contract live on the assignment itself. A planner-backed worker resolves its packet
 * from the plan again, every other assignment carries the packet it was created with.
 */
function requestOf(assignment: RecreatableAssignment): TaskRequest {
	const plannerBacked =
		assignment.request.role === "worker" &&
		assignment.plannerPath !== undefined &&
		assignment.planStepId !== undefined;
	return {
		...structuredClone(assignment.request),
		...(assignment.worktreeId ? { worktreeId: assignment.worktreeId } : {}),
		...(assignment.scope ? { scope: assignment.scope } : {}),
		...(assignment.plannerPath ? { plannerPath: assignment.plannerPath } : {}),
		...(assignment.planStepId ? { planStepId: assignment.planStepId } : {}),
		...(assignment.skipPlanningReason ? { skipPlanningReason: assignment.skipPlanningReason } : {}),
		...(plannerBacked || !assignment.assignmentPacket
			? {}
			: { assignmentPacket: structuredClone(assignment.assignmentPacket) }),
	};
}

/**
 * A worker runs a plan step or, for direct implementation, the packet the lead wrote; every other
 * role carries the packet the lead derived.
 */
export function createSchedulerGateway(getScheduler: () => SchedulerSurface): AssignmentGateway {
	return {
		async createAssignment(input) {
			const request: TaskRequest = {
				role: input.role,
				task: input.task,
				...(input.ownerTaskId ? { ownerTaskId: input.ownerTaskId } : {}),
				...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
			};
			if (input.role === "worker" && input.ref && input.plannerPath) {
				request.plannerPath = input.plannerPath;
				request.planStepId = input.ref;
				request.skipPlanningReason = "Planner-backed step";
			} else {
				if (input.ref) request.scope = input.ref;
				if (input.packet !== undefined) request.assignmentPacket = input.packet as TaskRequest["assignmentPacket"];
				if (input.role === "worker" && input.packet !== undefined)
					request.skipPlanningReason = "Direct worker assignment";
			}
			const assignment = await getScheduler().createAssignment(request);
			return { id: assignment.id, ...(assignment.agentId ? { agentId: assignment.agentId } : {}) };
		},
		// Dispatch and resume are explicit: a settled assignment starts its next attempt.
		sendAssignment(id, message) {
			return getScheduler().sendAssignment(id, message, { continueIdle: true });
		},
		cancel(id) {
			return getScheduler().cancel(id);
		},
		async recreate(id) {
			const scheduler = getScheduler();
			const assignment = await scheduler.createAssignment(requestOf(scheduler.inspect(id)));
			return { id: assignment.id, ...(assignment.agentId ? { agentId: assignment.agentId } : {}) };
		},
	};
}
