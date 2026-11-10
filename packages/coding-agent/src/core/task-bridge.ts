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
	sendAssignment(id: string, message?: string): Promise<unknown>;
	cancel(id: string): Promise<unknown>;
}

/** Scheduler statuses that end a subtask, and the state each one leaves it in. */
const TERMINAL: Readonly<Record<string, Subtask["state"] | undefined>> = {
	completed: "succeeded",
	failed: "failed",
	// A restart interrupted the agent, but its context is alive; resume can still continue it.
	interrupted: "interrupted",
	stalled: "failed",
	cancelled: "cancelled",
};

/**
 * Creates a subtask and the agent that runs it, keeping both ids aligned. The subtask id is the
 * orchestration handle; the assignment id is what the scheduler owns, persisted on the subtask.
 */
export class TaskDispatcher {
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
		// The hard entry (5.3): workers implement a confirmed expectation that has an active slot;
		// scouts, planners and reviewers may still run while the lead drafts.
		if (input.role === "worker" && task.frozenAt === 0)
			throw new Error(`Task ${task.id} has no confirmed expectation; a worker waits for the user to freeze it`);
		if (input.role === "worker" && task.phase === "queued")
			throw new Error(`Task ${task.id} is queued waiting for an execution slot; a worker cannot start yet`);
		if (input.worktreeId && task.worktreeId && input.worktreeId !== task.worktreeId)
			throw new Error(
				`Subtask worktree ${input.worktreeId} does not match task ${task.id}'s worktree ${task.worktreeId}`,
			);
		const worktreeId = input.worktreeId ?? task.worktreeId;
		// A worker runs a step of the plan its planner wrote; the lead does not repeat the path.
		const plannerPath = input.plannerPath ?? (input.role === "worker" && input.ref ? task.plannerPath : undefined);
		const subtask = this.store.addSubtask({
			taskId: input.taskId,
			role: input.role,
			...(input.ref ? { ref: input.ref } : {}),
			...(worktreeId ? { worktreeId } : {}),
		});
		let assignmentId: string;
		try {
			const assignment = await this.gateway.createAssignment({
				role: input.role,
				task: input.task,
				...(input.ref ? { ref: input.ref } : {}),
				...(worktreeId ? { worktreeId } : {}),
				...(input.packet !== undefined ? { packet: input.packet } : {}),
				...(plannerPath ? { plannerPath } : {}),
			});
			this.store.setSubtaskAssignment(subtask.id, assignment.id);
			await this.gateway.sendAssignment(assignment.id);
			if (assignment.agentId) this.store.setSubtaskAgent(subtask.id, assignment.agentId);
			assignmentId = assignment.id;
		} catch (error) {
			// A subtask whose agent never started is a record of a dead end, not a queued one:
			// leaving it queued would let the UI show work that does not exist.
			this.store.moveSubtask(subtask.id, "failed");
			throw error;
		}
		this.store.moveSubtask(subtask.id, "running");
		// The first worker turns a ready task active; delivery and landing carry it further.
		if (input.role === "worker" && this.store.requireTask(input.taskId).phase === "ready")
			this.store.moveTask(input.taskId, "active");
		return { subtask: this.store.requireSubtask(subtask.id), assignmentId };
	}

	/** Stop a subtask through the scheduler and mark it cancelled. */
	async stop(subtaskId: string): Promise<Subtask> {
		const subtask = this.store.requireSubtask(subtaskId);
		if (subtask.assignmentId) await this.gateway.cancel(subtask.assignmentId);
		return this.store.moveSubtask(subtaskId, "cancelled");
	}

	/**
	 * Continues an interrupted subtask in its same agent: the subtask runs again and a message
	 * tells the assignment what to pick back up.
	 */
	async resume(subtaskId: string, message: string): Promise<Subtask> {
		const subtask = this.store.requireSubtask(subtaskId);
		if (subtask.state !== "interrupted")
			throw new Error(`Subtask ${subtaskId} is not interrupted (${subtask.state})`);
		if (!subtask.assignmentId) throw new Error(`Subtask ${subtaskId} has no scheduler assignment to resume`);
		await this.gateway.sendAssignment(subtask.assignmentId, message);
		return this.store.moveSubtask(subtaskId, "running");
	}

	/** The subtask a child session runs, when that session was started here. */
	subtaskByAgent(agentId: string): Subtask | undefined {
		return this.store.subtaskByAgent(agentId);
	}

	/** The scheduler assignment a subtask runs, if it was dispatched. */
	assignmentFor(subtaskId: string): string | undefined {
		return this.store.requireSubtask(subtaskId).assignmentId;
	}

	/** The subtask a scheduler assignment belongs to, if any. */
	subtaskFor(assignmentId: string): string | undefined {
		return this.store.subtaskByAssignment(assignmentId)?.id;
	}

	/**
	 * Applies a scheduler status to the subtask that assignment runs. Non-terminal statuses are
	 * ignored: a reported child is still working until it stops.
	 */
	finish(assignment: { id: string; status: string; agentId?: string }): Subtask | undefined {
		const subtaskId = this.store.subtaskByAssignment(assignment.id)?.id;
		if (!subtaskId) return undefined;
		const state = TERMINAL[assignment.status];
		if (!state) return undefined;
		const current = this.store.requireSubtask(subtaskId);
		if (current.state !== "running" && current.state !== "interrupted") return current;
		return this.store.moveSubtask(subtaskId, state);
	}
}
