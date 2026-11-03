import { join } from "node:path";
import { type FauxResponseStep, fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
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
import type { ScheduledTask } from "../../src/core/task-scheduler.ts";
import { createHarness, getToolResult, type Harness } from "./harness.ts";

const pending = proposePlan(undefined, "Fix parser", "Update parser and verify", { id: "main-1", now: 100 });
const transitions: {
	name: string;
	from: MainTaskStatus;
	to: MainTaskStatus;
	apply: (task: MainTask | undefined) => MainTask;
}[] = [
	{ name: "approvePlan", from: "pending_approval", to: "running", apply: (task) => approvePlan(task, 200) },
	{ name: "rejectPlan", from: "pending_approval", to: "rejected", apply: (task) => rejectPlan(task, 200) },
	{ name: "submitResult", from: "running", to: "awaiting_acceptance", apply: (task) => submitResult(task, {}, 200) },
	{ name: "acceptResult", from: "awaiting_acceptance", to: "accepted", apply: (task) => acceptResult(task, 200) },
	{ name: "rejectResult", from: "awaiting_acceptance", to: "running", apply: (task) => rejectResult(task, 200) },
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
			planEvidence: ["planner: test plan"],
			result: { evidence: ["test passed"] },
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
		next.result?.evidence?.push("changed snapshot");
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

	it("copies result evidence and returns rework to running on the same main task", () => {
		const result = { summary: "implemented", evidence: ["tests pass"], open: ["review needed"] };
		const submitted = submitResult(approvePlan(pending, 200), result, 300);
		result.evidence.push("caller mutation");
		expect(submitted.result?.evidence).toEqual(["tests pass"]);
		const rework = rejectResult(submitted, 400);
		expect(rework).toMatchObject({ id: pending.id, status: "running", createdAt: 100, updatedAt: 400 });
		expect(rework.result).toEqual(submitted.result);
		expect(submitted.status).toBe("awaiting_acceptance");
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

async function setup(manager?: SessionManager, options: { response?: FauxResponseStep } = {}) {
	const root = await createHarness({ sessionManager: manager });
	harnesses.push(root);
	root.setResponses(Array.from({ length: 30 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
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

async function completed(scheduler: Orchestrator["scheduler"], task: ScheduledTask) {
	await vi.waitFor(() => expect(scheduler.inspect(task.id).status).toBe("reported"));
	const reported = scheduler.inspect(task.id);
	if (reported.request.role === "reviewer") return reported;
	return scheduler.complete(task.id, [`Root reviewed report for task ${task.id}.`]);
}

async function planned(scheduler: Orchestrator["scheduler"]) {
	const task = await scheduler.delegate({ role: "planner", task: "plan the current request", independent: true });
	await completed(scheduler, task);
	await scheduler.root.waitForIdle();
	return scheduler.inspect(task.id);
}

function startRequest(root: Harness, content: string) {
	root.sessionManager.appendMessage({ role: "user", content, timestamp: Date.now() });
	root.session.refreshContext();
}

function plannerBarrier() {
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	const response: FauxResponseStep = async (_context, options) => {
		await new Promise<void>((resolve) => {
			const done = () => {
				options?.signal?.removeEventListener("abort", done);
				resolve();
			};
			if (options?.signal?.aborted) return done();
			options?.signal?.addEventListener("abort", done, { once: true });
			void gate.then(done);
		});
		return fauxAssistantMessage("planner finished");
	};
	return { release, response };
}

describe("planner evidence for the current request", () => {
	it("rejects proposals without a completed planner but leaves direct worker dispatch unchanged", async () => {
		const { scheduler, root } = await setup();
		startRequest(root, "apply the supplied change directly");
		expect(() => scheduler.proposePlan("goal", "plan", undefined, "grill summary")).toThrow("先派 planner");
		expect(scheduler.getMainTask()).toBeUndefined();
		await completed(scheduler, await scheduler.delegate({ role: "worker", task: "apply the supplied change" }));
		await completed(scheduler, await scheduler.delegate({ role: "scout", task: "inspect the result" }));
		expect(() => scheduler.proposePlan("goal", "plan", undefined, "grill summary")).toThrow("先派 planner");
	});

	it("persists the completed current-request planner's output as plan evidence", async () => {
		const { scheduler, root } = await setup();
		startRequest(root, "design the parser change");
		const planner = await planned(scheduler);
		const main = scheduler.proposePlan("parser change", "implement the approach", undefined, "grill summary");
		expect(main.planEvidence).toEqual([`planner: ${planner.result}`, "grill: grill summary"]);
		expect(readMainTask(root.sessionManager.getBranch())?.planEvidence).toEqual(main.planEvidence);
		scheduler.approvePlan();
		scheduler.submitResult();
		expect(scheduler.acceptResult().planEvidence).toEqual(main.planEvidence);
	});

	it("counts a previous request's planner when explicitly continued for the new request", async () => {
		const { scheduler, root, children } = await setup();
		startRequest(root, "previous goal");
		const planner = await planned(scheduler);
		startRequest(root, "different goal");
		expect(() => scheduler.proposePlan("new goal", "new plan", undefined, "grill summary")).toThrow("当前用户请求");
		children
			.find((child) => child.session.sessionId === planner.agentId)!
			.appendResponses([fauxAssistantMessage("updated old plan")]);
		await scheduler.continue(planner.id, "check more details");
		await completed(scheduler, planner);
		expect(scheduler.proposePlan("new goal", "new plan", undefined, "grill summary").planEvidence).toEqual([
			"planner: updated old plan",
			"grill: grill summary",
		]);
	});

	it.each(["queued", "running"] as const)("does not count a %s planner before completion", async (status) => {
		const gate = plannerBarrier();
		const { scheduler, root, children } = await setup(undefined, { response: gate.response });
		startRequest(root, "plan the current goal");
		let blocker: ScheduledTask | undefined;
		if (status === "queued") {
			blocker = await scheduler.delegate({ role: "worker", task: "hold dependency" });
			await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		}
		const planner = await scheduler.delegate({
			role: "planner",
			task: "design the approach",
			...(blocker ? { dependsOn: [blocker.id] } : {}),
		});
		expect(scheduler.inspect(planner.id).status).toBe(status);
		expect(() => scheduler.proposePlan("goal", "plan", undefined, "grill summary")).toThrow("待 planner 完成");
		expect(scheduler.getMainTask()).toBeUndefined();
		gate.release();
		if (blocker) await completed(scheduler, blocker);
		await completed(scheduler, planner);
		expect(scheduler.proposePlan("goal", "plan", undefined, "grill summary").planEvidence).toEqual([
			"planner: planner finished",
			"grill: grill summary",
		]);
	});

	it("excludes a planner created before the latest user message even if it finishes afterward", async () => {
		const gate = plannerBarrier();
		const { scheduler, root, children } = await setup(undefined, { response: gate.response });
		startRequest(root, "old request");
		const planner = await scheduler.delegate({ role: "planner", task: "old investigation" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		startRequest(root, "new request");
		gate.release();
		await completed(scheduler, planner);
		expect(() => scheduler.proposePlan("new request", "plan", undefined, "grill summary")).toThrow("当前用户请求");
	});

	it("ignores completed planner work on an abandoned branch", async () => {
		const { scheduler, root } = await setup();
		startRequest(root, "current goal");
		const beforePlanner = root.sessionManager.getLeafId()!;
		await planned(scheduler);
		root.sessionManager.branch(beforePlanner);
		root.session.refreshContext();
		expect(() => scheduler.proposePlan("goal", "plan", undefined, "grill summary")).toThrow("先派 planner");
	});
});

describe("main task persistence and write gate", () => {
	it("gates writes until approval and acceptance, and continues the same agent after rework", async () => {
		const { scheduler, children, root } = await setup();
		await planned(scheduler);
		const states: MainTaskStatus[] = [];
		scheduler.subscribe((event) => {
			if (event.type === "main_task_changed") states.push(event.task.status);
		});
		expect(scheduler.getMainTask()).toBeUndefined();
		const main = scheduler.proposePlan("Fix parser", "Implement and test", undefined, "grill summary");
		await expect(scheduler.delegate({ role: "worker", task: "implement parser", independent: true })).rejects.toThrow(
			"方案待用户确认",
		);
		expect(children).toHaveLength(1);
		for (const role of ["scout", "planner", "reviewer"] as const) {
			await completed(scheduler, await scheduler.delegate({ role, task: `inspect ${role}`, independent: true }));
		}
		scheduler.approvePlan();
		const work = await scheduler.delegate({ role: "worker", task: "implement parser" });
		await completed(scheduler, work);
		expect(scheduler.getMainTask()?.id).toBe(main.id);
		const agentId = scheduler.inspect(work.id).agentId!;
		scheduler.submitResult({ summary: "done", evidence: ["unit tests pass"], open: ["user review"] });
		await expect(scheduler.delegate({ role: "worker", task: "new changes" })).rejects.toThrow("先验收或返修");
		await expect(scheduler.continue(work.id, "more changes")).rejects.toThrow("先验收或返修");
		await completed(scheduler, await scheduler.delegate({ role: "reviewer", task: "inspect submitted evidence" }));
		await root.session.waitForIdle();
		const calls = [root, ...children].map((child) => child.faux.state.callCount);
		const rework = scheduler.rejectResult("fix empty input");
		expect(rework).toMatchObject({ task: { id: main.id, status: "running" }, feedback: "fix empty input" });
		expect([root, ...children].map((child) => child.faux.state.callCount)).toEqual(calls);
		children.find((child) => child.session.sessionId === agentId)!.appendResponses([fauxAssistantMessage("fixed")]);
		await scheduler.continue(work.id, rework.feedback);
		await completed(scheduler, work);
		expect(scheduler.inspect(work.id)).toMatchObject({ agentId, attempt: 2 });
		scheduler.submitResult();
		expect(scheduler.acceptResult()).toMatchObject({ id: main.id, status: "accepted" });
		await completed(scheduler, await scheduler.delegate({ role: "worker", task: "work after acceptance" }));
		expect(states).toEqual([
			"pending_approval",
			"running",
			"awaiting_acceptance",
			"running",
			"awaiting_acceptance",
			"accepted",
		]);
		expect(scheduler.proposePlan("Next goal", "Next plan", undefined, "grill summary").id).not.toBe(main.id);
	});

	it.each(["pending_approval", "running", "awaiting_acceptance"] as const)(
		"rejects model proposals during an active %s main task",
		async (status) => {
			const { scheduler, root } = await setup();
			await planned(scheduler);
			const main = scheduler.proposePlan("Existing parser goal", "existing plan", undefined, "grill summary");
			if (status !== "pending_approval") scheduler.approvePlan();
			if (status === "awaiting_acceptance") scheduler.submitResult();
			root.setResponses([
				fauxAssistantMessage(
					[
						fauxToolCall("tasks", {
							action: "propose",
							goal: "Competing goal",
							plan: "competing plan",
							grill: "challenged the scope assumption",
						}),
					],
					{ stopReason: "toolUse" },
				),
				fauxAssistantMessage("cannot start another main task"),
			]);
			await root.session.prompt("propose competing work");
			const result = getToolResult(root, "tasks");
			expect(result.isError).toBe(true);
			const text = JSON.stringify(result.content);
			for (const expected of [status, "Existing parser goal", "workspace", "尚未实现"])
				expect(text).toContain(expected);
			expect(scheduler.getMainTask()).toMatchObject({ id: main.id, status, goal: "Existing parser goal" });
			await completed(scheduler, await scheduler.delegate({ role: "scout", task: "independent inspection" }));
		},
	);

	it.each([undefined, "", "   "] as const)("rejects a proposal without a grill summary: %j", async (grill) => {
		const { scheduler } = await setup();
		await planned(scheduler);
		expect(() => scheduler.proposePlan("goal", "plan", undefined, grill)).toThrow("propose requires grill");
		expect(scheduler.getMainTask()).toBeUndefined();
	});

	it("rejects a model proposal without a grill summary", async () => {
		const { root, scheduler } = await setup();
		await planned(scheduler);
		root.setResponses([
			fauxAssistantMessage(
				[fauxToolCall("tasks", { action: "propose", goal: "Fix parser", plan: "Test empty input" })],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("cannot propose without grilling"),
		]);
		await root.session.prompt("propose a plan");
		expect(getToolResult(root, "tasks").isError).toBe(true);
		expect(JSON.stringify(getToolResult(root, "tasks").content)).toContain("propose requires grill");
		expect(scheduler.getMainTask()).toBeUndefined();
	});

	it("records the grill summary in plan evidence for both proposal paths", async () => {
		const { scheduler } = await setup();
		await planned(scheduler);
		expect(scheduler.proposePlan("goal", "plan", undefined, "  challenged scope  ").planEvidence).toEqual([
			"planner: evidence ready",
			"grill: challenged scope",
		]);
		scheduler.rejectPlan();
		expect(scheduler.proposePlan("goal", "plan", "saved plan evidence", "challenged scope").planEvidence).toEqual([
			"saved plan evidence",
			"grill: challenged scope",
		]);
	});

	it("rejects a plan without creating a new main task and permits a later proposal", async () => {
		const { scheduler } = await setup();
		await planned(scheduler);
		const main = scheduler.proposePlan("goal", "plan", undefined, "grill summary");
		expect(scheduler.rejectPlan()).toMatchObject({ id: main.id, status: "rejected" });
		expect(scheduler.proposePlan("revised goal", "new plan", undefined, "grill summary").id).not.toBe(main.id);
	});

	it("uses the current branch rather than a newer approval on an abandoned branch", async () => {
		const { scheduler, root } = await setup();
		await planned(scheduler);
		scheduler.proposePlan("goal", "plan", undefined, "grill summary");
		const beforeApproval = root.sessionManager.getLeafId()!;
		scheduler.approvePlan();
		root.sessionManager.branch(beforeApproval);
		expect(scheduler.getMainTask()?.status).toBe("pending_approval");
		await expect(scheduler.delegate({ role: "worker", task: "must wait" })).rejects.toThrow("方案待用户确认");
	});

	it("restores the latest main task without automatically approving or starting work", async () => {
		const directory = await createHarness();
		harnesses.push(directory);
		const original = await setup(SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions")));
		await planned(original.scheduler);
		const main = original.scheduler.proposePlan("goal", "plan", undefined, "grill summary");
		const manager = SessionManager.inMemory(
			original.root.tempDir,
			undefined,
			structuredClone([original.root.sessionManager.getHeader()!, ...original.root.sessionManager.getEntries()]),
		);
		const restored = await setup(manager);
		expect(restored.scheduler.getMainTask()).toEqual(main);
		expect(restored.children).toHaveLength(1);
		expect(restored.children[0].faux.state.callCount).toBe(0);
		await expect(restored.scheduler.delegate({ role: "worker", task: "must wait" })).rejects.toThrow(
			"方案待用户确认",
		);
		restored.scheduler.approvePlan();
		await completed(restored.scheduler, await restored.scheduler.delegate({ role: "worker", task: "approved work" }));
	});

	it("does not publish or apply a transition whose persistence fails", async () => {
		const { scheduler, root } = await setup();
		await planned(scheduler);
		const main = scheduler.proposePlan("goal", "plan", undefined, "grill summary");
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

	it("isolates returned and event snapshots from persisted state", async () => {
		const { scheduler } = await setup();
		await planned(scheduler);
		scheduler.subscribe((event) => {
			if (event.type === "main_task_changed") event.task.goal = "listener mutation";
		});
		const main = scheduler.proposePlan("original goal", "plan", undefined, "grill summary");
		main.goal = "caller mutation";
		expect(scheduler.getMainTask()?.goal).toBe("original goal");
	});

	it("exposes propose and submit to the model without exposing approval or requiring IDs", async () => {
		const { root, scheduler } = await setup();
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("delegate", { role: "planner", task: "plan parser changes" })], {
				stopReason: "toolUse",
			}),
			async () => {
				await completed(scheduler, scheduler.list().find((task) => task.request.role === "planner")!);
				return fauxAssistantMessage(
					[
						fauxToolCall("tasks", {
							action: "propose",
							goal: "Fix parser",
							plan: "Test empty input",
							grill: "challenged the empty-input assumption",
						}),
					],
					{ stopReason: "toolUse" },
				);
			},
			fauxAssistantMessage("waiting for approval"),
			fauxAssistantMessage("planner report received"),
		]);
		await root.session.prompt("propose a plan");
		expect(getToolResult(root, "tasks")).toMatchObject({ details: { status: "pending_approval" } });
		const id = scheduler.getMainTask()!.id;
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("tasks", { action: "approve" })], { stopReason: "toolUse" }),
			fauxAssistantMessage("cannot self-approve"),
		]);
		await root.session.prompt("try a model-side approval");
		expect(getToolResult(root, "tasks").isError).toBe(true);
		expect(scheduler.getMainTask()?.status).toBe("pending_approval");
		scheduler.approvePlan();
		root.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("tasks", {
						action: "submit",
						summary: "implemented",
						evidence: ["tests pass"],
						open: ["review"],
					}),
				],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("waiting for acceptance"),
		]);
		await root.session.prompt("submit the result");
		expect(getToolResult(root, "tasks")).toMatchObject({
			details: {
				id,
				status: "awaiting_acceptance",
				result: { summary: "implemented", evidence: ["tests pass"], open: ["review"] },
			},
		});
	});
});
