/** Deleting a task, one of its worktrees, or one of its sub agents; the parent takes its children. */
import type { TaskStore } from "./task-store.ts";

export interface DeleteNodeHost {
	store: TaskStore;
	lookupTask?: (taskId: string) => { store: TaskStore; taskId: string } | undefined;
	lookupSubtask?: (subtaskId: string) => { store: TaskStore; subtaskId: string } | undefined;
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
		const scope = host.lookupTask?.(target.taskId) ?? { store: host.store, taskId: target.taskId };
		const task = scope.store.requireTask(scope.taskId);
		if (task.phase !== "done" && !scope.store.taskComplete(task.id))
			throw new Error(`Task ${task.id} is not complete; finish it before deleting it`);
		const worktrees = new Set<string>();
		for (const pullRequest of scope.store.listPullRequests()) {
			if (pullRequest.taskId === task.id) worktrees.add(pullRequest.worktreeId);
		}
		for (const subtask of scope.store.subtasksOf(task.id)) {
			if (subtask.worktreeId) worktrees.add(subtask.worktreeId);
			await host.stopSubtask?.(subtask.id);
		}
		for (const worktreeId of worktrees) {
			if (worktreeId === "root") continue;
			await host.removeWorktree?.(worktreeId);
		}
		await host.cancelTask?.(task.requestId);
		scope.store.removeTask(task.id);
		return { deleted: true, taskId: task.id };
	}
	if ("subtaskId" in target) {
		const scope = host.lookupSubtask?.(target.subtaskId) ?? { store: host.store, subtaskId: target.subtaskId };
		const subtask = scope.store.requireSubtask(scope.subtaskId);
		if (subtask.state === "running" || subtask.state === "queued") await host.stopSubtask?.(subtask.id);
		scope.store.removeSubtask(subtask.id);
		return { deleted: true, subtaskId: subtask.id };
	}
	if (!host.removeWorktree) throw new Error("This session cannot remove worktrees");
	await host.removeWorktree(target.worktreeId);
	return { deleted: true, worktreeId: target.worktreeId };
}
