import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { createSchedulerGateway, type RecreatableAssignment } from "../src/core/scheduler-gateway.ts";
import { SessionHost } from "../src/core/session-host.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { type TaskRequest, TaskScheduler } from "../src/core/task-scheduler.ts";
import { createHarness } from "./suite/harness.ts";

const cleanups: Array<() => void | Promise<void>> = [];

afterEach(async () => {
	for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

function recorder(previous?: RecreatableAssignment) {
	const requests: TaskRequest[] = [];
	const sent: { id: string; message?: string }[] = [];
	const cancelled: string[] = [];
	const gateway = createSchedulerGateway(() => ({
		async createAssignment(request: TaskRequest) {
			requests.push(request);
			return { id: `assignment-${requests.length}`, agentId: "agent-1" };
		},
		async sendAssignment(id: string, message?: string) {
			sent.push({ id, ...(message ? { message } : {}) });
		},
		async cancel(id: string) {
			cancelled.push(id);
		},
		inspect(_id: string): RecreatableAssignment {
			return previous ?? { status: "running", request: requests[0]! };
		},
	}));
	return { gateway, requests, sent, cancelled };
}

const workerPacket = {
	role: "worker" as const,
	goal: "把 Submit 改成 Save",
	files: ["src/ui/button.ts"],
	symbols: [],
	instructions: "改按钮文案",
	scope: ["src/ui/button.ts"],
	constraints: [],
	acceptance: ["按钮显示 Save"],
	verification: [{ command: "npm test", expected: "pass" }],
};

describe("scheduler gateway", () => {
	it("passes the packet of a derived contract", async () => {
		const { gateway, requests } = recorder();
		const packet = { role: "scout", question: "where", targets: ["src"] };
		await gateway.createAssignment({ role: "scout", task: "look around", packet });

		expect(requests[0]).toMatchObject({ role: "scout", task: "look around", assignmentPacket: packet });
	});

	it("turns a worker step into a plan-backed request", async () => {
		const { gateway, requests } = recorder();
		await gateway.createAssignment({
			role: "worker",
			task: "step two",
			ref: "step-2",
			plannerPath: "plan.json",
		});

		expect(requests[0]).toMatchObject({ planStepId: "step-2", plannerPath: "plan.json" });
		expect(requests[0].assignmentPacket).toBeUndefined();
	});

	it("lets a worker run without a planner path", async () => {
		const { gateway, requests } = recorder();
		await gateway.createAssignment({ role: "worker", task: "step two", ref: "step-2" });
		expect(requests[0]).toMatchObject({ role: "worker", task: "step two", scope: "step-2" });
	});

	it("passes the task worktree to the scheduler", async () => {
		const { gateway, requests } = recorder();
		await gateway.createAssignment({ role: "scout", task: "look around", worktreeId: "wt-9" });
		expect(requests[0].worktreeId).toBe("wt-9");
	});

	it("starts through the scheduler", async () => {
		const { gateway, sent } = recorder();
		await gateway.sendAssignment("assignment-1");
		expect(sent).toEqual([{ id: "assignment-1" }]);
	});

	it("passes a resume message through the scheduler", async () => {
		const { gateway, sent } = recorder();
		await gateway.sendAssignment("assignment-1", "从步骤 2 继续");
		expect(sent).toEqual([{ id: "assignment-1", message: "从步骤 2 继续" }]);
	});

	it("cancels through the scheduler", async () => {
		const { gateway, cancelled } = recorder();
		await gateway.cancel("assignment-1");
		expect(cancelled).toEqual(["assignment-1"]);
	});

	it("recreates a planner-backed worker from its plan link, leaving the old assignment alone", async () => {
		const { gateway, requests, cancelled } = recorder({
			status: "running",
			request: { role: "worker", task: "step two" },
			worktreeId: "wt-9",
			plannerPath: "plan.json",
			planStepId: "step-2",
			skipPlanningReason: "Planner-backed step",
			assignmentPacket: workerPacket,
		});
		const recreated = await gateway.recreate("live");
		expect(cancelled).toEqual([]);
		expect(recreated).toEqual({ id: "assignment-1", agentId: "agent-1" });
		expect(requests[0]).toEqual({
			role: "worker",
			task: "step two",
			worktreeId: "wt-9",
			plannerPath: "plan.json",
			planStepId: "step-2",
			skipPlanningReason: "Planner-backed step",
		});
	});

	it("reruns a direct-implementation worker as a new agent in the same worktree", async () => {
		const tempDir = mkdtempSync(join(tmpdir(), "scheduler-gateway-"));
		cleanups.push(() => rmSync(tempDir, { recursive: true, force: true }));
		const worktreeCwd = mkdtempSync(join(tmpdir(), "scheduler-gateway-wt-"));
		cleanups.push(() => rmSync(worktreeCwd, { recursive: true, force: true }));
		const root = await createHarness({ sessionManager: SessionManager.create(tempDir, join(tempDir, "sessions")) });
		const host = new SessionHost({
			createSession: async ({ sessionManager }) => {
				const child = await createHarness({ sessionManager });
				cleanups.push(() => child.cleanup());
				return child.session;
			},
		});
		host.attach(root.session);
		cleanups.push(
			() => root.cleanup(),
			() => host.dispose(),
		);
		const scheduler = new TaskScheduler({
			host,
			root: root.session,
			settingsManager: root.settingsManager,
			getWorkerTools: () => [],
			resolveWorktree: async (id) => (id === "wt-9" ? { id, cwd: worktreeCwd } : undefined),
		});
		cleanups.push(() => scheduler.dispose());
		const gateway = createSchedulerGateway(() => scheduler);

		const first = await gateway.createAssignment({
			role: "worker",
			task: "改文案",
			worktreeId: "wt-9",
			packet: workerPacket,
		});
		const second = await gateway.recreate(first.id);

		expect(second.id).not.toBe(first.id);
		expect(second.agentId).toBeDefined();
		expect(second.agentId).not.toBe(first.agentId);
		const rerun = scheduler.inspect(second.id);
		expect(rerun).toMatchObject({ worktreeId: "wt-9", assignmentPacket: workerPacket, status: "created" });
		expect(rerun.skipPlanningReason).toBe(scheduler.inspect(first.id).skipPlanningReason);
		expect(host.inspect(second.agentId!).cwd).toBe(worktreeCwd);
	});
});
