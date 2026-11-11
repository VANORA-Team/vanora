import { afterEach, describe, expect, it, vi } from "vitest";
import type { AgentSessionEvent } from "../src/core/agent-session.ts";
import { ProgressTracker } from "../src/core/progress.ts";
import type { HostedSessionInfo } from "../src/core/session-host.ts";
import { createSupervisor, type SupervisorOptions, type SupervisorScheduler } from "../src/core/supervisor.ts";
import type { Assignment } from "../src/core/task-scheduler.ts";
import { TaskStore } from "../src/core/task-store.ts";

const SCAN_MS = 1_000;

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

const toolEnd = {
	type: "tool_execution_end",
	toolCallId: "c",
	toolName: "bash",
	result: {},
	isError: false,
} as AgentSessionEvent;

function harness(listWorktrees?: SupervisorOptions["listWorktrees"]) {
	vi.useFakeTimers();
	const store = new TaskStore();
	const progress = new ProgressTracker();
	const sessions = new Map<string, Pick<HostedSessionInfo, "closed" | "execution">>();
	let assignments: Assignment[] = [];
	const clock = { now: 0 };
	const root: string[] = [];
	const changes = { count: 0 };
	const reruns: { subtaskId: string; reason: string }[] = [];
	const rerunFailure: { message?: string } = {};
	const scheduler: SupervisorScheduler = {
		list: () => assignments,
		progress,
		host: {
			inspect: (id) => {
				const session = sessions.get(id);
				if (!session) throw new Error(`Unknown child session: ${id}`);
				return { id, cwd: "/", stage: "working", ...session };
			},
		},
	};
	const supervisor = createSupervisor({
		store,
		scheduler: () => scheduler,
		notifyRoot: async (text) => {
			root.push(text);
		},
		onPendingChanged: () => {
			changes.count += 1;
		},
		rerunSubtask: async (subtaskId, reason) => {
			reruns.push({ subtaskId, reason });
			if (rerunFailure.message) throw new Error(rerunFailure.message);
		},
		...(listWorktrees ? { listWorktrees } : {}),
		now: () => clock.now,
		scanIntervalMs: SCAN_MS,
	});
	const request = store.addRequest("seeds a supervisor test");
	const task = store.addTask({ requestId: request.id, title: "parser" });
	return {
		store,
		progress,
		sessions,
		root,
		changes,
		rerunFailure,
		reruns,
		supervisor,
		task,
		clock,
		/** Advance the clock to the next scan and let it run. */
		tick: async () => {
			clock.now += SCAN_MS;
			await vi.advanceTimersByTimeAsync(SCAN_MS);
		},
		/** The scheduler saved this assignment as running and its host session is executing. */
		run: (next: Assignment, execution: HostedSessionInfo["execution"] = "running") => {
			if (next.agentId) sessions.set(next.agentId, { closed: false, execution });
			progress.start(next.id, next.attempt, clock.now);
			assignments = [...assignments.filter((item) => item.id !== next.id), next];
		},
		remove: (id: string) => {
			assignments = assignments.filter((item) => item.id !== id);
			progress.drop(id);
		},
		worker: (assignmentId: string) => {
			const subtask = store.addSubtask({ taskId: task.id, role: "worker" });
			store.setSubtaskAssignment(subtask.id, assignmentId);
			return store.moveSubtask(subtask.id, "running");
		},
		globalPendings: () => store.openPending().filter((item) => item.kind === "blocked" && item.blocking === "global"),
	};
}

afterEach(() => {
	vi.useRealTimers();
});

describe("tier 1: a dead child session with a running assignment", () => {
	it("reruns the subtask once per attempt and leaves a session still starting alone", async () => {
		const h = harness();
		const subtask = h.worker("a1");
		// No agent yet: the attempt is still creating its session.
		h.run(assignment({ id: "a1" }));
		await h.tick();
		expect(h.reruns).toEqual([]);

		h.run(assignment({ id: "a1", agentId: "agent-1" }), "idle");
		await h.tick();
		expect(h.reruns).toEqual([
			{ subtaskId: subtask.id, reason: expect.stringContaining("idle while the assignment is running") },
		]);

		// The rerun lands: a fresh agent runs the same subtask and makes progress.
		h.remove("a1");
		h.store.rebindSubtask(subtask.id, "a2", "agent-2");
		h.run(assignment({ id: "a2", agentId: "agent-2" }));
		h.clock.now += 100;
		h.progress.observe("a2", toolEnd, h.clock.now);
		await h.tick();
		expect(h.reruns).toHaveLength(1);

		// A later death after progress reruns again.
		h.sessions.delete("agent-2");
		await h.tick();
		expect(h.reruns).toHaveLength(2);
		expect(h.reruns[1]?.reason).toContain("gone");
		expect(h.globalPendings()).toEqual([]);
		h.supervisor.dispose();
	});

	it("goes to the human instead of rerunning when the rerun died before making progress", async () => {
		const h = harness();
		const subtask = h.worker("a1");
		h.run(assignment({ id: "a1", agentId: "agent-1" }), "failed");
		await h.tick();
		expect(h.reruns).toHaveLength(1);

		h.remove("a1");
		h.store.rebindSubtask(subtask.id, "a2", "agent-2");
		h.run(assignment({ id: "a2", agentId: "agent-2" }), "cancelled");
		await h.tick();
		expect(h.reruns).toHaveLength(1);
		expect(h.globalPendings()).toHaveLength(1);
		expect(h.globalPendings()[0]).toMatchObject({ taskId: h.task.id });
		expect(h.changes.count).toBe(1);
		expect(h.globalPendings()[0]?.blocksWhat).toEqual(["任务「parser」的进展"]);
		h.supervisor.dispose();
	});

	it("reports a dead lead to the root without rerunning it, then the human if nothing changes", async () => {
		const h = harness();
		h.store.setTaskLeadAssignment(h.task.id, "lead-1");
		h.run(assignment({ id: "lead-1", agentId: "lead-agent", request: { role: "lead", task: "run it" } }), "idle");
		await h.tick();
		expect(h.reruns).toEqual([]);
		expect(h.root).toHaveLength(1);
		expect(h.root[0]).toContain("lead assignment lead-1");
		await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.globalPendings()).toHaveLength(1);
		h.supervisor.dispose();
	});

	it("ignores assignments that are not running", async () => {
		const h = harness();
		h.worker("a1");
		h.run(assignment({ id: "a1", agentId: "agent-1", status: "interrupted" }), "interrupted");
		await h.tick();
		await h.tick();
		expect([h.reruns, h.root, h.globalPendings()]).toEqual([[], [], []]);
		h.supervisor.dispose();
	});

	it("tells the root when the rerun fails instead of swallowing it, then the human if nothing changes", async () => {
		const h = harness();
		const subtask = h.worker("a1");
		h.rerunFailure.message = "Worker assignments require a complete structured execution packet";
		h.run(assignment({ id: "a1", agentId: "agent-1" }), "failed");
		await h.tick();
		expect(h.reruns).toHaveLength(1);
		expect(h.root).toHaveLength(1);
		expect(h.root[0]).toContain(`subtask ${subtask.id}`);
		expect(h.root[0]).toContain("Rerunning it with a new agent failed: Worker assignments require");
		await h.tick();
		expect(h.reruns).toHaveLength(1);
		expect(h.globalPendings()).toHaveLength(1);
		h.supervisor.dispose();
	});
});

describe("tier 2 and 3: a live attempt without progress", () => {
	it("gives the root one fact per episode and the human the second unhandled sighting", async () => {
		const h = harness();
		const subtask = h.worker("a1");
		h.clock.now = 500;
		h.run(assignment({ id: "a1", agentId: "agent-1" }));
		await h.tick();
		expect(h.root).toEqual([]);

		// No progress across a whole scan: one fact to the root.
		await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.root[0]).toContain(`subtask ${subtask.id}`);
		expect(h.root[0]).toContain("last action: attempt started");
		expect(h.root[0]).toContain("not retrying the model");

		// Seen again with nothing handled: one pending item for the human, and nothing else that notifies.
		await h.tick();
		await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.globalPendings()).toHaveLength(1);
		const raised = h.globalPendings()[0]!;
		expect(h.changes.count).toBe(1);

		// Progress ends the episode and withdraws its item; a new silence is a new episode.
		h.progress.observe("a1", toolEnd, h.clock.now + 100);
		await h.tick();
		expect(h.globalPendings()).toEqual([]);
		expect(h.store.answeredPending().find((item) => item.id === raised.id)?.answer).toBe("resolved");
		expect(h.changes.count).toBe(2);
		expect(h.root).toHaveLength(1);
		await h.tick();
		expect(h.root).toHaveLength(2);
		expect(h.globalPendings()).toEqual([]);
		h.supervisor.dispose();
	});

	it("reports one long tool call to the root as a fact and never takes it to the human", async () => {
		const h = harness();
		h.worker("a1");
		h.clock.now = 500;
		h.run(assignment({ id: "a1", agentId: "agent-1" }));
		h.progress.observe(
			"a1",
			{ type: "tool_execution_start", toolCallId: "c", toolName: "validation", args: {} } as AgentSessionEvent,
			600,
		);
		await h.tick();
		await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.root[0]).toContain("inside one tool call");
		expect(h.root[0]).toContain("tool validation running for");
		for (let scan = 0; scan < 5; scan += 1) await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.globalPendings()).toEqual([]);
		expect(h.changes.count).toBe(0);
		h.supervisor.dispose();
	});

	it("treats a note from above as handling", async () => {
		const h = harness();
		h.worker("a1");
		h.clock.now = 500;
		h.run(assignment({ id: "a1", agentId: "agent-1" }));
		await h.tick();
		await h.tick();
		expect(h.root).toHaveLength(1);
		h.run(
			assignment({
				id: "a1",
				agentId: "agent-1",
				inbox: [
					{
						messageId: "note-1",
						seq: 1,
						mode: "steer",
						kind: "feedback",
						text: "check the test",
						deliveredAt: "now",
						deliveredTurn: 0,
					},
				],
			}),
		);
		await h.tick();
		expect(h.globalPendings()).toEqual([]);
		expect(h.root).toHaveLength(2);
		h.supervisor.dispose();
	});

	it("reports a model retry run with its attempt and error", async () => {
		const h = harness();
		h.worker("a1");
		h.clock.now = 500;
		h.run(assignment({ id: "a1", agentId: "agent-1" }));
		h.progress.observe(
			"a1",
			{ type: "auto_retry_start", attempt: 2, maxAttempts: 5, delayMs: 10, errorMessage: "overloaded" },
			600,
		);
		await h.tick();
		expect(h.root).toHaveLength(1);
		expect(h.root[0]).toContain("stuck in model retries");
		expect(h.root[0]).toContain("attempt 2: overloaded");
		h.supervisor.dispose();
	});
});

describe("facts", () => {
	it("covers dead and retrying attempts, waiting landings, pending backlog and leaked worktrees", async () => {
		const h = harness(async () => [
			{ id: "root", name: "main", path: "/repo" },
			{ id: "wt-owned", name: "parser", path: "/wt/owned" },
			{ id: "wt-leak", name: "old-feature", path: "/wt/leak" },
		]);
		h.store.setTaskWorktree(h.task.id, "wt-owned");
		const dead = h.worker("a1");
		h.run(assignment({ id: "a1", agentId: "agent-1" }), "idle");
		const retrying = h.worker("a2");
		h.run(assignment({ id: "a2", agentId: "agent-2" }));
		h.progress.observe(
			"a2",
			{ type: "auto_retry_start", attempt: 1, maxAttempts: 3, delayMs: 10, errorMessage: "rate limited" },
			0,
		);
		const landing = h.store.addLanding({ taskId: h.task.id, worktreeId: "wt-owned" });
		h.store.updateLanding(landing.id, { state: "requested", requestedAt: 0 });
		h.store.addPending(
			{ category: "plan", kind: "question", question: "which parser?", options: [], blocking: "none" },
			0,
		);
		await vi.advanceTimersByTimeAsync(0);
		h.clock.now = 120_000;

		const facts = h.supervisor.facts();
		expect(facts.map((fact) => [fact.kind, fact.subject, fact.source])).toEqual([
			["dead", dead.id, "host"],
			["retry", retrying.id, "progress"],
			["integration", landing.id, "merge-queue"],
			["pending", "pending", "task-store"],
			["leak", "old-feature", "worktree-manager"],
		]);
		expect(facts.every((fact) => fact.collectedAt === 120_000)).toBe(true);
		expect(facts.find((fact) => fact.kind === "pending")?.detail).toBe(
			"1 decision waiting on the user, oldest for 2m",
		);
		h.supervisor.dispose();
	});
});
