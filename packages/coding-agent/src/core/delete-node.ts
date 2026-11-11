/** Deleting a task, one of its worktrees, or one of its sub agents; the parent takes its children. */
import type { TaskStore } from "./task-store.ts";
import type { Subtask } from "./task-tree.ts";

export interface DeleteNodeHost {
	store: TaskStore;
	/** Ask a subtask's agent to stop; returns without waiting for its run to end. */
	stopSubtask?: (subtaskId: string) => Promise<void>;
	/**
	 * Throws why a worktree cannot be removed (in use by anything but the `stopping` assignments,
	 * uncommitted changes, ...), before anything is stopped.
	 */
	checkWorktreeRemovable?: (worktreeId: string, stopping: readonly string[]) => Promise<void>;
	/** Remove a worktree once every run already asked to stop in it has ended; live work refuses it. */
	removeWorktree?: (worktreeId: string) => Promise<void>;
	/** Ask a task's lead to stop; returns without waiting for its run to end. */
	cancelTask?: (requestId: string) => Promise<void>;
	/** Close an agent's session and drop it from every listing; its assignment stays on record. */
	removeAgent?: (assignmentId: string) => Promise<void>;
}

/**
 * `assignmentId` names a sub agent by the assignment it runs: a subtask's agent, or one no subtask
 * owns (a root scout); a task's lead goes only with its task.
 */
export type DeleteTarget =
	| { taskId: string }
	| { subtaskId: string }
	| { worktreeId: string }
	| { assignmentId: string };

export interface DeleteResult {
	deleted: true;
	taskId?: string;
	subtaskId?: string;
	worktreeId?: string;
	assignmentId?: string;
}

const LIVE_SUBTASK: Record<string, true> = { queued: true, running: true, interrupted: true };

/** Assignments of the live subtasks a deletion stops. */
function stoppingAssignments(subtasks: readonly Subtask[]): string[] {
	return subtasks.flatMap((subtask) =>
		LIVE_SUBTASK[subtask.state] && subtask.assignmentId ? [subtask.assignmentId] : [],
	);
}

/**
 * Delete the named node. A task must have finished first (done or abandoned); its worktree and sub
 * agents go with it. A worktree takes the sub agents that work in it; the root worktree stays.
 * Every refusal is decided before any sub agent is stopped.
 */
export async function deleteNode(host: DeleteNodeHost, target: DeleteTarget): Promise<DeleteResult> {
	if ("taskId" in target) {
		const task = host.store.requireTask(target.taskId);
		if (task.phase !== "done" && task.phase !== "abandoned")
			throw new Error(`Task ${task.id} is ${task.phase}; only a done or abandoned task can be deleted`);
		const subtasks = host.store.subtasksOf(task.id);
		const worktrees = new Set<string>();
		if (task.worktreeId) worktrees.add(task.worktreeId);
		for (const landing of host.store.listLandings()) {
			if (landing.taskId === task.id) worktrees.add(landing.worktreeId);
		}
		for (const subtask of subtasks) if (subtask.worktreeId) worktrees.add(subtask.worktreeId);
		worktrees.delete("root");
		const stopping = stoppingAssignments(subtasks);
		for (const worktreeId of worktrees) {
			requireNoUnfinishedOwner(host, worktreeId);
			await host.checkWorktreeRemovable?.(worktreeId, stopping);
		}
		// Every agent of the task is asked to stop first; removal then waits for those runs to end.
		for (const subtask of subtasks) if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
		await host.cancelTask?.(task.leadAssignmentId ?? task.requestId);
		for (const worktreeId of worktrees) await host.removeWorktree?.(worktreeId);
		host.store.removeTask(task.id);
		return { deleted: true, taskId: task.id };
	}
	if ("assignmentId" in target) {
		const subtask = host.store.subtaskByAssignment(target.assignmentId);
		if (subtask) return deleteNode(host, { subtaskId: subtask.id });
		const led = host.store.taskByLeadAssignment(target.assignmentId);
		if (led) throw new Error(`This agent is the lead of task ${led.id}（${led.title}）; delete the task instead`);
		if (!host.removeAgent) throw new Error("This session cannot remove agents");
		await host.removeAgent(target.assignmentId);
		return { deleted: true, assignmentId: target.assignmentId };
	}
	if ("subtaskId" in target) {
		const subtask = host.store.requireSubtask(target.subtaskId);
		if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
		if (subtask.assignmentId) await host.removeAgent?.(subtask.assignmentId);
		host.store.removeSubtask(subtask.id);
		return { deleted: true, subtaskId: subtask.id };
	}
	if (target.worktreeId === "root") throw new Error("The root worktree cannot be deleted");
	if (!host.removeWorktree) throw new Error("This session cannot remove worktrees");
	requireNoUnfinishedOwner(host, target.worktreeId);
	const subtasks = host.store
		.allTasks()
		.flatMap((task) => host.store.subtasksOf(task.id))
		.filter((subtask) => subtask.worktreeId === target.worktreeId);
	await host.checkWorktreeRemovable?.(target.worktreeId, stoppingAssignments(subtasks));
	for (const subtask of subtasks) {
		if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
	}
	await host.removeWorktree(target.worktreeId);
	for (const subtask of subtasks) host.store.removeSubtask(subtask.id);
	return { deleted: true, worktreeId: target.worktreeId };
}

/** A worktree an unfinished task still works in goes only with that task. */
function requireNoUnfinishedOwner(host: DeleteNodeHost, worktreeId: string): void {
	const owner = host.store.unfinishedTasks().find((task) => task.worktreeId === worktreeId);
	if (owner)
		throw new Error(
			`Worktree ${worktreeId} belongs to unfinished task ${owner.id}（${owner.title}）; finish or cancel the task first`,
		);
}
