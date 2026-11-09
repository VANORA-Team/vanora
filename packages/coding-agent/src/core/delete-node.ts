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

/** Delete the named node. A task must be complete first; its worktrees and sub agents go with it. */
export async function deleteNode(host: DeleteNodeHost, target: DeleteTarget): Promise<DeleteResult> {
	if ("taskId" in target) {
		const task = host.store.requireTask(target.taskId);
		if (task.phase !== "done" && !host.store.taskComplete(task.id))
			throw new Error(`Task ${task.id} is not complete; finish it before deleting it`);
		const worktrees = new Set<string>();
		for (const landing of host.store.listLandings()) {
			if (landing.taskId === task.id) worktrees.add(landing.worktreeId);
		}
		for (const subtask of host.store.subtasksOf(task.id)) {
			if (subtask.worktreeId) worktrees.add(subtask.worktreeId);
			await host.stopSubtask?.(subtask.id);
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
		if (["queued", "running", "interrupted"].includes(subtask.state)) await host.stopSubtask?.(subtask.id);
		host.store.removeSubtask(subtask.id);
		return { deleted: true, subtaskId: subtask.id };
	}
	if (!host.removeWorktree) throw new Error("This session cannot remove worktrees");
	await host.removeWorktree(target.worktreeId);
	return { deleted: true, worktreeId: target.worktreeId };
}
