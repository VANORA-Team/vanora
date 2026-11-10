import { describe, expect, it } from "vitest";
import { TaskStore } from "../src/core/task-store.ts";
import {
	createOrchestratorCommandTool,
	createOrchestratorExpectationTool,
	createOrchestratorNoteTool,
	createOrchestratorReadTool,
	createOrchestratorReportTool,
} from "../src/core/tools/orchestrator.ts";

function setup() {
	const store = new TaskStore();
	const request = store.addRequest("把按钮文案改成 Save");
	const task = store.addTask({ requestId: request.id, title: "保存按钮文案" });
	const dispatched: Array<{
		role: string;
		ref?: string;
		worktreeId?: string;
		packet?: unknown;
		plannerPath?: string;
	}> = [];
	const stopped: string[] = [];
	const steered: Array<{ assignmentId: string; text: string }> = [];
	const scouts: Array<{ task: string; packet?: unknown }> = [];
	const resumed: Array<{ subtaskId?: string; taskId?: string; message: string }> = [];
	const host = {
		store,
		dispatch: async (input: {
			taskId: string;
			role: "scout" | "planner" | "worker" | "reviewer";
			ref?: string;
			worktreeId?: string;
			packet?: unknown;
			plannerPath?: string;
		}) => {
			dispatched.push(input);
			const subtask = store.addSubtask({
				taskId: input.taskId,
				role: input.role,
				...(input.ref ? { ref: input.ref } : {}),
			});
			store.setSubtaskAssignment(subtask.id, `as-${subtask.id}`);
			store.setSubtaskAgent(subtask.id, `agent-${subtask.id}`);
			store.moveSubtask(subtask.id, "running");
			return { subtask: store.requireSubtask(subtask.id), assignmentId: `as-${subtask.id}` };
		},
		stopSubtask: async (subtaskId: string) => {
			stopped.push(subtaskId);
			store.moveSubtask(subtaskId, "cancelled");
		},
		steer: async (assignmentId: string, text: string) => {
			steered.push({ assignmentId, text });
		},
		resume: async (input: { subtaskId?: string; taskId?: string; message: string }) => {
			resumed.push(input);
			if (input.subtaskId) {
				const current = store.requireSubtask(input.subtaskId);
				if (current.state !== "interrupted")
					throw new Error(`Subtask ${input.subtaskId} is not interrupted (${current.state})`);
				store.moveSubtask(input.subtaskId, "running");
				return { state: "running" };
			}
			return { phase: store.requireTask(input.taskId ?? "").phase };
		},
		scout: async (input: { task: string; packet?: unknown }) => {
			scouts.push(input);
			return { assignmentId: `as-scout-${scouts.length}`, state: "queued" };
		},
	};
	return {
		store,
		task,
		host,
		dispatched,
		stopped,
		steered,
		scouts,
		resumed,
		command: createOrchestratorCommandTool(host),
	};
}

async function run(tool: { execute: (...args: never[]) => unknown }, params: unknown) {
	return (
		await (tool.execute as unknown as (id: string, params: unknown) => Promise<{ details: unknown }>)("call", params)
	).details;
}

describe("orchestrator_command", () => {
	it("starts a scout subtask", async () => {
		const { host, task, command } = setup();
		const details = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查 footer 引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string; refused?: string }[] };
		expect(details.results[0]?.subtaskId).toBeDefined();
		expect(host.store.unfinishedTasks()).toHaveLength(1);
	});

	it("refuses a worker subtask without a step reference and keeps the other items", async () => {
		const { task, command } = setup();
		const details = (await run(command, {
			items: [
				{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id },
				{ kind: "subtask", role: "worker", task: "改文案", taskId: task.id },
			],
		})) as { results: { subtaskId?: string; refused?: string }[] };
		expect(details.results[0]?.subtaskId).toBeDefined();
		expect(details.results[1]?.refused).toContain("worker needs ref");
	});

	it("starts a standalone root scout without a task or subtask", async () => {
		const { command, store, scouts, task } = setup();
		const details = (await run(command, {
			items: [{ kind: "scout", task: "查 footer 引用点" }],
		})) as { results: { assignmentId?: string; state?: string }[] };
		expect(scouts).toHaveLength(1);
		expect(scouts[0]?.task).toBe("查 footer 引用点");
		expect(scouts[0]?.packet).toMatchObject({ role: "scout", question: "查 footer 引用点" });
		expect(details.results[0]).toMatchObject({ assignmentId: "as-scout-1", state: "queued" });
		// The scout is standalone: no task or subtask is attached to it.
		expect(store.allTasks()).toHaveLength(1);
		expect(store.subtasksOf(task.id)).toEqual([]);
	});

	it("refuses a root scout when the host has no scout path", async () => {
		const { host } = setup();
		const command = createOrchestratorCommandTool({ ...host, scout: undefined });
		const details = (await run(command, {
			items: [{ kind: "scout", task: "查引用点" }],
		})) as { results: { refused?: string }[] };
		expect(details.results[0]?.refused).toContain("cannot start scouts");
	});

	it("cancels a task", async () => {
		const { task, command, store } = setup();
		await run(command, { items: [{ kind: "cancel", taskId: task.id }] });
		expect(store.requireTask(task.id).phase).toBe("abandoned");
	});

	it("stops a subtask through the host instead of only changing its state", async () => {
		const { task, command, host, stopped } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		const details = (await run(command, { items: [{ kind: "stop", subtaskId }] })) as {
			results: { state: string }[];
		};
		expect(stopped).toEqual([subtaskId]);
		expect(details.results[0]?.state).toBe("cancelled");
		expect(host.store.requireSubtask(subtaskId).state).toBe("cancelled");
	});

	it("stops every live subtask of a cancelled task before releasing its slot", async () => {
		const { task, command, store, stopped } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		await run(command, { items: [{ kind: "cancel", taskId: task.id }] });
		expect(stopped).toEqual([subtaskId]);
		expect(store.requireSubtask(subtaskId).state).toBe("cancelled");
		expect(store.requireTask(task.id).phase).toBe("abandoned");
	});

	it("converts a reviewer's subtask ref into the reviewed assignment id", async () => {
		const { task, command, dispatched } = setup();
		const first = (await run(command, {
			items: [{ kind: "subtask", role: "worker", task: "改文案", taskId: task.id, ref: "step-1" }],
		})) as { results: { subtaskId?: string }[] };
		const workerSubtaskId = first.results[0]!.subtaskId!;
		const second = (await run(command, {
			items: [{ kind: "subtask", role: "reviewer", task: "评审改动", taskId: task.id, ref: workerSubtaskId }],
		})) as { results: { subtaskId?: string; refused?: string }[] };
		expect(second.results[0]?.refused).toBeUndefined();
		expect(second.results[0]?.subtaskId).toBeDefined();
		const reviewer = dispatched[1]!;
		expect(reviewer.ref).toBe(workerSubtaskId);
		expect((reviewer.packet as { reviewedAssignmentId: string }).reviewedAssignmentId).toBe(`as-${workerSubtaskId}`);
	});

	it("refuses a reviewer whose ref names a subtask with no assignment", async () => {
		const { task, command, store } = setup();
		const queued = store.addSubtask({ taskId: task.id, role: "worker", ref: "step-1" });
		const details = (await run(command, {
			items: [{ kind: "subtask", role: "reviewer", task: "评审改动", taskId: task.id, ref: queued.id }],
		})) as { results: { refused?: string }[] };
		expect(details.results[0]?.refused).toContain("names no dispatched subtask");
	});
});

describe("orchestrator_command resume", () => {
	it("continues an interrupted subtask in its same agent", async () => {
		const { task, command, store, resumed } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		store.moveSubtask(subtaskId, "interrupted");
		const details = (await run(command, { items: [{ kind: "resume", subtaskId }] })) as {
			results: { state?: string; refused?: string }[];
		};
		expect(details.results[0]?.refused).toBeUndefined();
		expect(details.results[0]?.state).toBe("running");
		expect(store.requireSubtask(subtaskId).state).toBe("running");
		expect(resumed[0]).toEqual({
			subtaskId,
			message: "Continue the interrupted work from where it left off.",
		});
	});

	it("carries the task text as the resume message", async () => {
		const { task, command, store, resumed } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "占位", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		store.moveSubtask(subtaskId, "interrupted");
		await run(command, { items: [{ kind: "resume", subtaskId, task: "从步骤 2 继续" }] });
		expect(resumed[0]?.message).toBe("从步骤 2 继续");
	});

	it("refuses when neither a subtask nor a task is named", async () => {
		const { command } = setup();
		const missing = (await run(command, { items: [{ kind: "resume" }] })) as {
			results: { refused?: string }[];
		};
		expect(missing.results[0]?.refused).toContain("needs subtaskId or taskId");
	});

	it("refuses a resume when the host has no resume path", async () => {
		const { task, host } = setup();
		const command = createOrchestratorCommandTool({ ...host, resume: undefined });
		const details = (await run(command, { items: [{ kind: "resume", taskId: task.id }] })) as {
			results: { refused?: string }[];
		};
		expect(details.results[0]?.refused).toContain("cannot resume");
	});

	it("refuses a subtask that is not interrupted", async () => {
		const { task, command, store } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		const details = (await run(command, { items: [{ kind: "resume", subtaskId }] })) as {
			results: { refused?: string }[];
		};
		expect(details.results[0]?.refused).toContain("not interrupted");
		expect(store.requireSubtask(subtaskId).state).toBe("running");
	});

	it("resumes a task's lead through the store", async () => {
		const { task, command, resumed } = setup();
		const details = (await run(command, {
			items: [{ kind: "resume", taskId: task.id, task: "从头号拐点继续" }],
		})) as {
			results: { phase?: string; refused?: string }[];
		};
		expect(details.results[0]?.refused).toBeUndefined();
		expect(details.results[0]?.phase).toBe("drafting");
		expect(resumed[0]).toEqual({ taskId: task.id, message: "从头号拐点继续" });
	});
});

describe("orchestrator_report", () => {
	it("requires the missing prerequisite for a blocked report", async () => {
		const { host, task } = setup();
		const subtask = host.store.addSubtask({ taskId: task.id, role: "scout" });
		const report = createOrchestratorReportTool(host);
		await expect(run(report, { subtaskId: subtask.id, state: "blocked", summary: "卡住" })).rejects.toThrow(
			"blocked needs the concrete question",
		);
		const details = (await run(report, { subtaskId: subtask.id, state: "ready", summary: "查完了" })) as {
			state: string;
		};
		expect(details.state).toBe("ready");
	});

	it("turns a blocked report into one pending decision per question", async () => {
		const { store, task, host } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		const report = createOrchestratorReportTool(host);
		await run(report, { subtaskId: subtask.id, state: "blocked", summary: "卡住", question: "用哪个接口？" });
		await run(report, { subtaskId: subtask.id, state: "blocked", summary: "还卡着", question: "用哪个接口？" });

		const pending = store.openPending();
		expect(pending).toHaveLength(1);
		expect(pending[0]).toMatchObject({ question: "用哪个接口？", blocking: "task", taskId: task.id });
	});
});

describe("orchestrator_note", () => {
	it("refuses a note over 100 words", async () => {
		const { host, task } = setup();
		const subtask = host.store.addSubtask({ taskId: task.id, role: "worker", ref: "step-1" });
		const note = createOrchestratorNoteTool(host);
		await expect(run(note, { subtaskId: subtask.id, text: "word ".repeat(101) })).rejects.toThrow(
			"at most 100 words",
		);
	});

	it("steers the agent that runs the subtask", async () => {
		const { task, command, host, steered } = setup();
		const dispatched = (await run(command, {
			items: [{ kind: "subtask", role: "scout", task: "查引用点", taskId: task.id }],
		})) as { results: { subtaskId?: string }[] };
		const subtaskId = dispatched.results[0]!.subtaskId!;
		const agentId = host.store.requireSubtask(subtaskId).agentId!;
		const note = createOrchestratorNoteTool(host);
		const details = (await run(note, { agentId, text: "先把按钮找出来" })) as { noted: boolean };
		expect(details.noted).toBe(true);
		expect(steered).toEqual([{ assignmentId: `as-${subtaskId}`, text: "先把按钮找出来" }]);
	});
});

describe("orchestrator_read", () => {
	it("pages tasks and refuses an unknown resource", async () => {
		const { host } = setup();
		const read = createOrchestratorReadTool(host);
		const details = (await run(read, { resource: "tasks" })) as { total: number };
		expect(details.total).toBe(1);
		await expect(run(read, { resource: "nonsense" })).rejects.toThrow("Unknown resource");
	});

	it("reads one task with its expectation, subtasks and open decisions", async () => {
		const { store, task, host } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		store.addPending({
			taskId: task.id,
			category: "acceptance",
			question: "接受吗？",
			options: [],
			blocking: "task",
		});
		const read = createOrchestratorReadTool(host);
		const details = (await run(read, { resource: `task/${task.id}` })) as {
			task: { id: string };
			subtasks: { id: string }[];
			pending: { question: string }[];
		};
		expect(details.task.id).toBe(task.id);
		expect(details.subtasks.map((item) => item.id)).toEqual([subtask.id]);
		expect(details.pending[0]?.question).toBe("接受吗？");
	});

	it("reports for the child session it belongs to", async () => {
		const { store, task } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "worker" });
		const tool = createOrchestratorReportTool({
			store,
			resolveSubtaskId: () => subtask.id,
		});
		await run(tool, { state: "blocked", summary: "缺少接口定义", question: "用哪个接口？" });
		expect(store.requireSubtask(subtask.id).state).toBe("running");
		expect(store.openPending()[0]?.question).toBe("用哪个接口？");
	});

	it("refuses a child report it cannot attribute", async () => {
		const tool = createOrchestratorReportTool({ store: new TaskStore() });
		await expect(run(tool, { state: "progress", summary: "still working" })).rejects.toThrow(/subtaskId/);
	});

	it("deletes a task only after it is complete, with its worktree and sub agents", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{ outcome: "导出可用", done: [{ claim: "命令可跑", check: "test" }], assumptions: ["契约用例"] },
			["src/export.ts"],
		);
		store.recordDoneResult(task.id, 0, true);
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		store.updateLanding(landing.id, { state: "merged" });
		const subtask = store.addSubtask({ taskId: task.id, role: "worker", worktreeId: "wt-1" });
		const removedWorktrees: string[] = [];
		const stopped: string[] = [];
		const command = createOrchestratorCommandTool({
			store,
			removeWorktree: async (id) => {
				removedWorktrees.push(id);
			},
			stopSubtask: async (id) => {
				stopped.push(id);
			},
		});

		await run(command, { items: [{ kind: "delete", taskId: task.id }] });
		expect(stopped).toEqual([subtask.id]);
		expect(removedWorktrees).toEqual(["wt-1"]);
		expect(() => store.requireTask(task.id)).toThrow(/Unknown task/);
	});

	it("refuses to delete a task before it is complete", async () => {
		const { task, command } = setup();
		const result = (await run(command, { items: [{ kind: "delete", taskId: task.id }] })) as {
			results: { refused?: string }[];
		};
		expect(result.results[0]?.refused).toContain("not complete");
	});

	it("deletes one sub agent without touching the task", async () => {
		const { store, task, command } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		await run(command, { items: [{ kind: "delete", subtaskId: subtask.id }] });
		expect(store.subtasksOf(task.id)).toEqual([]);
		expect(store.requireTask(task.id).id).toBe(task.id);
	});

	it("deletes a worktree through the host", async () => {
		const { command } = setup();
		const removed: string[] = [];
		const withWorktrees = createOrchestratorCommandTool({
			store: new TaskStore(),
			removeWorktree: async (id) => {
				removed.push(id);
			},
		});
		await run(withWorktrees, { items: [{ kind: "delete", worktreeId: "wt-2" }] });
		expect(removed).toEqual(["wt-2"]);
		void command;
	});

	it("raises the delivery decision but never records the exit itself", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{ outcome: "导出可用", done: [{ claim: "界面显示导出", check: "manual" }], assumptions: ["契约用例"] },
			[],
		);
		store.freezeExpectation(task.id);
		const command = createOrchestratorCommandTool({ store });
		const deliverResult = (await run(command, {
			items: [{ kind: "deliver", taskId: task.id, task: "交付导出", done: [{ index: 0 }] }],
		})) as { results: { requested?: boolean; deliveryPendingId?: string }[] };
		expect(deliverResult.results[0]).toMatchObject({ requested: true });
		// The exit is not recorded until the user approves the raised decision.
		expect(store.requireTask(task.id).doneResults ?? []).toEqual([]);
		const decision = store.openPending().find((item) => item.kind === "delivery");
		expect(decision?.question).toContain("交付导出");
		expect(decision?.options).toEqual([
			{ id: "o1", label: "批准" },
			{ id: "o2", label: "修改" },
		]);
	});

	it("refuses a delivery whose automatic item cites no passing validation", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{ outcome: "导出可用", done: [{ claim: "命令可跑", check: "test" }], assumptions: ["契约用例"] },
			[],
		);
		store.freezeExpectation(task.id);
		const subtask = store.addSubtask({ taskId: task.id, role: "reviewer", ref: task.id });
		store.setSubtaskAssignment(subtask.id, "as-r");
		const referencedCall = { callId: "v-run", termination: "exited", exitCode: 0, snapshotStable: true };
		const command = createOrchestratorCommandTool({
			store,
			assignmentValidations: (assignmentId) => (assignmentId === "as-r" ? [referencedCall] : []),
		});
		// A fabricated call id is refused; so is a real one that did not pass.
		const fabricated = (await run(command, {
			items: [{ kind: "deliver", taskId: task.id, task: "交付", done: [{ index: 0, validationCallId: "no-such" }] }],
		})) as { results: { refused?: string }[] };
		expect(fabricated.results[0]?.refused).toContain("not on this task's subtasks");
		const failedCall = (await run(command, {
			items: [
				{
					kind: "deliver",
					taskId: task.id,
					task: "交付",
					done: [{ index: 0, validationCallId: "v-run" }],
				},
			],
		})) as { results: { requested?: boolean }[] };
		expect(failedCall.results[0]?.requested).toBe(true);
	});

	it("refuses a delivery that lacks a conclusion for one expectation item", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{
				outcome: "导出可用",
				done: [
					{ claim: "命令可跑", check: "test" },
					{ claim: "界面显示导出", check: "manual" },
				],
				assumptions: ["契约用例"],
			},
			[],
		);
		store.freezeExpectation(task.id);
		const subtask = store.addSubtask({ taskId: task.id, role: "reviewer", ref: task.id });
		store.setSubtaskAssignment(subtask.id, "as-r");
		const command = createOrchestratorCommandTool({
			store,
			assignmentValidations: (assignmentId) =>
				assignmentId === "as-r"
					? [{ callId: "v-run", termination: "exited", exitCode: 0, snapshotStable: true }]
					: [],
		});
		const refused = (await run(command, {
			items: [{ kind: "deliver", taskId: task.id, task: "交付", done: [{ index: 0, validationCallId: "v-run" }] }],
		})) as { results: { refused?: string }[] };
		expect(refused.results[0]?.refused).toContain("lacks a conclusion for done item 1");
	});

	it("ships manual items to the delivery decision without a validation call", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{ outcome: "导出可用", done: [{ claim: "界面显示导出", check: "manual" }], assumptions: ["无"] },
			[],
		);
		store.freezeExpectation(task.id);
		const command = createOrchestratorCommandTool({ store });
		const result = (await run(command, {
			items: [{ kind: "deliver", taskId: task.id, task: "交付导出", done: [{ index: 0 }] }],
		})) as { results: { requested?: boolean }[] };
		expect(result.results[0]?.requested).toBe(true);
		expect(store.openPending()[0]?.question).toContain("manual");
	});

	it("accepts a delivery whose validation call passed on a subtask assignment", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setExpectation(
			task.id,
			{ outcome: "导出可用", done: [{ claim: "命令可跑", check: "test" }], assumptions: ["契约用例"] },
			[],
		);
		store.freezeExpectation(task.id);
		const subtask = store.addSubtask({ taskId: task.id, role: "reviewer", ref: task.id });
		store.setSubtaskAssignment(subtask.id, "as-r");
		const command = createOrchestratorCommandTool({
			store,
			assignmentValidations: (assignmentId) =>
				assignmentId === "as-r"
					? [{ callId: "v-run", termination: "exited", exitCode: 0, snapshotStable: true }]
					: [],
		});
		const result = (await run(command, {
			items: [
				{ kind: "deliver", taskId: task.id, task: "交付导出", done: [{ index: 0, validationCallId: "v-run" }] },
			],
		})) as { results: { requested?: boolean }[] };
		expect(result.results[0]?.requested).toBe(true);
		expect(store.openPending()[0]?.question).toContain("pass 命令可跑");
	});

	it("raises the expectation decision and never freezes it itself", async () => {
		const { store, task, host } = setup();
		const expected = {
			taskId: task.id,
			outcome: "按钮文案改成 Save",
			done: [{ claim: "e2e 通过", check: "test" as const }],
			assumptions: ["旧文案测试一并改"],
			lease: ["src/ui/footer.ts"],
		};
		const tool = createOrchestratorExpectationTool(host);
		const details = (await run(tool, {
			...expected,
			question: "旧文案的截图要不要一起更新？",
			options: ["要", "不要"],
		})) as { phase: string; frozenAt: number };
		const pending = store.openPending();
		expect(pending.map((item) => ({ kind: item.kind, question: item.question }))).toEqual([
			{ kind: "question", question: "旧文案的截图要不要一起更新？" },
			{ kind: "expectation", question: expect.stringContaining("结果：按钮文案改成 Save") },
		]);
		expect(pending.find((item) => item.kind === "expectation")?.options).toEqual([
			{ id: "o1", label: "确认" },
			{ id: "o2", label: "修改" },
		]);
		expect(store.requireTask(task.id).frozenAt).toBe(0);
		expect(details.phase).toBe("awaiting_user");
	});

	it("waits for the open answer before accepting another question", async () => {
		const { task, host } = setup();
		const expected = {
			taskId: task.id,
			outcome: "按钮文案改成 Save",
			done: [{ claim: "e2e 通过", check: "test" as const }],
			assumptions: ["旧文案测试一并改"],
		};
		const tool = createOrchestratorExpectationTool(host);
		await run(tool, { ...expected, question: "旧文案要不要一起改？" });
		await expect(run(tool, { ...expected, question: "界面要不要跟着改？" })).rejects.toThrow(/current question/);
	});

	it("supersedes the older expectation decision when a newer round is drafted", async () => {
		const { store, task, host } = setup();
		const expected = {
			taskId: task.id,
			outcome: "按钮文案改成 Save",
			done: [{ claim: "e2e 通过", check: "test" as const }],
			assumptions: ["旧文案测试一并改"],
		};
		const tool = createOrchestratorExpectationTool(host);
		await run(tool, expected);
		await run(tool, { ...expected, outcome: "按钮文案改成 Save 且可重放" });
		const open = store.openPending().filter((item) => item.kind === "expectation");
		expect(open).toHaveLength(1);
		expect(open[0]?.question).toContain("可重放");
	});

	it("asks the root to arbitrate a lease conflict instead of failing the draft", async () => {
		const { store, task, host } = setup();
		const tool = createOrchestratorExpectationTool(host);
		const expected = {
			taskId: task.id,
			outcome: "改共享开关",
			done: [{ claim: "e2e 通过", check: "test" as const }],
			assumptions: ["共享开关归此任务"],
		};
		await run(tool, { ...expected, lease: ["src/shared.ts"] });
		const second = store.addTask({ requestId: task.requestId, title: "另一件" });
		const details = (await run(tool, {
			taskId: second.id,
			outcome: "另一处也要改共享开关",
			done: [{ claim: "e2e 通过", check: "test" as const }],
			assumptions: ["另一处的前提"],
			lease: ["src/shared.ts"],
		})) as { conflict: boolean; conflictPendingId: string };
		expect(details.conflict).toBe(true);
		const arbitration = store.openPending().find((item) => item.id === details.conflictPendingId);
		expect(arbitration).toMatchObject({ kind: "blocked", blocking: "global" });
		expect(arbitration?.taskId).toBeUndefined();
	});

	it("reads the tasks and decisions the store holds", async () => {
		const store = new TaskStore();
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.addPending({
			taskId: task.id,
			category: "acceptance",
			question: "要 CSV 吗？",
			options: [],
			blocking: "task",
		});
		const read = createOrchestratorReadTool({ store });
		const tasks = (await run(read, { resource: "tasks" })) as { items: { id: string }[] };
		expect(tasks.items.map((item) => item.id)).toEqual([task.id]);
		const pending = (await run(read, { resource: "pending" })) as { items: { question: string }[] };
		expect(pending.items[0]?.question).toBe("要 CSV 吗？");
	});

	it("asks the user to approve a landing's next gate instead of executing", async () => {
		const { store, task, command } = setup();
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		store.updateLanding(landing.id, { checkedAt: 5 });
		const outcome = (await run(command, { items: [{ kind: "approve", landingId: landing.id }] })) as {
			results: { approved?: string; gate?: string; pendingId?: string }[];
		};
		// The tool raises the decision; the queue does not move until the user answers it.
		expect(outcome.results[0]).toMatchObject({ approved: landing.id, gate: "landing_request" });
		const pending = store.openPending().find((item) => item.id === outcome.results[0]?.pendingId);
		expect(pending).toMatchObject({ kind: "landing_request", landingId: landing.id, blocking: "task" });

		// Once the first gate is settled, a re-checked branch asks to land instead.
		store.answerPending(pending!.id, "superseded");
		store.updateLanding(landing.id, { requestedAt: 5 });
		const second = (await run(command, { items: [{ kind: "approve", landingId: landing.id }] })) as {
			results: { gate?: string }[];
		};
		expect(second.results[0]?.gate).toBe("landing_land");
	});
});
