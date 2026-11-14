import { describe, expect, it } from "vitest";
import { leasesConflict, type StoreOp, TaskStore } from "../src/core/task-store.ts";
import { STORE_ENTRY, STORE_VERSION } from "../src/core/task-store-schema.ts";

const expectation = (outcome = "按钮文案改为 Save") => ({
	outcome,
	done: [{ claim: "e2e 通过", check: "test" as const, target: "test/footer.test.ts" }],
	assumptions: ["旧文案测试一并改"],
});

/** A collector that mimics the session's custom entries, one per committed batch. */
function persisting(storeId: string) {
	const entries: unknown[] = [];
	let seq = 0;
	const persist = (batch: number, ops: readonly StoreOp[]) => {
		seq = batch;
		entries.push({
			type: "custom",
			customType: STORE_ENTRY,
			data: { v: STORE_VERSION, ownerId: storeId, seq: batch, ops: structuredClone(ops) },
		});
	};
	return { entries, persist, lastSeq: () => seq };
}

function storeWithTask(lease: string[] = ["src/ui/footer.ts"]) {
	const store = new TaskStore();
	const request = store.addRequest("把按钮文案改成 Save");
	const task = store.addTask({ requestId: request.id, title: "保存按钮文案" });
	store.setExpectation(task.id, expectation(), lease);
	store.freezeExpectation(task.id);
	return {
		store,
		task,
		ready: store.requireTask(task.id),
	};
}

describe("leases", () => {
	it("treats a shared file as a conflict", () => {
		expect(leasesConflict(["src/a.ts", "src/b.ts"], ["src/b.ts"])).toBe(true);
		expect(leasesConflict(["src/a.ts"], ["src/b.ts"])).toBe(false);
	});
});

describe("TaskStore", () => {
	it("freezes a confirmed expectation", () => {
		const { ready } = storeWithTask();
		expect(ready.expectation?.outcome).toBe("按钮文案改为 Save");
		expect(ready.lease).toEqual(["src/ui/footer.ts"]);
		expect(ready.phase).toBe("ready");
		expect(ready.frozenAt).toBeGreaterThan(0);
	});

	it("refuses to freeze a task without a draft expectation", () => {
		const store = new TaskStore();
		const task = store.addTask({ requestId: store.addRequest("x").id, title: "x" });
		expect(() => store.freezeExpectation(task.id)).toThrow(/no expectation to freeze/);
	});

	it("a task born with an expectation is born frozen and lands in ready", () => {
		const store = new TaskStore();
		const task = store.addTask({
			requestId: store.addRequest("x").id,
			title: "x",
			expectation: expectation(),
			lease: ["src/ui/footer.ts"],
		});
		const born = store.requireTask(task.id);
		expect(born.phase).toBe("ready");
		expect(born.frozenAt).toBeGreaterThan(0);
		expect(born.expectation?.outcome).toBe("按钮文案改为 Save");
		expect(born.lease).toEqual(["src/ui/footer.ts"]);
	});

	it("a born expectation still refuses a lease another task already holds", () => {
		const store = new TaskStore();
		store.addTask({
			requestId: store.addRequest("x").id,
			title: "first",
			expectation: expectation(),
			lease: ["src/ui/footer.ts"],
		});
		expect(() =>
			store.addTask({
				requestId: store.addRequest("y").id,
				title: "second",
				expectation: expectation(),
				lease: ["src/ui/footer.ts"],
			}),
		).toThrow(/Lease conflicts with task/);
		expect(store.allTasks().map((task) => task.title)).toEqual(["first"]);
	});

	it("freezing is idempotent", () => {
		const { store, task, ready } = storeWithTask();
		expect(store.freezeExpectation(task.id, 999)).toBe(ready);
	});

	it("keeps a draft writable until it is confirmed", () => {
		const store = new TaskStore();
		const request = store.addRequest("把按钮文案改成 Save");
		const task = store.addTask({ requestId: request.id, title: "保存按钮文案" });
		const draft = store.setExpectation(task.id, expectation(), ["src/ui/footer.ts"]);
		expect(draft.phase).toBe("drafting");
		expect(draft.frozenAt).toBe(0);
		const amended = store.setExpectation(
			task.id,
			{ ...expectation("按钮文案改为 Save，并补测试"), assumptions: ["旧文案测试一并改"] },
			["src/ui/footer.ts"],
		);
		expect(amended.expectation?.outcome).toContain("并补测试");
		expect(amended.phase).toBe("drafting");
	});

	it("refuses to rewrite a frozen expectation and points at the root's amendment", () => {
		const { store, task } = storeWithTask();
		expect(() => store.setExpectation(task.id, expectation("另一个结果"), ["src/ui/footer.ts"])).toThrow(
			/frozen; changes go through the root's orchestrator_task_amend/,
		);
		expect(store.requireTask(task.id).expectation?.outcome).toBe("按钮文案改为 Save");
	});

	it("refuses a lease another unfinished task already holds", () => {
		const { store } = storeWithTask(["src/shared.ts"]);
		const second = store.addTask({ requestId: store.addRequest("另一件事").id, title: "另一件" });
		expect(() => store.setExpectation(second.id, expectation(), ["src/shared.ts"])).toThrow(
			/Lease conflicts with task/,
		);
	});

	it("refuses an invalid expectation", () => {
		const store = new TaskStore();
		const task = store.addTask({ requestId: store.addRequest("x").id, title: "x" });
		expect(() => store.setExpectation(task.id, { outcome: "", done: [], assumptions: [] }, [])).toThrow(
			/Invalid expectation/,
		);
	});

	it("does not take a slot while drafting, queues a sixth confirmed task on freeze, and orders the queue head", () => {
		const store = new TaskStore();
		const request = store.addRequest("批量");
		for (let index = 0; index < 5; index += 1) {
			const created = store.addTask({ requestId: request.id, title: `t${index}` });
			expect(created.phase).toBe("drafting");
			store.setExpectation(created.id, expectation(`结果 ${index}`), []);
			expect(store.freezeExpectation(created.id).phase).toBe("ready");
		}
		const sixth = store.addTask({ requestId: request.id, title: "t6", priority: 2 }, 40);
		expect(sixth.phase).toBe("drafting");
		store.setExpectation(sixth.id, expectation("结果 6"), []);
		const queued = store.freezeExpectation(sixth.id, 42);
		expect(queued.phase).toBe("queued");
		expect(queued.queuedAt).toBe(42);
		const seventh = store.addTask({ requestId: request.id, title: "t7" }, 41);
		store.setExpectation(seventh.id, expectation("结果 7"), []);
		expect(store.freezeExpectation(seventh.id, 43).phase).toBe("queued");
		// The queue head is the highest priority, then the one that queued earlier.
		expect(store.nextQueued()?.title).toBe("t6");
		// Closing a task releases a slot; the queued head is next.
		store.moveTask(store.allTasks()[0].id, "abandoned");
		expect(store.nextQueued()?.title).toBe("t6");
		store.moveTask(queued.id, "abandoned");
		expect(store.nextQueued()?.title).toBe("t7");
	});

	it("counts a new attempt when a subtask starts", () => {
		const { store, task } = storeWithTask();
		const subtask = store.addSubtask({ taskId: task.id, role: "worker", ref: "step-2" });
		expect(store.moveSubtask(subtask.id, "running").attempt).toBe(1);
	});

	it("moves an active task to integration when its landing registers", () => {
		const { store, task } = storeWithTask();
		store.moveTask(task.id, "active");
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		expect(store.requireTask(task.id).phase).toBe("integrating");
		expect(store.requireTask(task.id).landings).toEqual([landing.id]);
	});

	it("completes a ready task once every done item passes and its branch lands", () => {
		const { store, task } = storeWithTask();
		const landing = store.addLanding({ taskId: task.id, worktreeId: "wt-1" });
		expect(store.requireTask(task.id).phase).toBe("ready");
		store.updateLanding(landing.id, { state: "merged" });
		store.recordDoneResult(task.id, 0, true);
		expect(store.completeIfReady(task.id)?.phase).toBe("done");
	});

	it("orders open pending items across tasks and keeps one open item per task", () => {
		const { store, task } = storeWithTask();
		const second = store.addTask({ requestId: task.requestId, title: "另一件" });
		store.addPending(
			{
				taskId: second.id,
				category: "plan",
				kind: "plan",
				question: "step-4 拆分吗",
				options: [],
				blocking: "none",
			},
			1,
		);
		const delivery = (question: string) => ({
			taskId: task.id,
			category: "acceptance" as const,
			kind: "delivery" as const,
			question,
			options: [],
			blocking: "task" as const,
		});
		store.addPending(delivery("旧交付"), 1);
		// A redraft of the same kind supersedes the open item.
		store.addPending(delivery("交付 v2"), 2);
		// Another kind waits until the open one is answered.
		expect(() =>
			store.addPending({
				taskId: task.id,
				category: "acceptance",
				kind: "question",
				question: "done[3] 范围",
				options: [],
				blocking: "task",
			}),
		).toThrow(/one open question per task/);
		const answered = store.addPending(
			{ category: "acceptance", question: "全局", options: [], blocking: "global" },
			3,
		);
		store.answerPending(answered.id, "ok");
		expect(store.openPending().map((item) => item.question)).toEqual(["交付 v2", "step-4 拆分吗"]);
		expect(store.answeredPending(task.id)).toEqual([]);
		expect(store.answeredPending().map((item) => item.question)).toEqual(["全局"]);
	});

	it("never drops an unanswered question, blocked report or plan for a newer one of its kind", () => {
		const { store, task } = storeWithTask();
		for (const kind of ["question", "blocked", "plan"] as const) {
			const open = store.addPending({
				taskId: task.id,
				category: "acceptance",
				kind,
				question: `第一条 ${kind}`,
				options: [],
				blocking: "task",
			});
			expect(() =>
				store.addPending({
					taskId: task.id,
					category: "acceptance",
					kind,
					question: `第二条 ${kind}`,
					options: [],
					blocking: "task",
				}),
			).toThrow(/one open question per task/);
			expect(store.openPending().map((item) => item.id)).toEqual([open.id]);
			store.answerPending(open.id, "ok");
		}
	});
});

describe("TaskStore persistence", () => {
	it("rebuilds a store from its own entries and keeps allocating fresh ids", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		const request = store.addRequest("把按钮文案改成 Save");
		const task = store.addTask({
			requestId: request.id,
			title: "保存按钮文案",
			context: ["用户确认按钮仍在页脚"],
			scoutFindings: ["src/ui/footer.ts:12 定义按钮"],
		});
		store.setExpectation(task.id, expectation(), ["src/ui/footer.ts"]);
		store.freezeExpectation(task.id);
		store.addSubtask({ taskId: task.id, role: "scout" });
		store.addPending({ taskId: task.id, category: "plan", question: "拆分吗", options: [], blocking: "none" });

		const restored = TaskStore.restore(saved.entries, "root-session");
		const restoredTask = restored.requireTask(task.id);
		expect(restoredTask.frozenAt).toBeGreaterThan(0);
		expect(restoredTask.context).toEqual(["用户确认按钮仍在页脚"]);
		expect(restoredTask.scoutFindings).toEqual(["src/ui/footer.ts:12 定义按钮"]);
		expect(restored.subtasksOf(task.id)).toHaveLength(1);
		expect(restored.openPending()[0]?.question).toBe("拆分吗");
		expect(restored.requestByText("把按钮文案改成 Save").id).toBe(request.id);
		expect(restored.addSubtask({ taskId: task.id, role: "worker" }).id).not.toBe(restored.subtasksOf(task.id)[0]?.id);
	});

	it("skips entries owned by other sessions", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		store.addRequest("我自己的");
		const foreign = persisting("other-session");
		const other = new TaskStore(foreign.persist);
		other.addRequest("别人的");
		const merged = TaskStore.restore([...saved.entries, ...foreign.entries], "root-session");
		expect(merged.allTasks()).toHaveLength(0);
		expect(merged.requestByText("我自己的").id).toBeDefined();
		expect(() => merged.requestByText("别人的")).not.toThrow();
		expect(merged.addRequest("别人的").id).toBeDefined();
	});

	it("keeps the lead assignment unique across a restart", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		const request = store.addRequest("导出功能");
		const task = store.addTask({ requestId: request.id, title: "导出" });
		store.setTaskLeadAssignment(task.id, "lead-as-1");

		const restored = TaskStore.restore(saved.entries, "root-session");
		expect(restored.taskByLeadAssignment("lead-as-1")?.id).toBe(task.id);
		// A second store over the same entries must not mint a second task for this assignment.
		const again = TaskStore.restore(saved.entries, "root-session");
		expect(again.allTasks()).toHaveLength(1);
	});

	it("continues the persisted sequence after a restore", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		const task = store.addTask({ requestId: store.addRequest("x").id, title: "x" });
		const batchesBefore = saved.entries.length;
		const restored = TaskStore.restore(saved.entries, "root-session", saved.persist);
		const next = restored.addTask({
			requestId: restored.requestByText("x").id,
			title: "x2",
		});
		expect(Number.parseInt(next.id.slice(2), 10)).toBeGreaterThan(Number.parseInt(task.id.slice(2), 10));
		expect(saved.lastSeq()).toBe(batchesBefore + 1);
	});

	it("rolls back and refuses later writes when persistence fails", () => {
		const entries: unknown[] = [];
		const store = new TaskStore((seq, ops) => {
			if (seq === 3) throw new Error("disk full");
			entries.push({ type: "custom", customType: STORE_ENTRY, data: { v: STORE_VERSION, ownerId: "s", seq, ops } });
		});
		const request = store.addRequest("好的");
		const task = store.addTask({ requestId: request.id, title: "x" });
		expect(store.requireTask(task.id).id).toBe(task.id);
		expect(() => store.addTask({ requestId: request.id, title: "y" })).toThrow(/persist/);
		expect(() => store.addRequest("more")).toThrow(/storage failed/);
		expect(store.allTasks()).toHaveLength(1);

		// The failed batch was never written; restore from the good entries stays consistent.
		const restored = TaskStore.restore(entries, "s");
		expect(restored.allTasks()).toHaveLength(1);
		expect(() => restored.requireTask(`${task.id.slice(0, 2)}${Number.parseInt(task.id.slice(2), 10) + 1}`)).toThrow(
			/Unknown task/,
		);
	});

	it("answers a restored pending item", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		store.addPending({ category: "acceptance", question: "接受吗", options: [], blocking: "global" });
		const restored = TaskStore.restore(saved.entries, "root-session");
		const item = restored.openPending()[0]!;
		const answered = restored.answerPending(item.id, "是");
		expect(answered.answer).toBe("是");
		expect(answered.answeredAt).toBeGreaterThan(0);
		expect(restored.openPending()).toHaveLength(0);
	});

	it("restores a pending item exactly as it was before its answer", () => {
		const saved = persisting("root-session");
		const store = new TaskStore(saved.persist);
		store.addPending({ category: "acceptance", question: "接受吗", options: [], blocking: "global" });
		const restored = TaskStore.restore(saved.entries, "root-session");
		const item = restored.openPending()[0]!;
		restored.answerPending(item.id, "是");
		expect(restored.openPending()).toHaveLength(0);
		expect(restored.answeredPending().map((entry) => entry.question)).toEqual(["接受吗"]);

		// Routing the answer failed: put the untouched question back so it can be answered again.
		restored.restorePending(item);
		expect(restored.answeredPending()).toEqual([]);
		const reopened = restored.openPending();
		expect(reopened).toHaveLength(1);
		expect(reopened[0]).toEqual(item);
		const reanswered = restored.answerPending(reopened[0]!.id, "否");
		expect(reanswered.answer).toBe("否");
	});
});
