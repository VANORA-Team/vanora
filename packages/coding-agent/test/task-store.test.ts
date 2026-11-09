import { describe, expect, it } from "vitest";
import { leasesConflict, TaskStore } from "../src/core/task-store.ts";

const expectation = (outcome = "按钮文案改为 Save") => ({
	outcome,
	done: [{ claim: "e2e 通过", check: "test" as const, target: "test/footer.test.ts" }],
	assumptions: ["旧文案测试一并改"],
});

function storeWithTask(lease: string[] = ["src/ui/footer.ts"]) {
	const store = new TaskStore();
	const request = store.addRequest("把按钮文案改成 Save");
	const task = store.addTask({ requestId: request.id, title: "保存按钮文案" });
	return {
		store,
		task,
		ready: store.setExpectation(task.id, expectation(), lease, Date.now(), true),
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

	it("refuses another round once the expectation is confirmed", () => {
		const { store, task } = storeWithTask();
		expect(() => store.setExpectation(task.id, expectation("另一个结果"), ["src/ui/footer.ts"])).toThrow(/frozen/);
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

	it("refuses a sixth unfinished task", () => {
		const store = new TaskStore();
		const request = store.addRequest("批量");
		for (let index = 0; index < 5; index += 1) store.addTask({ requestId: request.id, title: `t${index}` });
		expect(() => store.addTask({ requestId: request.id, title: "t6" })).toThrow("5 tasks are already unfinished");
	});

	it("counts a new attempt when a subtask starts", () => {
		const { store, task } = storeWithTask();
		const subtask = store.addSubtask({ taskId: task.id, role: "worker", ref: "step-2" });
		expect(store.moveSubtask(subtask.id, "running").attempt).toBe(1);
	});

	it("orders open pending items across tasks", () => {
		const { store, task } = storeWithTask();
		store.addPending(
			{ taskId: task.id, category: "plan", question: "step-4 拆分吗", options: [], blocking: "none" },
			1,
		);
		store.addPending(
			{ taskId: task.id, category: "acceptance", question: "done[3] 范围", options: [], blocking: "task" },
			2,
		);
		const answered = store.addPending(
			{ category: "acceptance", question: "全局", options: [], blocking: "global" },
			3,
		);
		store.answerPending(answered.id, "ok");
		expect(store.openPending().map((item) => item.question)).toEqual(["done[3] 范围", "step-4 拆分吗"]);
	});
});
