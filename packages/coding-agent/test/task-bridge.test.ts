import { describe, expect, it } from "vitest";
import { type AssignmentGateway, TaskDispatcher } from "../src/core/task-bridge.ts";
import { TaskStore } from "../src/core/task-store.ts";

function setup() {
	const store = new TaskStore();
	const task = store.addTask({ requestId: store.addRequest("把按钮文案改成 Save").id, title: "保存按钮文案" });
	const created: { role: string; task: string; worktreeId?: string; plannerPath?: string }[] = [];
	const sent: string[] = [];
	const cancelled: string[] = [];
	let next = 0;
	const gateway: AssignmentGateway = {
		recreate: async (id) => {
			if (id === "broken") throw new Error("Worker assignments require a complete structured execution packet");
			next += 1;
			return { id: `a-re${next}`, agentId: `agent-re${next}` };
		},
		createAssignment: async (input) => {
			created.push({
				role: input.role,
				task: input.task,
				...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
				...(input.plannerPath ? { plannerPath: input.plannerPath } : {}),
			});
			return { id: "a1", agentId: "agent-1" };
		},
		sendAssignment: async (id) => {
			sent.push(id);
		},
		cancel: async (id) => {
			cancelled.push(id);
			return {};
		},
	};
	return { store, task, gateway, created, sent, cancelled, dispatcher: new TaskDispatcher(store, gateway) };
}

describe("TaskDispatcher", () => {
	it("creates a subtask and its assignment together", async () => {
		const { task, dispatcher, created } = setup();
		const { subtask, assignmentId } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(created).toEqual([{ role: "scout", task: "查引用点" }]);
		expect(assignmentId).toBe("a1");
		expect(subtask.state).toBe("running");
	});

	it("starts the assignment it creates", async () => {
		const { task, dispatcher, sent } = setup();
		await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(sent).toEqual(["a1"]);
	});

	it("marks a failed dispatch and preserves the original startup error", async () => {
		const { task, dispatcher, gateway, store } = setup();
		gateway.createAssignment = async () => {
			throw new Error("The child session could not be created");
		};

		await expect(dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" })).rejects.toThrow(
			"The child session could not be created",
		);
		expect(store.subtasksOf(task.id)).toMatchObject([{ state: "failed" }]);
	});

	it("maps the assignment back to its subtask", async () => {
		const { task, dispatcher } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(dispatcher.subtaskFor("a1")).toBe(subtask.id);
	});

	it("stops through the scheduler before marking the subtask cancelled", async () => {
		const { task, dispatcher, cancelled, store } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		const stopped = await dispatcher.stop(subtask.id);
		expect(cancelled).toEqual(["a1"]);
		expect(stopped.state).toBe("cancelled");
		expect(store.requireSubtask(subtask.id).state).toBe("cancelled");
	});

	it("marks the subtask from the scheduler status", async () => {
		const { task, dispatcher, store } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(dispatcher.finish({ id: "a1", status: "completed", agentId: "agent-1" })?.state).toBe("succeeded");
		expect(store.requireSubtask(subtask.id).state).toBe("succeeded");
	});

	it("ignores statuses that do not end an assignment", async () => {
		const { task, dispatcher, store } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(dispatcher.finish({ id: "a1", status: "reported" })).toBeUndefined();
		expect(store.requireSubtask(subtask.id).state).toBe("running");
	});

	it("ignores an assignment it did not create", async () => {
		const { dispatcher } = setup();
		expect(dispatcher.finish({ id: "elsewhere", status: "completed" })).toBeUndefined();
	});

	it("records the session that runs the subtask", async () => {
		const { task, dispatcher } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(dispatcher.assignmentFor(subtask.id)).toBe("a1");
	});

	it("resumes an interrupted subtask in its same assignment", async () => {
		const { task, dispatcher, store, sent } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		store.moveSubtask(subtask.id, "interrupted");
		const resumed = await dispatcher.resume(subtask.id, "从步骤 2 继续");
		expect(resumed.state).toBe("running");
		expect(store.requireSubtask(subtask.id).state).toBe("running");
		expect(sent).toEqual(["a1", "a1"]);
	});

	it("refuses a resume that is not interrupted or has no assignment", async () => {
		const { task, dispatcher, store } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		await expect(dispatcher.resume(subtask.id, "继续")).rejects.toThrow(/not interrupted/);
		store.moveSubtask(subtask.id, "interrupted");
		const orphan = store.addSubtask({ taskId: task.id, role: "scout" });
		store.moveSubtask(orphan.id, "running");
		store.moveSubtask(orphan.id, "interrupted");
		await expect(dispatcher.resume(orphan.id, "继续")).rejects.toThrow(/no scheduler assignment/);
	});

	it("puts every subtask in the task's one worktree", async () => {
		const { store, task, dispatcher, created } = setup();
		store.setTaskWorktree(task.id, "wt-9");
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		expect(subtask.worktreeId).toBe("wt-9");
		expect(created[0].worktreeId).toBe("wt-9");
	});

	it("refuses a worktree that differs from the task's own", async () => {
		const { store, task, dispatcher } = setup();
		store.setTaskWorktree(task.id, "wt-9");
		await expect(
			dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点", worktreeId: "wt-other" }),
		).rejects.toThrow("does not match");
	});

	it("carries the task's planner path to a worker without the lead repeating it", async () => {
		const { store, task, dispatcher, created } = setup();
		store.setExpectation(
			task.id,
			{
				outcome: "按钮显示 Save",
				done: [{ claim: "按钮显示 Save", check: "manual" }],
				assumptions: ["文案就是按钮文字"],
			},
			["src/button.ts"],
		);
		store.freezeExpectation(task.id);
		store.setTaskPlannerPath(task.id, ".vanora/plans/save.md");
		await dispatcher.dispatch({ taskId: task.id, role: "worker", task: "改文案", ref: "step-1" });
		expect(created[0]?.plannerPath).toBe(".vanora/plans/save.md");
	});

	it("refuses a worker before the user freezes the expectation", async () => {
		const { store, task, dispatcher, created } = setup();
		await expect(
			dispatcher.dispatch({ taskId: task.id, role: "worker", task: "改文案", ref: "step-1" }),
		).rejects.toThrow(/no confirmed expectation/);
		expect(created).toEqual([]);
		store.setTaskPlannerPath(task.id, ".vanora/plans/save.md");
		store.setExpectation(
			task.id,
			{
				outcome: "按钮显示 Save",
				done: [{ claim: "按钮显示 Save", check: "manual" }],
				assumptions: ["文案就是按钮文字"],
			},
			["src/button.ts"],
		);
		store.freezeExpectation(task.id);
		await dispatcher.dispatch({ taskId: task.id, role: "worker", task: "改文案", ref: "step-1" });
		expect(created[0]?.role).toBe("worker");
	});

	it("clears an existing task review before worker work starts", async () => {
		const { store, task, dispatcher } = setup();
		store.setExpectation(
			task.id,
			{
				outcome: "按钮显示 Save",
				done: [{ claim: "按钮显示 Save", check: "manual" }],
				assumptions: ["文案就是按钮文字"],
			},
			["src/button.ts"],
		);
		store.freezeExpectation(task.id);
		store.setTaskReview(task.id, {
			verdict: "passed",
			subtaskId: "reviewer",
			assignmentId: "review-assignment",
		});

		await dispatcher.dispatch({ taskId: task.id, role: "worker", task: "改文案" });

		expect(store.requireTask(task.id).review).toBeUndefined();
	});

	it("turns a ready task active when its first worker starts", async () => {
		const { store, task, dispatcher } = setup();
		store.setExpectation(
			task.id,
			{
				outcome: "按钮显示 Save",
				done: [{ claim: "按钮显示 Save", check: "manual" }],
				assumptions: ["文案就是按钮文字"],
			},
			["src/button.ts"],
		);
		store.freezeExpectation(task.id);
		expect(store.requireTask(task.id).phase).toBe("ready");
		await dispatcher.dispatch({ taskId: task.id, role: "worker", task: "改文案", ref: "step-1" });
		expect(store.requireTask(task.id).phase).toBe("active");
	});

	it("reruns a subtask with a new agent under the same subtask id", async () => {
		const { task, dispatcher, store, cancelled, sent } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		const rerun = await dispatcher.rerun(subtask.id, "子会话已死");
		expect(rerun.subtask.id).toBe(subtask.id);
		expect(rerun.assignmentId).toBe("a-re1");
		expect(rerun.subtask).toMatchObject({ agentId: "agent-re1", state: "running", attempt: subtask.attempt + 1 });
		expect(cancelled).toEqual(["a1"]);
		expect(sent.at(-1)).toBe("a-re1");
		// The retired assignment's late cancel event no longer touches the subtask.
		dispatcher.finish({ id: "a1", status: "cancelled" });
		expect(store.requireSubtask(subtask.id).state).toBe("running");
	});

	it("leaves the subtask on its old assignment when the new one cannot be created", async () => {
		const { task, dispatcher, store, cancelled } = setup();
		const { subtask } = await dispatcher.dispatch({ taskId: task.id, role: "scout", task: "查引用点" });
		store.rebindSubtask(subtask.id, "broken");
		await expect(dispatcher.rerun(subtask.id, "子会话已死")).rejects.toThrow(/packet/);
		expect(cancelled).toEqual([]);
		// Not retired: the old assignment's terminal event still settles the subtask.
		dispatcher.finish({ id: "broken", status: "failed" });
		expect(store.requireSubtask(subtask.id).state).toBe("failed");
	});
});
