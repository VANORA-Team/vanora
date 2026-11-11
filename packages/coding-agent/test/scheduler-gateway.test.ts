import { describe, expect, it } from "vitest";
import { createSchedulerGateway } from "../src/core/scheduler-gateway.ts";
import type { TaskRequest } from "../src/core/task-scheduler.ts";

function recorder() {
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
		inspect(id: string) {
			return { status: id === "live" ? "running" : "failed", request: requests[0]! };
		},
	}));
	return { gateway, requests, sent, cancelled };
}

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

	it("refuses a worker without a planner path", async () => {
		const { gateway } = recorder();
		await expect(gateway.createAssignment({ role: "worker", task: "step two", ref: "step-2" })).rejects.toThrow(
			/planner path/,
		);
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

	it("recreates a live assignment with the same request after cancelling it", async () => {
		const { gateway, requests, cancelled } = recorder();
		await gateway.createAssignment({ role: "scout", task: "look around", worktreeId: "wt-9" });
		const recreated = await gateway.recreate("live");
		expect(cancelled).toEqual(["live"]);
		expect(recreated).toEqual({ id: "assignment-2", agentId: "agent-1" });
		expect(requests[1]).toEqual(requests[0]);
	});
});
