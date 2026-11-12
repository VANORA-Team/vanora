import { describe, expect, it } from "vitest";
import { attentionNotices } from "../src/core/attention.ts";
import { deleteNode } from "../src/core/delete-node.ts";
import { TaskStore } from "../src/core/task-store.ts";
import {
	createLeadOrchestratorTools,
	createOrchestratorApproveTool,
	createOrchestratorDeleteTool,
	createOrchestratorDeliverTool,
	createOrchestratorExpectationTool,
	createOrchestratorNoteTool,
	createOrchestratorProposeTool,
	createOrchestratorReadTool,
	createOrchestratorReportTool,
	createOrchestratorScoutTool,
	createOrchestratorSubtaskCreateTool,
	createOrchestratorSubtaskResumeTool,
	createOrchestratorSubtaskStopTool,
	createOrchestratorTaskAmendTool,
	createOrchestratorTaskCancelTool,
	createOrchestratorTaskCreateTool,
	createOrchestratorTaskIntegrateTool,
	createOrchestratorTaskResumeTool,
	createRootOrchestratorTools,
	type OrchestratorToolHost,
	type ValidationFact,
} from "../src/core/tools/orchestrator.ts";

function setup() {
	const store = new TaskStore();
	const request = store.addRequest("把按钮文案改成 Save");
	const task = store.addTask({ requestId: request.id, title: "保存按钮文案" });
	const dispatched: Array<{ role: string; ref?: string; packet?: unknown; plannerPath?: string; claims?: string[] }> =
		[];
	const stopped: string[] = [];
	const steered: Array<{ assignmentId: string; text: string }> = [];
	const scouts: Array<{ task: string; packet?: unknown }> = [];
	const resumed: Array<{ subtaskId?: string; taskId?: string; message: string }> = [];
	const created: Array<{ title: string; request: string; parentTaskId?: string }> = [];
	const closed: string[] = [];
	let released = 0;
	const host: OrchestratorToolHost = {
		store,
		dispatch: async (input) => {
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
		stepFiles: async () => ["src/ui/footer.ts"],
		stopSubtask: async (subtaskId) => {
			stopped.push(subtaskId);
			store.moveSubtask(subtaskId, "cancelled");
		},
		steer: async (assignmentId, text) => {
			steered.push({ assignmentId, text });
		},
		resume: async (input) => {
			resumed.push(input);
			if (input.subtaskId) {
				store.moveSubtask(input.subtaskId, "running");
				return { state: "running" };
			}
			return { phase: store.requireTask(input.taskId ?? "").phase };
		},
		scout: async (input) => {
			scouts.push(input);
			return { assignmentId: `as-scout-${scouts.length}`, state: "queued" };
		},
		createTask: async (input) => {
			created.push(input);
			const next = store.addTask({
				requestId: store.requestByText(input.request).id,
				title: input.title,
				...(input.parentTaskId ? { parentTaskId: input.parentTaskId } : {}),
			});
			return { taskId: next.id };
		},
		onTaskClosed: async (taskId) => {
			closed.push(taskId);
		},
		onSlotReleased: async () => {
			released += 1;
		},
		settleTaskWork: async () => [],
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
		created,
		closed,
		released: () => released,
	};
}

async function run(tool: { execute: (...args: never[]) => unknown }, params: unknown) {
	return (
		await (tool.execute as unknown as (id: string, params: unknown) => Promise<{ details: unknown }>)("call", params)
	).details;
}

const draft = {
	outcome: "按钮文案改成 Save",
	done: [{ claim: "e2e 通过", check: "test" as const }],
	assumptions: ["旧文案测试一并改"],
};

function frozenTask(done: { claim: string; check: "test" | "manual" }[]) {
	const store = new TaskStore();
	const task = store.addTask({ requestId: store.addRequest("导出功能").id, title: "导出" });
	store.setExpectation(task.id, { outcome: "导出可用", done, assumptions: ["契约用例"] }, []);
	store.freezeExpectation(task.id);
	const reviewer = store.addSubtask({ taskId: task.id, role: "reviewer", ref: task.id });
	store.setSubtaskAssignment(reviewer.id, "as-r");
	const facts: ValidationFact[] = [
		{ callId: "v-pass", termination: "exited", exitCode: 0, snapshotStable: true },
		{ callId: "v-fail", termination: "exited", exitCode: 1, snapshotStable: true },
	];
	const host: OrchestratorToolHost = {
		store,
		assignmentValidations: (assignmentId) => (assignmentId === "as-r" ? facts : []),
	};
	return { store, task, host, reviewer };
}

describe("tool surface", () => {
	it("gives the root and the lead disjoint command sets", () => {
		const { host } = setup();
		const root = createRootOrchestratorTools(host).map((tool) => tool.name);
		const lead = createLeadOrchestratorTools(host).map((tool) => tool.name);
		expect(root).toContain("orchestrator_task_create");
		for (const name of [
			"orchestrator_task_create",
			"orchestrator_task_cancel",
			"orchestrator_task_amend",
			"orchestrator_delete",
			"orchestrator_approve",
		])
			expect(lead).not.toContain(name);
		expect(lead).toEqual(expect.arrayContaining(["orchestrator_subtask_create", "orchestrator_deliver"]));
	});
});

describe("orchestrator_subtask_create", () => {
	it("starts a scout subtask in the lead's own task", async () => {
		const { host, task, dispatched } = setup();
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		const details = (await run(tool, { role: "scout", objective: "查 footer 引用点" })) as {
			subtaskId: string;
			agentId: string;
		};
		expect(details.agentId).toBe(`agent-${details.subtaskId}`);
		expect(dispatched[0]?.packet).toMatchObject({ role: "scout", question: "查 footer 引用点" });
	});

	it("refuses a worker with neither a plan step nor a direct implementation", async () => {
		const { host, task } = setup();
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		await expect(run(tool, { role: "worker", objective: "改文案" })).rejects.toThrow(
			/ref to a plan step, or a direct implementation with instructions, scope/,
		);
	});

	it("refuses a worker while the task's plan proposal is unanswered, and dispatches once it is answered", async () => {
		const { host, task, store, dispatched } = setup();
		store.setTaskPlannerPath(task.id, "plan.json");
		store.addPending({
			taskId: task.id,
			category: "plan",
			kind: "plan",
			question: "按步骤 1-3 拆分（计划：plan.json）",
			options: [],
			blocking: "none",
			blocksWhat: ["按此计划执行"],
		});
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		await expect(run(tool, { role: "worker", objective: "按计划改", ref: "step-1" })).rejects.toThrow(
			/plan proposal is unanswered/,
		);
		await expect(run(tool, { role: "planner", objective: "修计划" })).resolves.toBeDefined();
		await expect(run(tool, { role: "scout", objective: "补查" })).resolves.toBeDefined();
		store.answerPending(store.openPending()[0]!.id, "确认");
		await run(tool, { role: "worker", objective: "按计划改", ref: "step-1" });
		const workerDispatch = dispatched.filter((d) => d.role === "worker");
		expect(workerDispatch).toHaveLength(1);
		expect(workerDispatch[0]).toMatchObject({ role: "worker", ref: "step-1" });
	});

	it("leases a direct implementation's scope and a plan step's files", async () => {
		const { host, task, store, dispatched } = setup();
		store.setTaskPlannerPath(task.id, "plan.json");
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		await run(tool, {
			role: "worker",
			objective: "改文案",
			instructions: "把 Submit 改成 Save",
			scope: ["src/ui/button.ts"],
			acceptance: ["按钮显示 Save"],
			verification: [{ command: "npm test", expected: "pass" }],
		});
		await run(tool, { role: "worker", objective: "按计划改", ref: "step-1" });
		expect(dispatched[0]?.claims).toEqual(["src/ui/button.ts"]);
		expect(dispatched[0]?.packet).toMatchObject({ role: "worker", files: ["src/ui/button.ts"] });
		expect(dispatched[1]).toMatchObject({ ref: "step-1", claims: ["src/ui/footer.ts"] });
		expect(dispatched[1]?.packet).toBeUndefined();
	});

	it("converts a reviewer's subtask ref into the reviewed assignment id", async () => {
		const { host, task, dispatched } = setup();
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		const worker = (await run(tool, { role: "scout", objective: "查" })) as { subtaskId: string };
		await run(tool, { role: "reviewer", objective: "评审改动", ref: worker.subtaskId });
		expect((dispatched[1]?.packet as { reviewedAssignmentId: string }).reviewedAssignmentId).toBe(
			`as-${worker.subtaskId}`,
		);
	});

	it("refuses a subtask in another task", async () => {
		const { host, store, task } = setup();
		const other = store.addTask({ requestId: task.requestId, title: "另一件" });
		const tool = createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id });
		await expect(run(tool, { taskId: other.id, role: "scout", objective: "查" })).rejects.toThrow(
			/outside this session's scope/,
		);
	});
});

describe("subtask and task control", () => {
	it("stops and resumes a subtask through the host", async () => {
		const { host, task, store, stopped, resumed } = setup();
		const scout = store.addSubtask({ taskId: task.id, role: "scout" });
		store.moveSubtask(scout.id, "running");
		await run(createOrchestratorSubtaskStopTool(host), { subtaskId: scout.id });
		expect(stopped).toEqual([scout.id]);
		const interrupted = store.addSubtask({ taskId: task.id, role: "scout" });
		store.moveSubtask(interrupted.id, "running");
		store.moveSubtask(interrupted.id, "interrupted");
		const details = (await run(createOrchestratorSubtaskResumeTool(host), {
			subtaskId: interrupted.id,
			message: "从步骤 2 继续",
		})) as { state: string };
		expect(details.state).toBe("running");
		expect(resumed).toEqual([{ subtaskId: interrupted.id, message: "从步骤 2 继续" }]);
	});

	it("resumes a task's lead", async () => {
		const { host, task, resumed } = setup();
		const details = (await run(createOrchestratorTaskResumeTool(host), { taskId: task.id, message: "继续" })) as {
			phase: string;
		};
		expect(details.phase).toBe("drafting");
		expect(resumed).toEqual([{ taskId: task.id, message: "继续" }]);
	});

	it("restores an abandoned task to drafting and reopens its lead", async () => {
		const { host, task, store, resumed } = setup();
		store.setTaskLeadAssignment(task.id, "lead-1");
		store.moveTask(task.id, "abandoned");
		const details = (await run(createOrchestratorTaskResumeTool(host), { taskId: task.id, message: "重新开始" })) as {
			phase: string;
			restored: boolean;
		};
		expect(details).toMatchObject({ phase: "drafting", restored: true });
		expect(store.requireTask(task.id).settledAt).toBeUndefined();
		expect(resumed[0]).toMatchObject({ taskId: task.id });
		expect(resumed[0]?.message).toContain("任务已从废弃撤回");
	});

	it("refuses to restore a task whose worktree was deleted", async () => {
		const { host, task, store } = setup();
		store.setTaskWorktree(task.id, "wt-1");
		store.moveTask(task.id, "abandoned");
		await expect(
			run(createOrchestratorTaskResumeTool({ ...host, worktreeExists: async () => false }), {
				taskId: task.id,
				message: "重新开始",
			}),
		).rejects.toThrow(/worktree was deleted/);
		expect(store.requireTask(task.id).phase).toBe("abandoned");
	});

	it("starts a restored task that never ran", async () => {
		const { host, task, store, resumed } = setup();
		store.moveTask(task.id, "abandoned");
		const started: string[] = [];
		const details = (await run(
			createOrchestratorTaskResumeTool({
				...host,
				startTask: async (taskId) => {
					started.push(taskId);
					return { taskId };
				},
			}),
			{ taskId: task.id, message: "重新开始" },
		)) as { restored: boolean };
		expect(details.restored).toBe(true);
		expect(started).toEqual([task.id]);
		expect(resumed).toEqual([]);
	});

	it("rebases the task's worktree onto the primary worktree as the lead's base sync", async () => {
		const { host, task, store } = setup();
		store.setTaskWorktree(task.id, "wt-1");
		const calls: Array<[string, string, string?]> = [];
		const details = (await run(
			createOrchestratorTaskIntegrateTool({
				...host,
				integrateWorktree: async (sourceId, targetId, commitTitle) => {
					calls.push([sourceId, targetId, commitTitle]);
					return { state: "rebased", message: "Rebased wt-1 onto main" };
				},
			}),
			{ taskId: task.id },
		)) as { state: string; message: string };
		expect(calls).toEqual([["root", "wt-1", task.title]]);
		expect(details).toMatchObject({ taskId: task.id, state: "rebased", message: "Rebased wt-1 onto main" });
	});

	it("guides the lead to a resolving worker when integration conflicts", async () => {
		const { host, task, store } = setup();
		store.setTaskWorktree(task.id, "wt-1");
		const details = (await run(
			createOrchestratorTaskIntegrateTool({
				...host,
				integrateWorktree: async () => ({
					state: "conflict",
					message: "conflict markers remain in shared.txt",
				}),
			}),
			{ taskId: task.id },
		)) as { state: string; message: string };
		expect(details.state).toBe("conflict");
		expect(details.message).toContain("shared.txt");
		expect(details.message).toMatch(/worker/i);
	});

	it("refuses a task without its own worktree branch and a session without integrate", async () => {
		const { host, task } = setup();
		await expect(run(createOrchestratorTaskIntegrateTool(host), { taskId: task.id })).rejects.toThrow(
			/cannot integrate worktrees/,
		);
		await expect(
			run(createOrchestratorTaskIntegrateTool({ ...host, integrateWorktree: async () => ({ state: "rebased" }) }), {
				taskId: task.id,
			}),
		).rejects.toThrow(/no worktree branch to integrate/);
	});

	it("cancels a task: stops its live subtasks and frees its slot", async () => {
		const { host, task, store, stopped, closed } = setup();
		const scout = store.addSubtask({ taskId: task.id, role: "scout" });
		store.moveSubtask(scout.id, "running");
		await run(createOrchestratorTaskCancelTool(host), { taskId: task.id, reason: "用户不要了" });
		expect(stopped).toEqual([scout.id]);
		expect(store.requireTask(task.id).phase).toBe("abandoned");
		expect(closed).toEqual([task.id]);
	});

	it("creates a task with lineage", async () => {
		const { host, task, created } = setup();
		await run(createOrchestratorTaskCreateTool(host), {
			title: "导出 CSV",
			request: "顺便做个导出",
			parentTaskId: task.id,
		});
		expect(created[0]).toMatchObject({ title: "导出 CSV", request: "顺便做个导出", parentTaskId: task.id });
	});

	it("takes prohibitions only when the quote is verbatim in the user's request", async () => {
		const { host, created } = setup();
		const tool = createOrchestratorTaskCreateTool(host);
		await expect(
			run(tool, {
				title: "导出 CSV",
				request: "做个导出，别碰 vendor 目录",
				prohibitions: [{ quote: "不要修改 vendor", paths: ["vendor/"] }],
			}),
		).rejects.toThrow(/not verbatim in the request/);
		expect(created).toEqual([]);
		await run(tool, {
			title: "导出 CSV",
			request: "做个导出，别碰 vendor 目录",
			prohibitions: [{ quote: "别碰 vendor 目录", paths: ["vendor/"] }],
		});
		expect(created[0]).toMatchObject({ prohibitions: [{ quote: "别碰 vendor 目录", paths: ["vendor/"] }] });
	});

	it("starts a standalone root scout", async () => {
		const { host, scouts, store, task } = setup();
		const details = await run(createOrchestratorScoutTool(host), { question: "查 footer 引用点" });
		expect(details).toEqual({ assignmentId: "as-scout-1", state: "queued" });
		expect(scouts[0]?.packet).toMatchObject({ role: "scout", question: "查 footer 引用点" });
		expect(store.subtasksOf(task.id)).toEqual([]);
	});
});

describe("orchestrator_task_amend", () => {
	it("sends a task without dispatched workers back to drafting, keeping answered questions", async () => {
		const { host, task, store, steered, released } = setup();
		store.setTaskLeadAssignment(task.id, "lead-1");
		const question = store.addPending({
			taskId: task.id,
			category: "acceptance",
			kind: "question",
			question: "截图要更新吗？",
			options: [],
			blocking: "task",
		});
		store.answerPending(question.id, "要");
		store.setExpectation(task.id, draft, []);
		store.freezeExpectation(task.id);
		const details = (await run(createOrchestratorTaskAmendTool(host), {
			taskId: task.id,
			text: "另外按钮颜色改成蓝色",
		})) as { phase: string; redrafting: boolean };
		expect(details).toMatchObject({ phase: "drafting", redrafting: true });
		expect(store.requireTask(task.id).frozenAt).toBe(0);
		expect(released()).toBe(1);
		expect(store.answeredPending(task.id).map((item) => item.answer)).toEqual(["要"]);
		expect(steered[0]?.assignmentId).toBe("lead-1");
		expect(steered[0]?.text).toContain("另外按钮颜色改成蓝色");
		expect(steered[0]?.text).toContain("截图要更新吗？ → 要");
	});

	it("amends a started task in place: subtasks stop, their work commits to the branch, the lead redrafts", async () => {
		const { host, task, store, created, steered, released } = setup();
		store.setTaskLeadAssignment(task.id, "lead-1");
		store.setExpectation(task.id, draft, []);
		store.freezeExpectation(task.id);
		store.recordDoneResult(task.id, 0, true);
		const worker = store.addSubtask({ taskId: task.id, role: "worker", ref: "step-1" });
		store.setSubtaskAssignment(worker.id, "as-w");
		store.moveSubtask(worker.id, "running");
		store.moveTask(task.id, "active");
		const order: string[] = [];
		const details = (await run(
			createOrchestratorTaskAmendTool({
				...host,
				stopSubtask: async (subtaskId) => {
					order.push(`stop ${subtaskId}`);
					await host.stopSubtask?.(subtaskId);
				},
				settleTaskWork: async (taskId) => {
					order.push(`settle ${taskId}`);
					return ["改动未能提交"];
				},
			}),
			{ taskId: task.id, text: "改成 Save changes" },
		)) as { phase: string; redrafting: boolean; stopped: string[]; notes: string[] };
		// The task keeps its identity: the subtasks stop, their leftover work commits to the same
		// branch, and the same lead re-enters the expectation round.
		expect(order).toEqual([`stop ${worker.id}`, `settle ${task.id}`]);
		expect(details).toMatchObject({
			phase: "drafting",
			redrafting: true,
			stopped: [worker.id],
			notes: ["改动未能提交"],
		});
		expect(created).toEqual([]);
		expect(store.requireTask(task.id)).toMatchObject({ phase: "drafting", frozenAt: 0, doneResults: [] });
		expect(released()).toBe(1);
		expect(store.openPending()).toEqual([]);
		expect(steered[0]?.assignmentId).toBe("lead-1");
		expect(steered[0]?.text).toContain("改成 Save changes");
		expect(steered[0]?.text).toContain("分支与工作区不变");
	});

	it("keeps the task's prohibitions on the amended task itself", async () => {
		const { host, store, created } = setup();
		const guarded = store.addTask({
			requestId: store.addRequest("改按钮，别碰 vendor").id,
			title: "按钮",
			prohibitions: [{ quote: "别碰 vendor", paths: ["vendor/"] }],
		});
		store.setExpectation(guarded.id, draft, []);
		store.freezeExpectation(guarded.id);
		store.moveTask(guarded.id, "active");
		const details = (await run(createOrchestratorTaskAmendTool(host), {
			taskId: guarded.id,
			text: "按钮改蓝色",
		})) as {
			phase: string;
		};
		expect(details.phase).toBe("drafting");
		expect(created).toEqual([]);
		expect(store.requireTask(guarded.id)).toMatchObject({
			prohibitions: [{ quote: "别碰 vendor", paths: ["vendor/"] }],
		});
	});
});

describe("orchestrator_expectation", () => {
	it("raises only the question when one is asked, and the confirmation otherwise", async () => {
		const { store, task, host } = setup();
		const tool = createOrchestratorExpectationTool({ ...host, scopeTaskId: task.id });
		await run(tool, {
			...draft,
			lease: ["src/ui/footer.ts"],
			question: "截图要不要一起更新？",
			options: ["要", "不要"],
		});
		expect(store.openPending().map((item) => ({ kind: item.kind, blocksWhat: item.blocksWhat }))).toEqual([
			{ kind: "question", blocksWhat: ["预期确认"] },
		]);
		await expect(run(tool, draft)).rejects.toThrow(/Wait for the user to answer the current question/);
		store.answerPending(store.openPending()[0]!.id, "要");
		const details = (await run(tool, draft)) as { phase: string };
		const open = store.openPending();
		expect(open).toHaveLength(1);
		expect(open[0]).toMatchObject({ kind: "expectation", blocksWhat: ["开工"] });
		expect(open[0]?.options.map((option) => option.label)).toEqual(["确认", "修改"]);
		expect(store.requireTask(task.id).frozenAt).toBe(0);
		expect(details.phase).toBe("awaiting_user");
	});

	it("shows a capture:none visual and its draft inside the confirmation", async () => {
		const { store, task, host } = setup();
		const written: string[] = [];
		await run(
			createOrchestratorExpectationTool({
				...host,
				captureDeclaration: () => ({ mode: "tui" }),
				writeVisualDraft: async (taskId, index) => {
					written.push(`${taskId}:${index}`);
					return `.vanora/scratch/s/${taskId}/visual-${index + 1}.txt`;
				},
			}),
			{
				...draft,
				taskId: task.id,
				visuals: [
					{ claim: "保存按钮", form: "ascii", sourceQuote: "按钮叫 Save", capture: "none", draft: "[ Save ]" },
					{ claim: "页脚", form: "text", sourceQuote: "页脚不变" },
				],
			},
		);
		const open = store.openPending();
		expect(open).toHaveLength(1);
		expect(open[0]?.kind).toBe("expectation");
		expect(open[0]?.question).toContain("采集：none");
		expect(open[0]?.question).toContain("无法采集：交付时给出带文件行号的事实");
		expect(open[0]?.question).toContain("[ Save ]");
		expect(written).toEqual([`${task.id}:0`]);
		// A visual without its own capture takes the project's declaration.
		expect(store.requireTask(task.id).expectation?.visuals?.map((visual) => visual.capture)).toEqual(["none", "tui"]);
		expect(store.requireTask(task.id).expectation?.visuals?.[0]?.draftPath).toBe(
			`.vanora/scratch/s/${task.id}/visual-1.txt`,
		);
	});

	it("asks the user to confirm the project's capture before the first draft with visuals", async () => {
		const { store, task, host } = setup();
		const details = (await run(
			createOrchestratorExpectationTool({
				...host,
				captureDeclaration: () => undefined,
				suggestCapture: async () => ({ mode: "webui", source: "inferred", reason: "依赖 vite 是网页前端框架" }),
			}),
			{ ...draft, taskId: task.id, visuals: [{ claim: "保存按钮", form: "ascii", sourceQuote: "按钮叫 Save" }] },
		)) as { asked: string };
		expect(details.asked).toBe("capture");
		const open = store.openPending();
		expect(open).toHaveLength(1);
		expect(open[0]).toMatchObject({ kind: "question", category: "acceptance", blocksWhat: ["界面确认"] });
		expect(open[0]?.options[0]).toMatchObject({ id: "inferred", label: "webui" });
		expect(store.requireTask(task.id).expectation?.visuals).toHaveLength(1);
	});

	it("supersedes the older confirmation when a newer round is drafted", async () => {
		const { store, task, host } = setup();
		const tool = createOrchestratorExpectationTool({ ...host, scopeTaskId: task.id });
		await run(tool, draft);
		await run(tool, { ...draft, outcome: "按钮文案改成 Save 且可重放" });
		const open = store.openPending();
		expect(open).toHaveLength(1);
		expect(open[0]?.question).toContain("可重放");
	});

	it("refuses a frozen expectation and names the root's amendment", async () => {
		const { store, task, host } = setup();
		store.setExpectation(task.id, draft, []);
		store.freezeExpectation(task.id);
		await expect(run(createOrchestratorExpectationTool({ ...host, scopeTaskId: task.id }), draft)).rejects.toThrow(
			/frozen; changes go through the root's orchestrator_task_amend/,
		);
	});

	it("asks the root to arbitrate a lease conflict instead of failing the draft", async () => {
		const { store, task, host } = setup();
		const tool = createOrchestratorExpectationTool(host);
		await run(tool, { ...draft, taskId: task.id, lease: ["src/shared.ts"] });
		const second = store.addTask({ requestId: task.requestId, title: "另一件" });
		const details = (await run(tool, { ...draft, taskId: second.id, lease: ["src/shared.ts"] })) as {
			conflictPendingId: string;
		};
		const arbitration = store.openPending().find((item) => item.id === details.conflictPendingId);
		expect(arbitration).toMatchObject({ kind: "blocked", blocking: "global" });
		expect(arbitration?.taskId).toBeUndefined();
	});
});

describe("orchestrator_deliver", () => {
	it("raises the delivery decision but never records the exit itself", async () => {
		const { store, task, host } = frozenTask([{ claim: "界面显示导出", check: "manual" }]);
		const result = (await run(createOrchestratorDeliverTool(host), {
			taskId: task.id,
			summary: "交付导出",
			done: [{ index: 0 }],
		})) as { requested: boolean };
		expect(result.requested).toBe(true);
		expect(store.requireTask(task.id).doneResults ?? []).toEqual([]);
		const decision = store.openPending()[0]!;
		expect(decision).toMatchObject({ kind: "delivery", blocksWhat: ["合入"] });
		expect(decision.question).toContain("交付导出");
		expect(decision.question).toContain("manual");
		expect(decision.options.map((option) => option.label)).toEqual(["批准", "修改"]);
	});

	it("grades automatic items against this task's validations", async () => {
		const { task, host } = frozenTask([
			{ claim: "命令可跑", check: "test" },
			{ claim: "界面显示导出", check: "manual" },
		]);
		const tool = createOrchestratorDeliverTool(host);
		await expect(
			run(tool, { taskId: task.id, summary: "交付", done: [{ index: 0, validationCallId: "v-pass" }] }),
		).rejects.toThrow("lacks a conclusion for done item 1");
		await expect(
			run(tool, {
				taskId: task.id,
				summary: "交付",
				done: [{ index: 0, validationCallId: "no-such" }, { index: 1 }],
			}),
		).rejects.toThrow("not on this task's subtasks");
		await expect(
			run(tool, {
				taskId: task.id,
				summary: "交付",
				done: [{ index: 0, validationCallId: "v-fail" }, { index: 1 }],
			}),
		).rejects.toThrow("did not pass");
	});

	it("grades every candidate like the main checks and offers one approval per candidate", async () => {
		const { store, task, host } = frozenTask([{ claim: "命令可跑", check: "test" }]);
		const tool = createOrchestratorDeliverTool(host);
		const candidate = (label: string, callId?: string) => ({
			label,
			summary: `${label} 做法`,
			files: ["src/export.ts"],
			branch: `vanora/${label}`,
			done: [{ index: 0, ...(callId ? { validationCallId: callId } : {}) }],
		});
		await expect(
			run(tool, {
				taskId: task.id,
				summary: "交付",
				done: [{ index: 0, validationCallId: "v-pass" }],
				candidates: [candidate("a", "v-pass"), candidate("b")],
			}),
		).rejects.toThrow(/candidate「b」.*must cite a validationCallId/);
		await run(tool, {
			taskId: task.id,
			summary: "交付",
			done: [{ index: 0, validationCallId: "v-pass" }],
			candidates: [candidate("a", "v-pass"), candidate("b", "v-pass")],
		});
		const decision = store.openPending()[0]!;
		expect(decision.options).toEqual([
			expect.objectContaining({ label: "批准：a", branch: "vanora/a" }),
			expect.objectContaining({ label: "批准：b", branch: "vanora/b" }),
			expect.objectContaining({ label: "修改" }),
		]);
		expect(decision.options.every((option) => option.effect)).toBe(true);
		expect(decision.question).toContain("branch: vanora/a");
		expect(decision.question).toMatch(/b: b 做法[\s\S]*pass 命令可跑 — validation v-pass/);
	});

	it("requires the structured verification for a capture:none visual and lists out-of-bounds changes", async () => {
		const store = new TaskStore();
		const task = store.addTask({ requestId: store.addRequest("导出功能").id, title: "导出" });
		store.setExpectation(
			task.id,
			{
				outcome: "导出可用",
				done: [{ claim: "界面显示导出", check: "manual" }],
				assumptions: ["契约用例"],
				visuals: [
					{ claim: "导出按钮", form: "ascii", sourceQuote: "加个导出按钮", capture: "none" },
					{ claim: "导出对话框", form: "ascii", sourceQuote: "弹窗", capture: "tui", draft: "[ 导出 ]" },
				],
			},
			[],
		);
		store.freezeExpectation(task.id);
		const worker = store.addSubtask({ taskId: task.id, role: "worker" });
		store.recordBoundViolations(worker.id, [{ at: 1, criterion: "lease", files: ["src/shared.ts"], taskId: "t-9" }]);
		const tool = createOrchestratorDeliverTool({ store });
		await expect(run(tool, { taskId: task.id, summary: "交付", done: [{ index: 0 }] })).rejects.toThrow(
			/Visual 0（导出按钮）has capture none; deliver needs visuals\[\]\.verification/,
		);
		await run(tool, {
			taskId: task.id,
			summary: "交付",
			done: [{ index: 0 }],
			visuals: [
				{
					index: 0,
					verification: {
						facts: [{ text: "按钮渲染导出文案", file: "src/export.ts", line: 12 }],
						unverified: ["真实终端里的颜色"],
						suggestion: "doubtful",
						rationale: "只读了代码",
					},
				},
				{ index: 1, render: "\u001b[1m[ 导出 ]\u001b[0m" },
			],
		});
		const question = store.openPending()[0]!.question;
		expect(question).toContain("out of bounds:");
		expect(question).toContain(`${worker.id} 改动 src/shared.ts — 在任务 t-9 的租约内`);
		expect(question).toContain("建议：存疑 — 只读了代码");
		expect(question).toContain("按钮渲染导出文案（src/export.ts:12）");
		expect(question).toContain("真实终端里的颜色");
		expect(question).toMatch(/确认稿\s+│ 实际渲染\n\s*[─┼]+\n\s*\[ 导出 \] │ \[ 导出 \]/);
	});
});

describe("orchestrator_report", () => {
	it("requires the missing kind and question for a blocked report, and tells the lead", async () => {
		const { host, task, store, steered } = setup();
		store.setTaskLeadAssignment(task.id, "lead-1");
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		const report = createOrchestratorReportTool({
			...host,
			resolveSubtaskId: () => subtask.id,
			subtaskObjective: () => "查找导出接口",
		});
		await expect(run(report, { state: "blocked", summary: "卡住", question: "用哪个接口？" })).rejects.toThrow(
			/blocked needs `missing`/,
		);
		await run(report, { state: "blocked", summary: "卡住", missing: "decision", question: "用哪个接口？" });
		await run(report, { state: "blocked", summary: "还卡着", missing: "decision", question: "用哪个接口？" });
		const pending = store.openPending();
		expect(pending).toHaveLength(1);
		expect(pending[0]).toMatchObject({
			kind: "blocked",
			blocksWhat: ["scout 子任务「查找导出接口」的进展"],
			taskId: task.id,
		});
		expect(pending[0]?.question).toContain("decision");
		expect(steered).toHaveLength(1);
		expect(steered[0]).toMatchObject({ assignmentId: "lead-1" });
		expect(steered[0]?.text).toContain("用哪个接口？");
		expect(steered[0]?.text).toContain("查找导出接口");
		expect(store.requireSubtask(subtask.id).state).toBe("running");
	});

	it("keeps an unanswered blocked question when another subtask of the task is blocked too", async () => {
		const { host, task, store, steered } = setup();
		store.setTaskLeadAssignment(task.id, "lead-1");
		const first = store.addSubtask({ taskId: task.id, role: "scout" });
		const second = store.addSubtask({ taskId: task.id, role: "worker" });
		await run(createOrchestratorReportTool({ ...host, resolveSubtaskId: () => first.id }), {
			state: "blocked",
			summary: "卡住",
			missing: "decision",
			question: "用哪个接口？",
		});
		await run(createOrchestratorReportTool({ ...host, resolveSubtaskId: () => second.id }), {
			state: "blocked",
			summary: "也卡住",
			missing: "permission",
			question: "能改 CI 吗？",
		});
		const pending = store.openPending();
		expect(pending).toHaveLength(1);
		expect(pending[0]?.question).toContain("用哪个接口？");
		expect(steered).toHaveLength(2);
		expect(steered[1]?.text).toContain("能改 CI 吗？");
		expect(steered[1]?.text).toContain("未能登记");
	});

	it("refuses reviewer evidence that cites no validation of its own attempt", async () => {
		const { store, host, reviewer } = frozenTask([{ claim: "命令可跑", check: "test" }]);
		const verdicts: string[] = [];
		const report = createOrchestratorReportTool({
			...host,
			resolveSubtaskId: () => reviewer.id,
			recordVerdict: (input) => {
				verdicts.push(input.verdict);
			},
		});
		await expect(
			run(report, { state: "ready", summary: "ok", verdict: "passed", evidence: [{ claim: "看过了" }] }),
		).rejects.toThrow(/must cite the validationCallId/);
		await expect(
			run(report, {
				state: "ready",
				summary: "ok",
				verdict: "passed",
				evidence: [{ claim: "跑过", validationCallId: "elsewhere" }],
			}),
		).rejects.toThrow(/not recorded on this review attempt/);
		await expect(
			run(report, {
				state: "ready",
				summary: "ok",
				verdict: "passed",
				evidence: [{ claim: "跑过", validationCallId: "v-fail" }],
			}),
		).rejects.toThrow(/passed verdict needs at least one cited validation/);
		await run(report, {
			state: "ready",
			summary: "ok",
			verdict: "passed",
			evidence: [{ claim: "测试通过", validationCallId: "v-pass" }],
		});
		expect(verdicts).toEqual(["passed"]);
		// A verdict-carrying report defers the settle: the subtask stays running until
		// the verdict registers on the attempt's completion.
		expect(store.requireSubtask(reviewer.id).state).toBe("running");
	});

	it("rejects a conclusive verdict that claims no evidence", async () => {
		const { host, reviewer } = frozenTask([{ claim: "命令可跑", check: "test" }]);
		const verdicts: string[] = [];
		const report = createOrchestratorReportTool({
			...host,
			resolveSubtaskId: () => reviewer.id,
			recordVerdict: (input) => {
				verdicts.push(input.verdict);
			},
		});
		await expect(run(report, { state: "ready", summary: "没发现", verdict: "issues_found" })).rejects.toThrow(
			/conclusive verdict needs at least one evidence claim/,
		);
		await expect(run(report, { state: "ready", summary: "通过", verdict: "passed" })).rejects.toThrow(
			/conclusive verdict needs at least one evidence claim/,
		);
		await run(report, { state: "ready", summary: "还没跑完", verdict: "incomplete" });
		expect(verdicts).toEqual(["incomplete"]);
	});

	it("refuses a child report it cannot attribute", async () => {
		const tool = createOrchestratorReportTool({ store: new TaskStore() });
		await expect(run(tool, { state: "progress", summary: "still working" })).rejects.toThrow(
			/No subtask is bound to this session/,
		);
	});
});

describe("orchestrator_note", () => {
	it("refuses a note over 100 words", async () => {
		const { host, task } = setup();
		const subtask = host.store.addSubtask({ taskId: task.id, role: "worker", ref: "step-1" });
		await expect(
			run(createOrchestratorNoteTool(host), { subtaskId: subtask.id, text: "word ".repeat(101) }),
		).rejects.toThrow("at most 100 words");
	});

	it("steers the agent that runs the subtask and returns its agent id", async () => {
		const { host, task, steered } = setup();
		const created = (await run(createOrchestratorSubtaskCreateTool({ ...host, scopeTaskId: task.id }), {
			role: "scout",
			objective: "查引用点",
		})) as { subtaskId: string };
		const details = (await run(createOrchestratorNoteTool(host), {
			subtaskId: created.subtaskId,
			text: "先把按钮找出来",
		})) as { agentId: string; noted: boolean };
		expect(details).toMatchObject({ agentId: `agent-${created.subtaskId}`, noted: true });
		expect(steered).toEqual([{ assignmentId: `as-${created.subtaskId}`, text: "先把按钮找出来" }]);
	});
});

describe("orchestrator_read", () => {
	it("pages tasks and pending, and refuses an unknown resource", async () => {
		const { host, task, store } = setup();
		store.addPending({
			taskId: task.id,
			category: "acceptance",
			question: "要 CSV 吗？",
			options: [],
			blocking: "task",
		});
		const read = createOrchestratorReadTool(host);
		expect(((await run(read, { resource: "tasks" })) as { total: number }).total).toBe(1);
		const pending = (await run(read, { resource: "pending" })) as { items: { question: string }[] };
		expect(pending.items[0]?.question).toBe("要 CSV 吗？");
		await expect(run(read, { resource: "nonsense" })).rejects.toThrow("Unknown resource");
	});

	it("reads one task with its subtasks and open decision", async () => {
		const { store, task, host } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		const details = (await run(createOrchestratorReadTool(host), { resource: `task/${task.id}` })) as {
			task: { id: string };
			subtasks: { id: string }[];
		};
		expect(details.task.id).toBe(task.id);
		expect(details.subtasks.map((item) => item.id)).toEqual([subtask.id]);
	});

	it("labels subtask rows with their one-line objective", async () => {
		const { store, task, host } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "worker" });
		const read = createOrchestratorReadTool({
			...host,
			subtaskObjective: (id) => (id === subtask.id ? "把按钮文案改成 Save" : undefined),
		});
		const page = (await run(read, { resource: "subtasks" })) as {
			items: { id: string; objective?: string }[];
		};
		expect(page.items[0]).toMatchObject({ id: subtask.id, role: "worker", objective: "把按钮文案改成 Save" });
		const details = (await run(read, { resource: `task/${task.id}` })) as {
			subtasks: { id: string; objective?: string }[];
		};
		expect(details.subtasks[0]).toMatchObject({ id: subtask.id, objective: "把按钮文案改成 Save" });
	});

	it("lists landings in landing order with their next gate, and health facts", async () => {
		const { store, task, host } = setup();
		const early = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		store.updateLanding(early.id, { checkedAt: 5 });
		const late = store.addLanding({ taskId: task.id, worktreeId: "wt-2" });
		store.updateLanding(late.id, { checkedAt: 9, requestedAt: 7 });
		const unchecked = store.addLanding({ taskId: task.id, worktreeId: "wt-3" });
		const read = createOrchestratorReadTool({ ...host, healthFacts: () => [{ kind: "silent" }] });
		const merges = (await run(read, { resource: "merges" })) as {
			items: { landingId: string; nextGate: string }[];
		};
		expect(merges.items.map((item) => [item.landingId, item.nextGate])).toEqual([
			[early.id, "landing_request"],
			[late.id, "landing_land"],
			[unchecked.id, "recheck"],
		]);
		expect(((await run(read, { resource: "health" })) as { items: unknown[] }).items).toEqual([{ kind: "silent" }]);
	});
});

describe("orchestrator_approve and orchestrator_delete", () => {
	it("asks the user to approve a landing's next gate instead of executing", async () => {
		const { store, task, host } = setup();
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		store.updateLanding(landing.id, { checkedAt: 5 });
		// A checked landing needs a dispatched worker or planner as the re-check anchor.
		const worker = store.addSubtask({ taskId: task.id, role: "worker" });
		store.setSubtaskAssignment(worker.id, "as-w");
		const approve = createOrchestratorApproveTool(host);
		const outcome = (await run(approve, { landingId: landing.id })) as { gate: string; pendingId: string };
		expect(outcome.gate).toBe("landing_request");
		const pending = store.openPending().find((item) => item.id === outcome.pendingId);
		expect(pending).toMatchObject({ kind: "landing_request", landingId: landing.id, blocksWhat: ["合入主线"] });
		await expect(run(approve, { landingId: landing.id })).rejects.toThrow(/already waiting/);
		store.answerPending(pending!.id, "批准");
		store.updateLanding(landing.id, { requestedAt: 5 });
		expect(((await run(approve, { landingId: landing.id })) as { gate: string }).gate).toBe("landing_land");
	});

	it("refuses a checked landing's first gate without a dispatched worker or planner anchor", async () => {
		const { store, task, host } = setup();
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		store.updateLanding(landing.id, { checkedAt: 5 });
		const approve = createOrchestratorApproveTool(host);
		await expect(run(approve, { landingId: landing.id })).rejects.toThrow(
			/has no dispatched worker or planner subtask to re-check against/,
		);
		// Refusing must not have raised anything.
		expect(store.openPending()).toHaveLength(0);
		// A reviewer-only dispatch is not an anchor either.
		const reviewer = store.addSubtask({ taskId: task.id, role: "reviewer" });
		store.setSubtaskAssignment(reviewer.id, "as-r");
		await expect(run(approve, { landingId: landing.id })).rejects.toThrow(
			/has no dispatched worker or planner subtask to re-check against/,
		);
		// Once a worker is dispatched the raise goes through.
		const worker = store.addSubtask({ taskId: task.id, role: "worker" });
		store.setSubtaskAssignment(worker.id, "as-w");
		const outcome = (await run(approve, { landingId: landing.id })) as { gate: string };
		expect(outcome.gate).toBe("landing_request");
	});

	it("deletes an abandoned task with its worktree and sub agents, and refuses a live one", async () => {
		const { store, task, host } = setup();
		const deleteTool = createOrchestratorDeleteTool({
			...host,
			removeWorktree: async () => {},
		});
		await expect(run(deleteTool, { node: "task", id: task.id })).rejects.toThrow(/only a done or abandoned task/);
		store.setTaskWorktree(task.id, "wt-1");
		const subtask = store.addSubtask({ taskId: task.id, role: "scout", worktreeId: "wt-1" });
		store.moveSubtask(subtask.id, "running");
		store.moveTask(task.id, "abandoned");
		const removed: string[] = [];
		const stopped: string[] = [];
		await run(
			createOrchestratorDeleteTool({
				store,
				removeWorktree: async (id) => {
					removed.push(id);
				},
				stopSubtask: async (id) => {
					stopped.push(id);
				},
			}),
			{ node: "task", id: task.id },
		);
		expect(removed).toEqual(["wt-1"]);
		expect(stopped).toEqual([subtask.id]);
		expect(() => store.requireTask(task.id)).toThrow(/Unknown task/);
	});

	it("deletes a worktree with the sub agents working in it and keeps the root", async () => {
		const { store, task, host } = setup();
		const subtask = store.addSubtask({ taskId: task.id, role: "scout", worktreeId: "wt-2" });
		const removed: string[] = [];
		const tool = createOrchestratorDeleteTool({
			...host,
			removeWorktree: async (id) => {
				removed.push(id);
			},
		});
		await expect(run(tool, { node: "worktree", id: "root" })).rejects.toThrow(/root worktree/);
		await run(tool, { node: "worktree", id: "wt-2" });
		expect(removed).toEqual(["wt-2"]);
		expect(store.subtasksOf(task.id).map((item) => item.id)).not.toContain(subtask.id);
	});

	it("refuses a worktree deletion before stopping any sub agent working in it", async () => {
		const { store, task } = setup();
		const stopped: string[] = [];
		const removed: string[] = [];
		const checked: Array<{ id: string; stopping: readonly string[] }> = [];
		let refusal: string | undefined = "Refusing to remove a worktree with uncommitted changes: /wt-3";
		const tool = createOrchestratorDeleteTool({
			store,
			stopSubtask: async (id) => {
				stopped.push(id);
			},
			checkWorktreeRemovable: async (id, stopping) => {
				checked.push({ id, stopping });
				if (refusal) throw new Error(refusal);
			},
			removeWorktree: async (id) => {
				removed.push(id);
			},
		});
		// The worktree of an unfinished task goes only with that task.
		store.setTaskWorktree(task.id, "wt-1");
		const worker = store.addSubtask({ taskId: task.id, role: "worker", worktreeId: "wt-1" });
		store.moveSubtask(worker.id, "running");
		await expect(run(tool, { node: "worktree", id: "wt-1" })).rejects.toThrow(/unfinished task/);
		// A worktree with uncommitted changes keeps its running sub agents.
		const other = store.addTask({ requestId: task.requestId, title: "已放弃" });
		store.moveTask(other.id, "abandoned");
		const straggler = store.addSubtask({ taskId: other.id, role: "scout", worktreeId: "wt-3" });
		store.setSubtaskAssignment(straggler.id, "as-straggler");
		store.moveSubtask(straggler.id, "running");
		await expect(run(tool, { node: "worktree", id: "wt-3" })).rejects.toThrow(/uncommitted changes/);
		expect(checked).toEqual([{ id: "wt-3", stopping: ["as-straggler"] }]);
		expect([stopped, removed]).toEqual([[], []]);
		expect(store.requireSubtask(straggler.id).state).toBe("running");
		refusal = undefined;
		await run(tool, { node: "worktree", id: "wt-3" });
		expect([stopped, removed]).toEqual([[straggler.id], ["wt-3"]]);
	});
});

describe("deleting a sub agent row", () => {
	it("removes an agent no subtask owns, routes a subtask's agent through its subtask, and keeps a lead", async () => {
		const { store, task } = setup();
		const removed: string[] = [];
		const host = {
			store,
			removeAgent: async (assignmentId: string) => {
				removed.push(assignmentId);
			},
		};
		expect(await deleteNode(host, { assignmentId: "root-scout" })).toEqual({
			deleted: true,
			assignmentId: "root-scout",
		});
		const subtask = store.addSubtask({ taskId: task.id, role: "scout" });
		store.setSubtaskAssignment(subtask.id, "as-scout");
		expect(await deleteNode(host, { assignmentId: "as-scout" })).toEqual({ deleted: true, subtaskId: subtask.id });
		expect(store.subtasksOf(task.id)).toEqual([]);
		store.setTaskLeadAssignment(task.id, "lead-1");
		await expect(deleteNode(host, { assignmentId: "lead-1" })).rejects.toThrow(/delete the task instead/);
		expect(removed).toEqual(["root-scout", "as-scout"]);
	});
});

describe("orchestrator_propose", () => {
	it("raises a plan decision that reaches the user once the task stops working", async () => {
		const { host, task, store } = setup();
		await run(createOrchestratorProposeTool({ ...host, scopeTaskId: task.id }), {
			summary: "分两步：先改按钮，再改测试",
			plannerPath: "plan.json",
		});
		const open = store.openPending();
		expect(open).toHaveLength(1);
		expect(open[0]).toMatchObject({ kind: "plan", category: "plan", blocksWhat: ["按此计划执行"] });
		expect(attentionNotices(open, [{ taskId: task.id, working: false }])).toMatchObject([
			{ taskId: task.id, blocksWhat: ["按此计划执行"] },
		]);
	});
});
