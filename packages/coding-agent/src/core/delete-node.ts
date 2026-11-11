/** Deleting a task, one of its worktrees, or one of its sub agents; the parent takes its children. */
import type { TaskStore } from "./task-store.ts";

export interface DeleteNodeHost {
	store: TaskStore;
	stopSubtask?: (subtaskId: string) => Promise<void>;
	removeWorktree?: (worktreeId: string) => Promise<void>;
	cancelTask?: (requestId: string) => Promise<void>;
}

export type DeleteTarget = { taskId: string } | { subtaskId: string } | { worktreeId: string };

export interface DeleteResult {
	deleted: true;
	taskId?: string;
	subtaskId?: string;
	worktreeId?: string;
}

const LIVE_SUBTASK: Record<string, true> = { queued: true, running: true, interrupted: true };

/**
 * Delete the named node. A task must have finished first (done or abandoned); its worktree and sub
 * agents go with it. A worktree takes the sub agents that work in it; the root worktree stays.
 */
export async function deleteNode(host: DeleteNodeHost, target: DeleteTarget): Promise<DeleteResult> {
	if ("taskId" in target) {
		const task = host.store.requireTask(target.taskId);
		if (task.phase !== "done" && task.phase !== "abandoned")
			throw new Error(`Task ${task.id} is ${task.phase}; only a done or abandoned task can be deleted`);
		const worktrees = new Set<string>();
		if (task.worktreeId) worktrees.add(task.worktreeId);
		for (const landing of host.store.listLandings()) {
			if (landing.taskId === task.id) worktrees.add(landing.worktreeId);
		}
		for (const subtask of host.store.subtasksOf(task.id)) {
			if (subtask.worktreeId) worktrees.add(subtask.worktreeId);
			if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
		}
		for (const worktreeId of worktrees) {
			if (worktreeId === "root") continue;
			await host.removeWorktree?.(worktreeId);
		}
		await host.cancelTask?.(task.leadAssignmentId ?? task.requestId);
		host.store.removeTask(task.id);
		return { deleted: true, taskId: task.id };
	}
	if ("subtaskId" in target) {
		const subtask = host.store.requireSubtask(target.subtaskId);
		if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
		host.store.removeSubtask(subtask.id);
		return { deleted: true, subtaskId: subtask.id };
	}
	if (target.worktreeId === "root") throw new Error("The root worktree cannot be deleted");
	if (!host.removeWorktree) throw new Error("This session cannot remove worktrees");
	const subtasks = host.store
		.allTasks()
		.flatMap((task) => host.store.subtasksOf(task.id))
		.filter((subtask) => subtask.worktreeId === target.worktreeId);
	for (const subtask of subtasks) {
		if (LIVE_SUBTASK[subtask.state]) await host.stopSubtask?.(subtask.id);
	}
	await host.removeWorktree(target.worktreeId);
	for (const subtask of subtasks) host.store.removeSubtask(subtask.id);
	return { deleted: true, worktreeId: target.worktreeId };
}
