/**
 * What the harness does once a worker subtask succeeds: record the changes that crossed its
 * bounds, then commit everything in the task's worktree on the task branch. Workers never commit
 * themselves; the git guard refuses it.
 */
import type { TaskStore } from "./task-store.ts";
import type { Subtask, Task } from "./task-tree.ts";
import type { WorktreeManager } from "./worktree-manager.ts";

const DOC_FILE = /(?:^|\/)docs?\/|\.(?:md|mdx|rst)$/i;

/** `{feat,docs}(task): <task title> — <subtask objective>` with a body naming the subtask and attempt. */
export function harnessCommitMessage(
	task: Task,
	subtask: Subtask,
	objective: string,
	files: readonly string[],
): string {
	const type = files.length > 0 && files.every((file) => DOC_FILE.test(file)) ? "docs" : "feat";
	const firstLine = (text: string) => text.split("\n")[0]!.trim();
	const subject = `${type}(task): ${firstLine(task.title)} — ${firstLine(objective)}`;
	const clipped = subject.length > 100 ? `${subject.slice(0, 99)}…` : subject;
	return `${clipped}\n\nsubtask ${subtask.id} attempt ${subtask.attempt}`;
}

/**
 * Settle one succeeded worker subtask in its task's worktree. Out-of-bounds changes are recorded on
 * the subtask (they never stop the commit), then every change is committed. A commit failure is
 * recorded on the subtask too. Returns what the lead has to hear, empty when all went through.
 */
export async function settleWorkerSubtask(input: {
	store: TaskStore;
	worktrees: Pick<WorktreeManager, "changedFiles" | "commitAll">;
	subtaskId: string;
	/** What the subtask was asked to do; it names the commit. */
	objective: string;
	now?: () => number;
}): Promise<string[]> {
	const now = input.now ?? Date.now;
	const { store } = input;
	const subtask = store.requireSubtask(input.subtaskId);
	const task = store.requireTask(subtask.taskId);
	const worktreeId = subtask.worktreeId ?? task.worktreeId;
	// The primary worktree is the user's checkout; the harness only commits on task branches.
	if (!worktreeId || worktreeId === "root") return [];
	const notes: string[] = [];
	let changed: string[];
	try {
		changed = await input.worktrees.changedFiles(worktreeId);
	} catch (error) {
		return [`无法读取子任务 ${subtask.id} 的改动，未提交：${error instanceof Error ? error.message : String(error)}`];
	}
	if (changed.length === 0) return notes;
	const violations = store.outOfBounds(task.id, changed, now());
	if (violations.length) {
		store.recordBoundViolations(subtask.id, violations);
		for (const violation of violations) {
			notes.push(
				violation.criterion === "lease"
					? `子任务 ${subtask.id} 改动了任务 ${violation.taskId} 租约内的文件：${violation.files.join(", ")}（越界，已记录，交付时披露）`
					: `子任务 ${subtask.id} 改动了用户明确禁止的文件：${violation.files.join(", ")}（原话「${violation.quote}」；越界，已记录，交付时披露）`,
			);
		}
	}
	try {
		const sha = await input.worktrees.commitAll(
			worktreeId,
			harnessCommitMessage(task, subtask, input.objective, changed),
		);
		if (sha) store.recordSubtaskCommit(subtask.id, { attempt: subtask.attempt, at: now(), sha });
	} catch (error) {
		const message = error instanceof Error ? error.message : String(error);
		store.recordSubtaskCommit(subtask.id, { attempt: subtask.attempt, at: now(), error: message });
		notes.push(`子任务 ${subtask.id} 的改动未能提交到任务分支：${message}。改动仍留在 worktree 里。`);
	}
	return notes;
}

/**
 * Commit whatever a stopped task left in its worktree on the task branch, so nothing the task's
 * agents did is lost when the task pauses or ends. Returns what the root has to hear, empty when
 * all went through.
 */
export async function commitTaskWork(input: {
	store: TaskStore;
	worktrees: Pick<WorktreeManager, "changedFiles" | "commitAll">;
	taskId: string;
	/** Why the work is committed now, e.g. the amendment that sent the task back to drafting. */
	reason: string;
}): Promise<string[]> {
	const task = input.store.requireTask(input.taskId);
	const worktreeId = task.worktreeId;
	if (!worktreeId || worktreeId === "root") return [];
	try {
		const changed = await input.worktrees.changedFiles(worktreeId);
		if (changed.length === 0) return [];
		const type = changed.every((file) => DOC_FILE.test(file)) ? "docs" : "feat";
		const subject = `${type}(task): ${task.title.split("\n")[0]!.trim()} — 停止前的进度`;
		await input.worktrees.commitAll(
			worktreeId,
			`${subject.length > 100 ? `${subject.slice(0, 99)}…` : subject}\n\n${input.reason}`,
		);
		return [];
	} catch (error) {
		return [
			`任务 ${task.id} 停止时留在 worktree 里的改动未能提交：${error instanceof Error ? error.message : String(error)}。改动仍留在 worktree，任务分支不包含它们。`,
		];
	}
}
