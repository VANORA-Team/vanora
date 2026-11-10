import { describe, expect, it } from "vitest";
import {
	admitsTask,
	type Expectation,
	expectationProblems,
	moveSubtask,
	moveTask,
	pendingOrder,
	queueOrder,
	type Subtask,
	type Task,
	unfinished,
} from "../src/core/task-tree.ts";

function task(overrides: Partial<Task> = {}): Task {
	return {
		id: "t1",
		requestId: "r1",
		title: "保存按钮文案",
		phase: "drafting",
		priority: 0,
		frozenAt: 0,
		lease: [],
		landings: [],
		createdAt: 1,
		...overrides,
	};
}

const expectation: Expectation = {
	outcome: "按钮文案改为 Save",
	done: [{ claim: "e2e 通过", check: "test", target: "test/footer.test.ts" }],
	assumptions: ["旧文案测试一并改"],
};

describe("task phases", () => {
	it("freezes the expectation when a task becomes ready", () => {
		const ready = moveTask(task({ phase: "awaiting_user" }), "ready", 42);
		expect(ready.frozenAt).toBe(42);
	});

	it("refuses a transition its phase does not allow", () => {
		expect(() => moveTask(task(), "done")).toThrow("cannot move from drafting to done");
	});

	it("does not reopen a finished task", () => {
		expect(() => moveTask(task({ phase: "done" }), "active")).toThrow("cannot move from done");
	});

	it("stamps the time a task settles into a terminal phase", () => {
		expect(moveTask(task({ phase: "integrating" }), "done", 42).settledAt).toBe(42);
		expect(moveTask(task({ phase: "ready" }), "abandoned", 5).settledAt).toBe(5);
	});

	it("leaves the settle time off while the task can still run", () => {
		expect(moveTask(task({ phase: "drafting" }), "awaiting_user", 42).settledAt).toBeUndefined();
	});
});

describe("subtask states", () => {
	const subtask: Subtask = { id: "s1", taskId: "t1", role: "worker", state: "queued", attempt: 0 };

	it("counts a new attempt when a subtask starts running", () => {
		expect(moveSubtask(subtask, "running").attempt).toBe(1);
	});

	it("refuses to restart a finished subtask", () => {
		expect(() => moveSubtask({ ...subtask, state: "succeeded" }, "running")).toThrow("cannot move from succeeded");
	});
});

describe("expectation rules", () => {
	it("accepts a complete expectation", () => {
		expect(expectationProblems(expectation)).toEqual([]);
	});

	it("requires an outcome, a done item, a known check and assumptions", () => {
		expect(
			expectationProblems({
				outcome: " ",
				done: [{ claim: "", check: "nonsense" as never }],
				assumptions: [],
			}),
		).toEqual([
			"outcome is empty",
			"done[0] has no claim",
			"done[0] has an unknown check: nonsense",
			"assumptions is empty; write the premises you filled in",
		]);
	});
});

describe("task limit and order", () => {
	it("admits a task while fewer than five are in flight, and drafting/awaiting_user do not take a slot", () => {
		const tasks = Array.from({ length: 4 }, (_, index) => task({ id: `t${index}`, phase: "ready" }));
		expect(admitsTask(tasks)).toEqual({ admitted: true });
		const withDrafting = [
			...tasks,
			task({ id: "d1", phase: "drafting" }),
			task({ id: "d2", phase: "awaiting_user" }),
		];
		expect(admitsTask(withDrafting)).toEqual({ admitted: true });
	});

	it("counts at most five in flight: queued and drafting tasks do not take slots, finished ones are ignored", () => {
		const full = Array.from({ length: 5 }, (_, index) => task({ id: `t${index}`, phase: "active" }));
		expect(admitsTask(full)).toEqual({ admitted: false, reason: "5 tasks are already in flight" });
		expect(admitsTask([...full, task({ id: "done", phase: "done" })])).toEqual(admitsTask(full));
		const queued = [...full, task({ id: "waiting", phase: "queued" })];
		expect(admitsTask(queued)).toEqual({ admitted: false, reason: "5 tasks are already in flight" });
		expect(unfinished(queued)).toHaveLength(6);
	});
	it("orders by priority, then by when the task queued", () => {
		const tasks = [
			task({ id: "low", priority: 0, queuedAt: 1 }),
			task({ id: "high", priority: 5, queuedAt: 9 }),
			task({ id: "early", priority: 0, queuedAt: 0 }),
		];
		expect(queueOrder(tasks).map((item) => item.id)).toEqual(["high", "early", "low"]);
	});

	it("falls back to creation time when a task never recorded queuedAt", () => {
		const tasks = [
			task({ id: "created-later", priority: 0, createdAt: 5 }),
			task({ id: "queued-later", priority: 0, queuedAt: 4 }),
			task({ id: "queued-earlier", priority: 0, queuedAt: 3 }),
			task({ id: "created-first", priority: 0, createdAt: 1 }),
		];
		expect(queueOrder(tasks).map((item) => item.id)).toEqual([
			"created-first",
			"queued-earlier",
			"queued-later",
			"created-later",
		]);
	});
});

describe("pending items", () => {
	it("shows unanswered items by blocking scope, then by age", () => {
		const items = [
			{ id: "a", category: "plan" as const, question: "q", options: [], blocking: "none" as const, createdAt: 1 },
			{
				id: "b",
				category: "acceptance" as const,
				question: "q",
				options: [],
				blocking: "task" as const,
				createdAt: 5,
			},
			{
				id: "c",
				category: "acceptance" as const,
				question: "q",
				options: [],
				blocking: "global" as const,
				createdAt: 9,
			},
			{
				id: "d",
				category: "acceptance" as const,
				question: "q",
				options: [],
				blocking: "global" as const,
				createdAt: 2,
				answer: "yes",
			},
		];
		expect(pendingOrder(items).map((item) => item.id)).toEqual(["c", "b", "a"]);
	});
});
