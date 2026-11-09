/** Bridges the three-layer task model to the scheduler that actually runs agents. */

import type { TaskStore } from "./task-store.ts";
import type { Subtask } from "./task-tree.ts";

/** The scheduler operations the bridge needs; the real TaskScheduler satisfies it. */
export interface AssignmentGateway {
	createAssignment(input: {
		role: Subtask["role"];
		task: string;
		ref?: string;
		worktreeId?: string;
		/** Role-matched contract the lead derived for this subtask. */
		packet?: unknown;
		/** Plan file a planner-backed worker executes a step from. */
		plannerPath?: string;
	}): Promise<{ id: string; agentId?: string }>;
	cancel(id: string): Promise<unknown>;
}

/** Scheduler statuses that end a subtask, and the state each one leaves it in. */
const TERMINAL: Readonly<Record<string, Subtask["state"] | undefined>> = {
	completed: "succeeded",
	failed: "failed",
	interrupted: "failed",
	stalled: "failed",
	cancelled: "cancelled",
};

/**
 * Creates a subtask and the agent that runs it, keeping both ids aligned. The subtask id is the
 * orchestration handle; the assignment id is what the scheduler owns.
 */
export class TaskDispatcher {
	private readonly assignmentOf = new Map<string, string>();
	private readonly subtaskOf = new Map<string, string>();

	private readonly store: TaskStore;
	private readonly gateway: AssignmentGateway;

	constructor(store: TaskStore, gateway: AssignmentGateway) {
		this.store = store;
		this.gateway = gateway;
	}

	async dispatch(input: {
		taskId: string;
		role: Subtask["role"];
		task: string;
		ref?: string;
		worktreeId?: string;
		packet?: unknown;
		plannerPath?: string;
	}): Promise<{
		subtask: Subtask;
		assignmentId: string;
	}> {
		const task = this.store.requireTask(input.taskId);
		const worktreeId = input.worktreeId ?? task.worktreeId;
		const subtask = this.store.addSubtask({
			taskId: input.taskId,
			role: input.role,
			...(input.ref ? { ref: input.ref } : {}),
			...(worktreeId ? { worktreeId } : {}),
		});
		const assignment = await this.gateway.createAssignment({
			role: input.role,
			task: input.task,
			...(input.ref ? { ref: input.ref } : {}),
			...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
			...(input.packet !== undefined ? { packet: input.packet } : {}),
			...(input.plannerPath ? { plannerPath: input.plannerPath } : {}),
		});
		this.assignmentOf.set(subtask.id, assignment.id);
		this.subtaskOf.set(assignment.id, subtask.id);
		this.store.moveSubtask(subtask.id, "running");
		if (assignment.agentId) this.store.setSubtaskAgent(subtask.id, assignment.agentId);
		return { subtask: this.store.requireSubtask(subtask.id), assignmentId: assignment.id };
	}

	/** Stop a subtask through the scheduler and mark it cancelled. */
	async stop(subtaskId: string): Promise<Subtask> {
		const assignmentId = this.assignmentOf.get(subtaskId);
		if (assignmentId) await this.gateway.cancel(assignmentId);
		return this.store.moveSubtask(subtaskId, "cancelled");
	}

	/** The task store this dispatcher owns. */
	ownerStore(): TaskStore {
		return this.store;
	}

	/** The subtask a child session runs, when that session was started here. */
	subtaskByAgent(agentId: string): Subtask | undefined {
		return this.store.subtaskByAgent(agentId);
	}

	/** The scheduler assignment a subtask runs, if it was dispatched. */
	assignmentFor(subtaskId: string): string | undefined {
		return this.assignmentOf.get(subtaskId);
	}

	/** The subtask a scheduler assignment belongs to, if any. */
	subtaskFor(assignmentId: string): string | undefined {
		return this.subtaskOf.get(assignmentId);
	}

	/**
	 * Applies a scheduler status to the subtask that assignment runs. Non-terminal statuses are
	 * ignored: a reported child is still working until it stops.
	 */
	finish(assignment: { id: string; status: string; agentId?: string }): Subtask | undefined {
		const subtaskId = this.subtaskOf.get(assignment.id);
		if (!subtaskId) return undefined;
		const state = TERMINAL[assignment.status];
		if (!state) return undefined;
		const current = this.store.requireSubtask(subtaskId);
		if (current.state === "succeeded" || current.state === "failed" || current.state === "cancelled") return current;
		return this.store.moveSubtask(subtaskId, state);
	}
}
