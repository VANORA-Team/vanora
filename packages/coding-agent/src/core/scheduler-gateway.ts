/** The real gateway: turns a subtask the lead dispatched into a scheduler assignment. */

import type { AssignmentGateway } from "./task-bridge.ts";
import type { TaskRequest } from "./task-scheduler.ts";

/** The scheduler surface the gateway needs; the real TaskScheduler satisfies it. */
export interface SchedulerSurface {
	createAssignment(request: TaskRequest): Promise<{ id: string; agentId?: string }>;
	sendAssignment(id: string, message?: string, options?: { continueIdle?: boolean }): Promise<unknown>;
	cancel(id: string): Promise<unknown>;
	inspect(id: string): { status: string; request: TaskRequest };
}

/** Scheduler statuses whose agent may still be running and must be stopped before a rerun. */
const LIVE_STATUS: Record<string, true> = { created: true, queued: true, running: true, reported: true, stalled: true };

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
				...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
			};
			if (input.role === "worker" && input.ref) {
				if (!input.plannerPath) throw new Error("A worker subtask needs the planner path of its step");
				request.plannerPath = input.plannerPath;
				request.planStepId = input.ref;
				request.skipPlanningReason = "Planner-backed step";
			} else if (input.packet !== undefined) {
				request.assignmentPacket = input.packet as TaskRequest["assignmentPacket"];
				if (input.role === "worker")
					request.skipPlanningReason = "Direct implementation the lead specified within the frozen expectation";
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
			const previous = scheduler.inspect(id);
			if (LIVE_STATUS[previous.status]) await scheduler.cancel(id);
			const assignment = await scheduler.createAssignment(structuredClone(previous.request));
			return { id: assignment.id, ...(assignment.agentId ? { agentId: assignment.agentId } : {}) };
		},
	};
}
