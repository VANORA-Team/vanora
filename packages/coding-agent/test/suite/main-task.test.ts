import { join } from "node:path";
import { type FauxResponseStep, fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../../src/core/agent-roles.ts";
import {
	abandonResult,
	acceptResult,
	approvePlan,
	MAIN_TASK_ENTRY,
	type MainTask,
	type MainTaskStatus,
	proposePlan,
	readMainTask,
	rejectPlan,
	rejectResult,
	submitResult,
} from "../../src/core/main-task.ts";
import { createOrchestrator, type Orchestrator } from "../../src/core/orchestrator.ts";
import { type CustomEntry, SessionManager } from "../../src/core/session-manager.ts";
import type { AssignmentPacket, TaskRequest } from "../../src/core/task-scheduler.ts";
import { completeAssignmentWithReview, createHarness, getToolResult, type Harness } from "./harness.ts";

const pending = proposePlan(undefined, "Fix parser", "Update parser and verify", { id: "main-1", now: 100 });
const transitions: {
	name: string;
	from: MainTaskStatus;
	to: MainTaskStatus;
	apply: (task: MainTask | undefined) => MainTask;
}[] = [
	{ name: "approvePlan", from: "pending_approval", to: "running", apply: (task) => approvePlan(task, 200) },
	{ name: "rejectPlan", from: "pending_approval", to: "rejected", apply: (task) => rejectPlan(task, 200) },
	{
		name: "submitResult",
		from: "running",
		to: "awaiting_acceptance",
		apply: (task) => submitResult(task, { summary: "implemented", evidence: ["tests passed"] }, 200),
	},
	{ name: "acceptResult", from: "awaiting_acceptance", to: "accepted", apply: (task) => acceptResult(task, 200) },
	{ name: "rejectResult", from: "awaiting_acceptance", to: "running", apply: (task) => rejectResult(task, 200) },
	{ name: "abandonResult", from: "awaiting_acceptance", to: "rejected", apply: (task) => abandonResult(task, 200) },
];

function entry(task: unknown, id = "entry-1"): CustomEntry {
	return {
		type: "custom",
		customType: MAIN_TASK_ENTRY,
		data: task,
		id,
		parentId: null,
		timestamp: "2026-01-01T00:00:00Z",
	};
}

describe("session navigation generation", () => {
	it("changes only on explicit navigation or session identity replacement", () => {
		const manager = SessionManager.inMemory();
		const initial = manager.getNavigationGeneration();
		const anchor = manager.appendCustomEntry("anchor", {});
		manager.appendMessage({ role: "user", content: "ordinary append", timestamp: Date.now() });
		expect(manager.getNavigationGeneration()).toBe(initial);
		manager.branch(anchor);
		expect(manager.getNavigationGeneration()).toBe(initial + 1);
		const branchGeneration = manager.getNavigationGeneration();
		manager.appendCustomEntry("branch.append", {});
		expect(manager.getNavigationGeneration()).toBe(branchGeneration);
		manager.resetLeaf();
		expect(manager.getNavigationGeneration()).toBe(branchGeneration + 1);
		manager.branchWithSummary(null, "new root branch");
		expect(manager.getNavigationGeneration()).toBe(branchGeneration + 2);
		manager.newSession();
		expect(manager.getNavigationGeneration()).toBe(branchGeneration + 3);
	});
});

describe("pure main task transitions", () => {
	it("proposes a plan with caller-supplied identity and timestamps", () => {
		expect(proposePlan(undefined, " Fix parser ", " Check tests ", { id: "main-2", now: 300 })).toEqual({
			id: "main-2",
			goal: "Fix parser",
			plan: "Check tests",
			status: "pending_approval",
			createdAt: 300,
			updatedAt: 300,
		});
	});

	it.each(["off", "accepted", "rejected"] as const)("starts a new main task after %s", (status) => {
		const previous = { ...pending, status };
		expect(proposePlan(previous, "New goal", "New plan", { id: "main-2", now: 300 }).id).toBe("main-2");
		expect(previous.status).toBe(status);
	});

	it.each(["pending_approval", "running", "awaiting_acceptance"] as const)(
		"does not replace an active %s task",
		(status) => {
			expect(() => proposePlan({ ...pending, status }, "New goal", "New plan", { id: "main-2", now: 300 })).toThrow(
				status,
			);
		},
	);

	it.each([
		["", "plan"],
		["goal", "   "],
	])("requires a non-empty goal and plan: %s / %s", (goal, plan) => {
		expect(() => proposePlan(undefined, goal, plan, { id: "main-2", now: 300 })).toThrow("goal and plan");
	});

	it.each(transitions)("$name preserves identity and does not mutate its input", ({ from, to, apply }) => {
		const task: MainTask = {
			...pending,
			status: from,
			planEvidence: ["planner file: .vanora/plans/parser.md"],
			result: { summary: "submitted", evidence: ["tests passed"] },
		};
		const before = structuredClone(task);
		const next = apply(task);
		expect(next).toMatchObject({
			id: pending.id,
			goal: pending.goal,
			plan: pending.plan,
			status: to,
			createdAt: 100,
			updatedAt: 200,
		});
		expect(task).toEqual(before);
		expect(next.planEvidence).toEqual(task.planEvidence);
		next.planEvidence?.push("changed source");
		next.result?.evidence.push("changed snapshot");
		expect(task).toEqual(before);
	});

	it.each(transitions)("$name rejects missing tasks and invalid source states", ({ from, apply }) => {
		expect(() => apply(undefined)).toThrow();
		for (const status of [
			"off",
			"pending_approval",
			"running",
			"awaiting_acceptance",
			"accepted",
			"rejected",
		] as const) {
			if (status !== from) expect(() => apply({ ...pending, status })).toThrow();
		}
	});

	it("requires result evidence and clears the prior result when starting rework", () => {
		const submitted = submitResult(
			approvePlan(pending, 200),
			{ summary: "implemented", evidence: ["tests pass"] },
			300,
		);
		expect(() => submitResult(approvePlan(pending, 200), { summary: "", evidence: [] }, 300)).toThrow("summary");
		const rework = rejectResult(submitted, 400);
		expect(rework).toMatchObject({ id: pending.id, status: "running", createdAt: 100, updatedAt: 400 });
		expect(rework.result).toBeUndefined();
		expect(submitted.result?.evidence).toEqual(["tests pass"]);
	});

	it("abandons to a terminal state instead of reopening rework", () => {
		const submitted = submitResult(
			approvePlan(pending, 200),
			{ summary: "implemented", evidence: ["tests pass"] },
			300,
		);
		expect(abandonResult(submitted, 400)).toMatchObject({ id: pending.id, status: "rejected", updatedAt: 400 });
	});

	it("reads only the last main task entry and returns an isolated snapshot", () => {
		const running = approvePlan(pending, 200);
		const entries = [entry(pending), entry(running, "entry-2"), { ...entry({ ignored: true }), customType: "other" }];
		const task = readMainTask(entries)!;
		expect(task).toEqual(running);
		task.goal = "changed";
		expect(readMainTask(entries)?.goal).toBe(pending.goal);
		expect(readMainTask([])).toBeUndefined();
	});

	it("fails closed on a malformed latest entry rather than reusing an older approval", () => {
		expect(() => readMainTask([entry(approvePlan(pending, 200)), entry({ status: "accepted" })])).toThrow(
			"Invalid persisted main task",
		);
	});
});

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];

afterEach(async () => {
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(
	manager?: SessionManager,
	options: {
		response?: FauxResponseStep;
		resolveWorktree?: (id: string) => Promise<{ id: string; cwd: string } | undefined>;
	} = {},
) {
	const root = await createHarness({ sessionManager: manager });
	harnesses.push(root);
	root.setResponses(Array.from({ length: 30 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
		resolveWorktree: options.resolveWorktree,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			child.setResponses([options.response ?? fauxAssistantMessage("evidence ready")]);
			children.push(child);
			return child.session;
		},
	});
	orchestrators.push(orchestrator);
	return { root, children, scheduler: orchestrator.scheduler };
}

async function runAssignment(
	scheduler: Orchestrator["scheduler"],
	task: string,
	role: AgentRole = "worker",
	request: Partial<TaskRequest> = {},
) {
	const assignment = await createTestAssignment(scheduler, { role, task, ...request });
	await scheduler.sendAssignment(assignment.id);
	await vi.waitFor(() => expect(scheduler.inspect(assignment.id).status).toBe("completed"));
	return scheduler.inspect(assignment.id);
}

function testAssignmentPacket(role: AgentRole, task: string, reviewedAssignmentId?: string): AssignmentPacket {
	switch (role) {
		case "lead":
			return { role: "lead", objective: task };
		case "scout":
			return {
				role,
				question: task,
				targets: ["packages/coding-agent/src"],
				evidenceRequirements: ["report concrete paths and evidence"],
				findingsTopic: task.slice(0, 180),
				deliverable: "persistent_findings_with_concrete_evidence",
			};
		case "planner":
			return {
				role,
				goal: task,
				scope: [task],
				inputs: ["root request"],
				requiredOutputs: ["decision-closed plan"],
			};
		case "worker":
			return {
				role,
				goal: task,
				files: ["packages/coding-agent/src/example.ts"],
				symbols: [],
				instructions: task,
				scope: [task],
				constraints: ["Do not expand the assigned scope"],
				acceptance: [task],
				verification: [{ command: "npm run check", expected: "passes" }],
			};
		case "reviewer":
			return {
				role,
				reviewedAssignmentId: reviewedAssignmentId ?? "",
				target: task,
				scope: [task],
				acceptance: [task],
				evidenceRequirements: ["cite concrete evidence"],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
	}
}

function createTestAssignment(scheduler: Orchestrator["scheduler"], request: TaskRequest) {
	return scheduler.createAssignment({
		...request,
		...(request.role === "worker" && !request.plannerPath && !request.skipPlanningReason
			? { skipPlanningReason: "trivial scheduling assertion" }
			: {}),
		assignmentPacket: request.assignmentPacket ?? testAssignmentPacket(request.role, request.task),
	});
}

/** A persisted worker assignment that a reviewer packet can name as its target. */
async function createReviewTarget(scheduler: Orchestrator["scheduler"]) {
	return createTestAssignment(scheduler, { role: "worker", task: "Implement the reviewed change" });
}

describe("task assignment lifecycle", () => {
	it("creates separate tasks and permits multiple agents", async () => {
		const { scheduler } = await setup();
		const target = await createReviewTarget(scheduler);
		const first = await createTestAssignment(scheduler, {
			role: "scout",
			task: "Inspect parser behavior",
			title: "Parser investigation",
		});
		const second = await createTestAssignment(scheduler, {
			role: "reviewer",
			task: "Inspect parser behavior",
			scope: "Confirm edge cases",
			assignmentPacket: testAssignmentPacket("reviewer", "Inspect parser behavior", target.id),
		});
		expect(first.id).not.toBe(second.id);
		expect(first.agentId).not.toBe(second.agentId);
		expect(scheduler.list().map((assignment) => assignment.id)).toEqual([target.id, first.id, second.id]);
	});

	it("continues feedback on the same assignment and agent", async () => {
		const { scheduler, children } = await setup();
		const assignment = await runAssignment(scheduler, "Implement parser changes");
		const agentId = assignment.agentId;
		children[0]!.appendResponses([fauxAssistantMessage("rework complete")]);
		await scheduler.sendAssignment(assignment.id, "Also handle empty input");
		await vi.waitFor(() => expect(scheduler.inspect(assignment.id).status).toBe("completed"));
		expect(scheduler.inspect(assignment.id)).toMatchObject({ id: assignment.id, agentId, attempt: 2 });
		expect(children).toHaveLength(1);
	});

	it("closes a finished agent while allowing another assignment", async () => {
		const { scheduler, children } = await setup();
		const target = await createReviewTarget(scheduler);
		const assignment = await runAssignment(scheduler, "Implement parser changes", "scout");
		await scheduler.closeAssignment(assignment.id);
		expect(scheduler.inspect(assignment.id).status).toBe("completed");
		expect(scheduler.host.inspect(assignment.agentId!).closed).toBe(true);
		const second = await createTestAssignment(scheduler, {
			role: "reviewer",
			task: "Implement parser changes",
			assignmentPacket: testAssignmentPacket("reviewer", "Implement parser changes", target.id),
		});
		expect(second.agentId).not.toBe(assignment.agentId);
		await scheduler.sendAssignment(second.id);
		await vi.waitFor(() => expect(scheduler.inspect(second.id).status).toBe("completed"));
		// The review target worker is a third child that never runs.
		expect(children).toHaveLength(3);
	});

	it("fails closed for a missing worktree and passes the resolved cwd to child creation", async () => {
		const missing = await setup();
		await expect(
			createTestAssignment(missing.scheduler, {
				role: "worker",
				task: "Work in assigned tree",
				worktreeId: "missing",
			}),
		).rejects.toThrow("Cannot resolve worktree missing");
		expect(missing.children).toHaveLength(0);

		const resolved = await setup(undefined, {
			resolveWorktree: async (id) => (id === "tree-a" ? { id, cwd: "/tmp/worktree-a" } : undefined),
		});
		const assignment = await createTestAssignment(resolved.scheduler, {
			role: "worker",
			task: "Work in assigned tree",
			worktreeId: "tree-a",
		});
		expect(assignment.worktreeId).toBe("tree-a");
		expect(resolved.children[0]?.sessionManager.getCwd()).toBe("/tmp/worktree-a");
	});

	it("reports a worktree in use until its assignment settles", async () => {
		const { scheduler } = await setup(undefined, {
			resolveWorktree: async (id) => (id === "tree-a" ? { id, cwd: "/tmp/worktree-a" } : undefined),
		});
		const assignment = await createTestAssignment(scheduler, {
			role: "worker",
			task: "Use this tree",
			worktreeId: "tree-a",
		});
		expect(scheduler.isWorktreeInUse("tree-a")).toBe(true);
		await scheduler.sendAssignment(assignment.id);
		await vi.waitFor(() => expect(scheduler.inspect(assignment.id).status).toBe("completed"));
		await vi.waitFor(() => expect(scheduler.isWorktreeInUse("tree-a")).toBe(false));
	});
});

describe("main task acceptance", () => {
	it("requires every linked task to have a settled execution and requires summary evidence", async () => {
		const { scheduler } = await setup();
		const main = scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const assignment = await createTestAssignment(scheduler, { role: "worker", task: "Implement parser" });
		expect(assignment.mainTaskId).toBe(main.id);
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["tests passed"] })).toThrow("created");
		await scheduler.sendAssignment(assignment.id);
		await vi.waitFor(() => expect(scheduler.inspect(assignment.id).status).toBe("completed"));
		// Completion alone does not settle the main task: the attempt needs a passing review.
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["tests passed"] })).toThrow(
			"has not been reviewed",
		);
		await completeAssignmentWithReview(scheduler, assignment.id);
		const submitted = scheduler.submitResult({
			summary: "Parser handles empty input",
			evidence: [`assignment: ${assignment.id}`],
		});
		expect(submitted.status).toBe("awaiting_acceptance");
		expect(scheduler.acceptResult()).toMatchObject({ id: main.id, status: "accepted" });
	});

	it("reworks the same agent after user rejection and abandons without reopening writes", async () => {
		const { scheduler, children } = await setup();
		const main = scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const assignment = await runAssignment(scheduler, "Implement parser");
		const agentId = assignment.agentId;
		await completeAssignmentWithReview(scheduler, assignment.id);
		scheduler.submitResult({ summary: "Done", evidence: ["first test run"] });
		const rework = scheduler.rejectResult("Handle empty input");
		expect(rework.task).toMatchObject({ id: main.id, status: "running", result: undefined });
		children[0]!.appendResponses([fauxAssistantMessage("empty input now handled")]);
		await scheduler.sendAssignment(assignment.id, rework.feedback);
		await vi.waitFor(() => expect(scheduler.inspect(assignment.id).status).toBe("completed"));
		expect(scheduler.inspect(assignment.id)).toMatchObject({ id: assignment.id, agentId, attempt: 2 });
		// The rework cleared the first review, so attempt 2 needs its own passing review.
		expect(() => scheduler.submitResult({ summary: "Rework complete", evidence: ["verified"] })).toThrow(
			"has not been reviewed",
		);
		await completeAssignmentWithReview(scheduler, assignment.id);
		scheduler.submitResult({ summary: "Rework complete", evidence: [`assignment: ${assignment.id}`] });
		expect(scheduler.abandonResult()).toMatchObject({ id: main.id, status: "rejected" });
		await expect(scheduler.delegate({ role: "worker", task: "write after abandon" })).rejects.toThrow("拒绝或放弃");
	});

	it("lets a blocked plan dispatch scouts but rejects workers until plan approval", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		await expect(runAssignment(scheduler, "Inspect current parser", "scout")).resolves.toMatchObject({
			status: "completed",
		});
		await expect(createTestAssignment(scheduler, { role: "worker", task: "Change parser" })).rejects.toThrow(
			"方案待用户确认",
		);
		scheduler.rejectPlan();
		await expect(createTestAssignment(scheduler, { role: "worker", task: "Another change" })).rejects.toThrow(
			"拒绝或放弃",
		);
	});

	it("cancels a created assignment by taskId so it does not block main-task submission", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const assignment = await createTestAssignment(scheduler, { role: "worker", task: "Possible follow-up" });
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["verified"] })).toThrow("unsettled");
		expect((await scheduler.cancel(assignment.id)).status).toBe("cancelled");
		expect(scheduler.inspect(assignment.id).status).toBe("cancelled");
		expect(scheduler.submitResult({ summary: "Done", evidence: ["verified"] }).status).toBe("awaiting_acceptance");
	});

	it("persists the planner file path on the main task and separates acceptance from execution", async () => {
		const { scheduler, root } = await setup();
		const path = ".vanora/plans/parser.md";
		const main = scheduler.proposePlan("Fix parser", "# Plan\nRun tests", `planner file: ${path}`);
		expect(main.planEvidence).toEqual([`planner file: ${path}`]);
		scheduler.approvePlan();
		scheduler.submitResult({ summary: "Done", evidence: ["tests passed"] });
		expect(readMainTask(root.sessionManager.getBranch())?.result?.evidence).toEqual(["tests passed"]);
		expect(scheduler.getMainTask()?.status).toBe("awaiting_acceptance");
	});

	it("persists the latest main task and restores without automatically approving or starting work", async () => {
		const directory = await createHarness();
		harnesses.push(directory);
		const original = await setup(SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions")));
		const main = original.scheduler.proposePlan("goal", "plan");
		const manager = SessionManager.inMemory(
			original.root.tempDir,
			undefined,
			structuredClone([original.root.sessionManager.getHeader()!, ...original.root.sessionManager.getEntries()]),
		);
		const restored = await setup(manager);
		expect(restored.scheduler.getMainTask()).toEqual(main);
		expect(restored.children).toHaveLength(0);
		expect(restored.scheduler.getMainTask()?.status).toBe("pending_approval");
	});

	it("exposes task creation, assignment, and submission without exposing user acceptance", async () => {
		const { root, scheduler } = await setup();
		root.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("subagents", {
						action: "create",
						task: "Implement parser",
						role: "worker",
						assignmentPacket: testAssignmentPacket("worker", "Implement parser"),
						skipPlanningReason: "trivial scheduling assertion",
					}),
				],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("assignment created"),
		]);
		await root.session.prompt("create a task");
		expect(getToolResult(root, "subagents").details).toMatchObject({ status: "created" });
		const createdAssignment = getToolResult(root, "subagents").details as { taskId: string };
		const taskId = createdAssignment.taskId;
		expect(createdAssignment).not.toHaveProperty("assignmentId");
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("tasks", { action: "submit", summary: "Done", evidence: ["verified"] })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("cannot submit with an unstarted assignment"),
		]);
		await root.session.prompt("submit early");
		expect(getToolResult(root, "tasks").isError).toBe(true);
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("tasks", { action: "accept" })], { stopReason: "toolUse" }),
			fauxAssistantMessage("acceptance is user-owned"),
		]);
		await root.session.prompt("try to accept");
		expect(getToolResult(root, "tasks").isError).toBe(true);
		expect(scheduler.inspect(taskId).status).toBe("created");
	});

	it("does not publish or apply a transition whose persistence fails", async () => {
		const { scheduler, root } = await setup();
		const main = scheduler.proposePlan("goal", "plan");
		const events = vi.fn();
		scheduler.subscribe(events);
		const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementationOnce(() => {
			throw new Error("storage failed");
		});
		try {
			expect(() => scheduler.approvePlan()).toThrow("storage failed");
			expect(scheduler.getMainTask()).toEqual(main);
			expect(events).not.toHaveBeenCalled();
		} finally {
			storage.mockRestore();
		}
	});
});
