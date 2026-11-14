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
	/**
	 * Start a fresh assignment carrying the full request `id` was created with (worktree, packet,
	 * plan link); `id` itself is untouched and the worktree keeps its code.
	 */
	recreate(id: string): Promise<{ id: string; agentId?: string }>;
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
	/** Assignments a rerun replaced; their late terminal events no longer describe the subtask. */
	private readonly retired = new Set<string>();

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
		/** Files this subtask writes; another unfinished task's lease on any of them refuses it. */
		claims?: string[];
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
		if (input.claims?.length) {
			const held = this.store.leaseHolder(task.id, input.claims);
			if (held)
				throw new Error(
					`File ${held.file} is in the lease of unfinished task ${held.task.id}（${held.task.title}）; wait until it releases or ask the root to arbitrate`,
				);
		}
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
			if (input.role === "worker" || input.role === "planner") this.store.clearTaskReview(input.taskId);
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

	/**
	 * Run the same subtask again with a new agent: a new assignment carries the same request, the
	 * subtask keeps its id with attempt + 1, and only then is the dead attempt's assignment retired
	 * and stopped. A failed recreation leaves the subtask bound to its old assignment and throws.
	 */
	async rerun(subtaskId: string, reason: string): Promise<{ subtask: Subtask; assignmentId: string }> {
		const subtask = this.store.requireSubtask(subtaskId);
		if (!subtask.assignmentId) throw new Error(`Subtask ${subtaskId} has no scheduler assignment to rerun`);
		if (subtask.state === "succeeded" || subtask.state === "cancelled")
			throw new Error(`Subtask ${subtaskId} is ${subtask.state}; only unfinished or failed work reruns`);
		const previous = subtask.assignmentId;
		const created = await this.gateway.recreate(previous);
		this.retired.add(previous);
		const rebound = this.store.rebindSubtask(subtaskId, created.id, created.agentId);
		// The dead attempt is stopped only when the scheduler still knows it; a vanished one has nothing to stop.
		await this.gateway.cancel(previous).catch(() => undefined);
		await this.gateway.sendAssignment(
			created.id,
			`上一次执行已终止并由新的 agent 接手（原因：${reason}）。代码保留在同一 worktree，先检查现状再继续。`,
		);
		return { subtask: rebound, assignmentId: created.id };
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
		if (this.retired.has(assignment.id)) return undefined;
		const subtaskId = this.store.subtaskByAssignment(assignment.id)?.id;
		if (!subtaskId) return undefined;
		const state = TERMINAL[assignment.status];
		if (!state) return undefined;
		const current = this.store.requireSubtask(subtaskId);
		if (current.state !== "running" && current.state !== "interrupted") return current;
		return this.store.moveSubtask(subtaskId, state);
	}
}
