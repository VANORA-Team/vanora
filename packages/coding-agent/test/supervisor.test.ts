import { describe, expect, it, vi } from "vitest";
import { ProgressTracker } from "../src/core/progress.ts";
import { createSupervisor, type SupervisorScheduler } from "../src/core/supervisor.ts";
import type { Assignment, TaskSchedulerEvent } from "../src/core/task-scheduler.ts";
import { TaskStore } from "../src/core/task-store.ts";

function assignment(partial: Partial<Assignment> & { id: string }): Assignment {
	return {
		ownerId: "root-session",
		request: { role: "worker", task: "do the work" },
		status: "running",
		attempt: 1,
		message: "do the work",
		...partial,
	};
}

interface Harness {
	/** Delivers a scheduler event the way the real scheduler does, including its progress bookkeeping. */
	dispatch: (event: TaskSchedulerEvent) => void;
	/** Runs one scan tick under fake timers. */
	scan: () => void;
	/** Moves the injectable clock forward. */
	advance: (ms: number) => void;
	list: (assignments: Assignment[]) => void;
	seed: (input: { taskId: string; leadAssignmentId: string; agentId: string; assignmentId: string }) => {
		taskId: string;
		subtaskId: string;
	};
	sent: Array<{ assignmentId: string; message?: string; mode: "steer" | "queue" }>;
	rootSteered: string[];
	globalPendings: () => string[];
	dispose: () => void;
}

function harness(seedStallMs?: number): Harness {
	const store = new TaskStore();
	const progress = new ProgressTracker();
	const listeners = new Set<(event: TaskSchedulerEvent) => void>();
	let assignments: Assignment[] = [];
	const stall: number = seedStallMs ?? 600_000;
	const clock = { now: 0 };
	const sent: Harness["sent"] = [];
	const rootSteered: string[] = [];
	const scheduler: SupervisorScheduler = {
		subscribe(listener) {
			listeners.add(listener);
			return () => {
				listeners.delete(listener);
			};
		},
		list: () => assignments,
		progress,
		sendAssignment: async (id, message, _signal, mode = "steer") => {
			sent.push({ assignmentId: id, ...(message ? { message } : {}), mode });
			return assignment({ id });
		},
	};
	const supervisor = createSupervisor({
		store,
		scheduler: () => scheduler,
		steerRoot: async (text) => {
			rootSteered.push(text);
		},
		stallMs: () => stall,
		now: () => clock.now,
	});
	return {
		dispatch: (event) => {
			// Mirror the scheduler's save(): every persisted state also records progress facts.
			if (event.type === "task") {
				progress.setAttempt(event.task.id, event.task.attempt);
				progress.setAlive(event.task.id, !["cancelled", "interrupted"].includes(event.task.status));
				progress.record(event.task.id, clock.now);
			}
			for (const listener of listeners) listener(event);
		},
		scan: () => vi.advanceTimersByTime(60_000),
		advance: (ms) => {
			clock.now += ms;
		},
		list: (next) => {
			assignments = next;
		},
		seed: ({ taskId, leadAssignmentId, agentId, assignmentId }) => {
			const request = store.addRequest("seeds a supervisor test");
			const task = store.addTask({ requestId: request.id, title: `task ${taskId}` });
			store.setTaskLeadAssignment(task.id, leadAssignmentId);
			const subtask = store.addSubtask({ taskId: task.id, role: "worker" });
			store.setSubtaskAssignment(subtask.id, assignmentId);
			store.setSubtaskAgent(subtask.id, agentId);
			return { taskId: task.id, subtaskId: subtask.id };
		},
		sent,
		rootSteered,
		globalPendings: () =>
			store
				.openPending()
				.filter((item) => item.kind === "blocked" && item.blocking === "global")
				.map((item) => item.question),
		dispose: () => supervisor.dispose(),
	};
}

describe("tier 1: a failed assignment reports its task's lead", () => {
	it("steers the lead once per (subtask, attempt)", async () => {
		const h = harness();
		h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
		h.list([assignment({ id: "lead-1", agentId: "child-lead" })]);
		const child = assignment({ id: "a1", agentId: "child-a", status: "failed", attempt: 1 });
		h.dispatch({ type: "task", task: child });
		await Promise.resolve();
		expect(h.sent).toHaveLength(1);
		expect(h.sent[0]).toMatchObject({ assignmentId: "lead-1", mode: "steer" });
		expect(h.sent[0]?.message).toContain("attempt 1");

		// A second save of the same attempt stays silent.
		h.dispatch({ type: "task", task: { ...child } });
		expect(h.sent).toHaveLength(1);

		// A retry re-arms the notice.
		h.dispatch({ type: "task", task: { ...child, attempt: 2 } });
		await Promise.resolve();
		expect(h.sent).toHaveLength(2);
		h.dispose();
	});

	it("never fires for resumable statuses, lead roles, or assignments without a lead", () => {
		const h = harness();
		h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
		h.list([assignment({ id: "lead-1", agentId: "child-lead" })]);
		// interrupted and stalled are resumable by design; a lead failure ends at the root.
		h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a", status: "interrupted" }) });
		h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a", status: "stalled" }) });
		h.dispatch({
			type: "task",
			task: assignment({
				id: "lead-1",
				request: { role: "lead", task: "run the task" },
				agentId: "child-lead",
				status: "failed",
			}),
		});
		// A standalone scout has no subtask to report through.
		h.dispatch({ type: "task", task: assignment({ id: "scout-1", agentId: "child-a", status: "failed" }) });
		expect(h.sent).toEqual([]);
		h.dispose();
	});

	it("skips a lead that is gone or already dead", async () => {
		const h = harness();
		h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
		h.list([assignment({ id: "lead-1", agentId: "child-lead", status: "completed" })]);
		h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a", status: "failed" }) });
		await Promise.resolve();
		expect(h.sent).toEqual([]);

		h.list([]);
		h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a", status: "failed", attempt: 2 }) });
		await Promise.resolve();
		expect(h.sent).toEqual([]);
		h.dispose();
	});
});

describe("tier 2: a running subtask silent past the threshold pings the root", () => {
	it("steers the root once per silence episode and resets on new activity", () => {
		vi.useFakeTimers();
		try {
			const h = harness();
			h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
			const silent = assignment({ id: "a1", agentId: "child-a" });
			h.list([silent]);
			h.dispatch({ type: "task", task: silent });
			h.scan();
			expect(h.rootSteered).toEqual([]);

			h.advance(11 * 60_000);
			h.scan();
			expect(h.rootSteered).toHaveLength(1);
			expect(h.rootSteered[0]).toContain("11 minutes");

			// The same episode does not re-ping.
			h.advance(60_000);
			h.scan();
			expect(h.rootSteered).toHaveLength(1);

			// A new save re-arms the episode.
			h.dispatch({ type: "task", task: silent });
			h.scan();
			expect(h.rootSteered).toHaveLength(1);
			h.advance(12 * 60_000);
			h.scan();
			expect(h.rootSteered).toHaveLength(2);
			h.dispose();
		} finally {
			vi.useRealTimers();
		}
	});

	it("leaves short silences and non-running assignments alone", () => {
		vi.useFakeTimers();
		try {
			const h = harness();
			h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
			h.list([assignment({ id: "a1", agentId: "child-a" })]);
			h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a" }) });
			h.advance(9 * 60_000);
			h.scan();
			expect(h.rootSteered).toEqual([]);

			// Only running non-lead assignments count.
			h.dispatch({ type: "task", task: { ...assignment({ id: "a1" }), status: "queued" } });
			h.advance(10 * 60_000);
			h.scan();
			expect(h.rootSteered).toEqual([]);
			h.dispose();
		} finally {
			vi.useRealTimers();
		}
	});
});

describe("tier 3: two unanswered reports raise a deduplicated global pending", () => {
	it("pends on the second unanswered report and stays deduplicated", () => {
		const h = harness();
		const { subtaskId } = h.seed({
			taskId: "t1",
			leadAssignmentId: "lead-1",
			agentId: "child-a",
			assignmentId: "a1",
		});
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m1" });
		expect(h.globalPendings()).toEqual([]);

		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m2" });
		expect(h.globalPendings()).toHaveLength(1);
		expect(h.globalPendings()[0]).toContain(`子任务 ${subtaskId}`);

		// Further unanswered reports after the reset do not duplicate the pending.
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m3" });
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m4" });
		expect(h.globalPendings()).toHaveLength(1);
		h.dispose();
	});

	it("resets when the lead replies or the assignment shows handling", () => {
		const h = harness();
		const { subtaskId } = h.seed({
			taskId: "t1",
			leadAssignmentId: "lead-1",
			agentId: "child-a",
			assignmentId: "a1",
		});
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m1" });
		// A reply straight to the child answers the report.
		h.dispatch({ type: "message", from: "child-lead", to: "child-a", id: "m2" });
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m3" });
		expect(h.globalPendings()).toEqual([]);

		// So does any scheduler save for the child's assignment: the save answers the
		// report carried since m3, and the next report alone never pends.
		h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a" }) });
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m4" });
		expect(h.globalPendings().filter((question) => question.includes(subtaskId))).toEqual([]);
		h.dispose();
	});

	it("keeps sibling subtasks apart", () => {
		const h = harness();
		const { subtaskId: first } = h.seed({
			taskId: "t1",
			leadAssignmentId: "lead-1",
			agentId: "child-a",
			assignmentId: "a1",
		});
		h.seed({ taskId: "t2", leadAssignmentId: "lead-2", agentId: "child-b", assignmentId: "a2" });
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m1" });
		h.dispatch({ type: "message", from: "child-a", to: "child-lead", id: "m2" });
		expect(h.globalPendings()).toHaveLength(1);
		expect(h.globalPendings()[0]).toContain(first);
		h.dispose();
	});
});

describe("tier 2 ping cadence", () => {
	it("does not fire before the interval advances", () => {
		vi.useFakeTimers();
		try {
			const h = harness();
			h.seed({ taskId: "t1", leadAssignmentId: "lead-1", agentId: "child-a", assignmentId: "a1" });
			h.list([assignment({ id: "a1", agentId: "child-a" })]);
			h.dispatch({ type: "task", task: assignment({ id: "a1", agentId: "child-a" }) });
			h.advance(30 * 60_000);
			expect(h.rootSteered).toEqual([]);
			h.scan();
			expect(h.rootSteered).toHaveLength(1);
		} finally {
			vi.useRealTimers();
		}
	});
});
