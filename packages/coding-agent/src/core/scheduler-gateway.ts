/** The real gateway: turns a subtask the lead dispatched into a scheduler assignment. */

import type { AssignmentGateway } from "./task-bridge.ts";
import type { TaskRequest } from "./task-scheduler.ts";

/** The scheduler surface the gateway needs; the real TaskScheduler satisfies it. */
export interface SchedulerSurface {
	createAssignment(request: TaskRequest): Promise<{ id: string; agentId?: string }>;
	sendAssignment(id: string, message?: string): Promise<unknown>;
	cancel(id: string): Promise<unknown>;
}

/** A worker runs a plan step; every other role carries the packet the lead derived. */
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
			}
			const assignment = await getScheduler().createAssignment(request);
			return { id: assignment.id, ...(assignment.agentId ? { agentId: assignment.agentId } : {}) };
		},
		sendAssignment(id, message) {
			return getScheduler().sendAssignment(id, message);
		},
		cancel(id) {
			return getScheduler().cancel(id);
		},
	};
}
