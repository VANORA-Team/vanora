/** In-memory holder of requests, tasks, subtasks and pending items, with the rules applied. */

import type { Plan } from "./plan.ts";
import {
	admitsTask,
	type Expectation,
	expectationProblems,
	moveSubtask,
	moveTask,
	type PendingItem,
	type PullRequest,
	pendingOrder,
	type Request,
	type Subtask,
	type SubtaskState,
	type Task,
	type TaskPhase,
} from "./task-tree.ts";

/** Whether two write leases claim the same file; one writer per file at a time. */
export function leasesConflict(a: readonly string[], b: readonly string[]): boolean {
	return a.some((file) => b.includes(file));
}

export class TaskStore {
	private readonly requests = new Map<string, Request>();
	private readonly tasks = new Map<string, Task>();
	private readonly subtasks = new Map<string, Subtask>();
	private readonly pending = new Map<string, PendingItem>();
	private readonly plans = new Map<string, Plan>();
	private readonly pullRequests = new Map<string, PullRequest>();
	private sequence = 0;

	private nextId(prefix: string): string {
		this.sequence += 1;
		return `${prefix}-${this.sequence}`;
	}

	addRequest(text: string, now = Date.now()): Request {
		const request: Request = { id: this.nextId("r"), text, createdAt: now, status: "open" };
		this.requests.set(request.id, request);
		return request;
	}

	/** Create a task for a confirmed split; refuses when five tasks are already unfinished. */
	addTask(input: { requestId: string; title: string; priority?: number }, now = Date.now()): Task {
		const admission = admitsTask([...this.tasks.values()]);
		if (!admission.admitted) throw new Error(admission.reason);
		const task: Task = {
			id: this.nextId("t"),
			requestId: input.requestId,
			title: input.title,
			phase: "drafting",
			priority: input.priority ?? 0,
			frozenAt: 0,
			lease: [],
			pullRequests: [],
			doneResults: [],
			createdAt: now,
		};
		this.tasks.set(task.id, task);
		return task;
	}

	allTasks(): Task[] {
		return [...this.tasks.values()];
	}

	setSubtaskAgent(id: string, agentId: string): Subtask {
		const current = this.requireSubtask(id);
		const updated = { ...current, agentId };
		this.subtasks.set(id, updated);
		return updated;
	}

	subtaskByAgent(agentId: string): Subtask | undefined {
		return [...this.subtasks.values()].find((subtask) => subtask.agentId === agentId);
	}

	subtasksOf(taskId: string): Subtask[] {
		return [...this.subtasks.values()].filter((subtask) => subtask.taskId === taskId);
	}

	/** One worktree per task: later dispatches default to it. */
	setTaskWorktree(taskId: string, worktreeId: string): Task {
		const task = this.requireTask(taskId);
		const updated = { ...task, worktreeId };
		this.tasks.set(taskId, updated);
		return updated;
	}

	/** Record one verified expectation item; a later result replaces the earlier one. */
	recordDoneResult(taskId: string, index: number, passed: boolean, detail?: string, now = Date.now()): Task {
		const task = this.requireTask(taskId);
		const count = task.expectation?.done.length ?? 0;
		if (index < 0 || index >= count) throw new Error(`Done item ${index} is outside the expectation`);
		const results = (task.doneResults ?? []).filter((item) => item.index !== index);
		const updated = { ...task, doneResults: [...results, { index, passed, at: now, ...(detail ? { detail } : {}) }] };
		this.tasks.set(taskId, updated);
		return updated;
	}

	/** Complete means every expectation item passed and every pull request landed. */
	taskComplete(taskId: string): boolean {
		const task = this.requireTask(taskId);
		const total = task.expectation?.done.length ?? 0;
		if (total === 0) return false;
		const passed = new Set((task.doneResults ?? []).filter((item) => item.passed).map((item) => item.index));
		if (passed.size < total) return false;
		return task.pullRequests.every((id) => this.pullRequests.get(id)?.state === "merged");
	}

	completeIfReady(taskId: string, now = Date.now()): Task | undefined {
		if (["done", "abandoned"].includes(this.requireTask(taskId).phase)) return undefined;
		if (!this.taskComplete(taskId)) return undefined;
		// Walk the state machine so completion never skips a phase the transitions forbid.
		if (["drafting", "awaiting_user"].includes(this.requireTask(taskId).phase)) this.moveTask(taskId, "ready", now);
		if (this.requireTask(taskId).phase === "ready") this.moveTask(taskId, "active", now);
		if (this.requireTask(taskId).phase === "active") this.moveTask(taskId, "integrating", now);
		if (this.requireTask(taskId).phase === "integrating") this.moveTask(taskId, "done", now);
		return this.requireTask(taskId).phase === "done" ? this.requireTask(taskId) : undefined;
	}

	/** Delete a task with its subtasks, pull requests and pending decisions. */
	removeTask(taskId: string): void {
		this.requireTask(taskId);
		for (const subtask of this.subtasksOf(taskId)) this.subtasks.delete(subtask.id);
		for (const pullRequest of [...this.pullRequests.values()]) {
			if (pullRequest.taskId === taskId) this.pullRequests.delete(pullRequest.id);
		}
		for (const item of [...this.pending.values()]) {
			if (item.taskId === taskId) this.pending.delete(item.id);
		}
		this.tasks.delete(taskId);
	}

	removeSubtask(subtaskId: string): void {
		this.requireSubtask(subtaskId);
		this.subtasks.delete(subtaskId);
	}

	addPullRequest(input: { taskId: string; worktreeId: string }): PullRequest {
		this.requireTask(input.taskId);
		const pullRequest: PullRequest = {
			id: this.nextId("pr"),
			taskId: input.taskId,
			worktreeId: input.worktreeId,
			state: "checked",
			checkedAt: 0,
		};
		this.pullRequests.set(pullRequest.id, pullRequest);
		this.tasks.get(input.taskId)!.pullRequests.push(pullRequest.id);
		return pullRequest;
	}

	requirePullRequest(id: string): PullRequest {
		const pullRequest = this.pullRequests.get(id);
		if (!pullRequest) throw new Error(`Unknown pull request: ${id}`);
		return pullRequest;
	}

	listPullRequests(): PullRequest[] {
		return [...this.pullRequests.values()];
	}

	updatePullRequest(id: string, patch: Partial<Omit<PullRequest, "id" | "taskId">>): PullRequest {
		const updated = { ...this.requirePullRequest(id), ...patch };
		this.pullRequests.set(id, updated);
		return updated;
	}

	moveTask(id: string, to: TaskPhase, now = Date.now()): Task {
		const moved = moveTask(this.requireTask(id), to, now);
		this.tasks.set(id, moved);
		return moved;
	}

	/** Attach a confirmed expectation and freeze it; problems refuse the change. */
	/**
	 * Write an expectation round. Drafts stay writable so a second round can add what the code
	 * evidence changed; only `confirm` freezes them.
	 */
	setExpectation(id: string, expectation: Expectation, lease: string[], now = Date.now(), confirm = false): Task {
		const problems = expectationProblems(expectation);
		if (problems.length) throw new Error(`Invalid expectation: ${problems.join("; ")}`);
		const task = this.requireTask(id);
		const conflicting = [...this.tasks.values()].find(
			(other) =>
				other.id !== id &&
				other.phase !== "done" &&
				other.phase !== "abandoned" &&
				leasesConflict(lease, other.lease),
		);
		if (conflicting) throw new Error(`Lease conflicts with task ${conflicting.id}`);
		if (task.frozenAt > 0) throw new Error(`The expectation of task ${id} is confirmed and frozen`);
		const updated: Task = { ...task, expectation, lease };
		if (confirm && (updated.phase === "drafting" || updated.phase === "awaiting_user")) {
			const ready = moveTask(updated, "ready", now);
			this.tasks.set(id, ready);
			return ready;
		}
		this.tasks.set(id, updated);
		return this.tasks.get(id)!;
	}

	addSubtask(input: { taskId: string; role: Subtask["role"]; ref?: string; worktreeId?: string }): Subtask {
		this.requireTask(input.taskId);
		const subtask: Subtask = {
			id: this.nextId("s"),
			taskId: input.taskId,
			role: input.role,
			state: "queued",
			attempt: 0,
			...(input.ref ? { ref: input.ref } : {}),
			...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
		};
		this.subtasks.set(subtask.id, subtask);
		return subtask;
	}

	moveSubtask(id: string, to: SubtaskState): Subtask {
		const current = this.subtasks.get(id);
		if (!current) throw new Error(`Unknown subtask: ${id}`);
		const moved = moveSubtask(current, to);
		this.subtasks.set(id, moved);
		return moved;
	}

	addPending(input: Omit<PendingItem, "id" | "createdAt">, now = Date.now()): PendingItem {
		const item: PendingItem = { ...input, id: this.nextId("p"), createdAt: now };
		this.pending.set(item.id, item);
		return item;
	}

	answerPending(id: string, answer: string): PendingItem {
		const item = this.pending.get(id);
		if (!item) throw new Error(`Unknown pending item: ${id}`);
		const answered = { ...item, answer };
		this.pending.set(id, answered);
		return answered;
	}

	openPending(): PendingItem[] {
		return pendingOrder([...this.pending.values()]);
	}

	unfinishedTasks(): Task[] {
		return [...this.tasks.values()].filter((task) => task.phase !== "done" && task.phase !== "abandoned");
	}

	/** Attach the plan a planner produced for this task. */
	setPlan(taskId: string, plan: Plan): Plan {
		this.requireTask(taskId);
		this.plans.set(taskId, plan);
		return plan;
	}

	planFor(taskId: string): Plan | undefined {
		return this.plans.get(taskId);
	}

	requireSubtask(id: string): Subtask {
		const subtask = this.subtasks.get(id);
		if (!subtask) throw new Error(`Unknown subtask: ${id}`);
		return subtask;
	}

	requireTask(id: string): Task {
		const task = this.tasks.get(id);
		if (!task) throw new Error(`Unknown task: ${id}`);
		return task;
	}
}
