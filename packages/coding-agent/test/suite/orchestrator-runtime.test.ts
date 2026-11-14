import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setImmediate } from "node:timers/promises";
import { getCurrentTools } from "@vanora/ai/utils/transcript";
import { Type } from "typebox";
import { Value } from "typebox/value";
import { type FauxResponseStep, fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../../src/core/agent-roles.ts";
import { AgentSessionRuntime } from "../../src/core/agent-session-runtime.ts";
import { defineTool, type ExtensionAPI } from "../../src/core/extensions/types.ts";
import { createOrchestrator, isOrchestrationEnabled, type Orchestrator } from "../../src/core/orchestrator.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import {
	AGENT_MESSAGE,
	type Assignment,
	type AssignmentPacket,
	AssignmentSchema,
	TASK_ENTRY,
	type TaskRequest,
} from "../../src/core/task-scheduler.ts";
import { createOrchestratorExtension } from "../../src/extensions/orchestrator/index.ts";
import { shouldEnableOrchestration } from "../../src/main.ts";
import { initTheme } from "../../src/modes/interactive/theme/theme.ts";
import {
	createHarness as createHarnessBase,
	createTestUiContext,
	getToolResult,
	type Harness,
	type HarnessOptions,
} from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];
const runtimes: AgentSessionRuntime[] = [];
const projectDirs: string[] = [];

beforeAll(() => initTheme("dark"));

afterEach(async () => {
	for (const runtime of runtimes.splice(0)) await runtime.dispose();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
	for (const directory of projectDirs.splice(0)) rmSync(directory, { recursive: true, force: true });
});

function projectSessionManager(): SessionManager {
	const cwd = mkdtempSync(join(tmpdir(), "pi-orchestrator-project-"));
	projectDirs.push(cwd);
	return SessionManager.inMemory(cwd);
}

function createHarness(options: HarnessOptions = {}): Promise<Harness> {
	return createHarnessBase({
		...options,
		sessionManager: options.sessionManager ?? projectSessionManager(),
	});
}

function runGit(cwd: string, args: string[]): string {
	const result = spawnSync("git", args, {
		cwd,
		encoding: "utf8",
		shell: false,
	});
	if (result.status !== 0) throw new Error(result.stderr || `git ${args[0]} failed`);
	return result.stdout.trim();
}

function getFindingsTool(root: Harness) {
	const tool = root.session.agent.state.tools.find((item) => item.name === "findings");
	if (!tool) throw new Error("Root findings tool is missing");
	return tool;
}

function runFindingsTool(root: Harness, params: Record<string, unknown>) {
	return getFindingsTool(root).execute("test", params as never, undefined, undefined);
}

function testAssignmentPacket(role: AgentRole, task: string, _reviewedAssignmentId?: string): AssignmentPacket {
	switch (role) {
		case "lead":
			return { role: "lead", objective: task };
		case "scout":
			return {
				role,
				question: task,
				targets: ["packages/coding-agent/src"],
				evidenceRequirements: ["report concrete evidence"],
				findingsTopic: task.slice(0, 180),
				deliverable: "persistent_findings_with_concrete_evidence",
			};
		case "planner":
			return {
				role,
				goal: task,
				scope: [task],
				inputs: [`root request: ${task}`],
				requiredOutputs: ["planner_plan with closed steps and blockers"],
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
				target: task,
				scope: [task],
				acceptance: [task],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
	}
}

/** Persist a completed worker snapshot to act as a reviewer packet target without running a child. */
function persistedReviewTarget(root: Harness, id = "review-target"): Assignment {
	const task: Assignment = {
		id,
		ownerId: root.session.sessionId,
		request: { role: "worker", task: "persisted review target" },
		status: "completed",
		attempt: 1,
		message: "persisted review target",
	};
	if (!Value.Check(AssignmentSchema, task)) throw new Error("Persisted review target is not a valid assignment");
	root.sessionManager.appendCustomEntry(TASK_ENTRY, task);
	return task;
}

function withTestPacket(request: TaskRequest): TaskRequest {
	// Direct worker delegations declare why planning is unnecessary so these tests exercise the
	// role plumbing rather than the planning boundary. Planner-linked requests keep planStepId.
	const skipPlanningReason =
		request.skipPlanningReason ??
		(request.role === "worker" && !request.plannerPath && !request.planStepId
			? "trivial scheduling assertion"
			: undefined);
	return {
		...request,
		assignmentPacket: request.assignmentPacket ?? testAssignmentPacket(request.role, request.task),
		...(skipPlanningReason ? { skipPlanningReason } : {}),
	};
}

async function attach(root: Harness, childOutput = "evidence ready") {
	const orchestrator = await createOrchestrator({
		session: root.session,
		createChildSession: async ({ sessionManager, role }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			if (role === "reviewer") {
				// The task reviewer reads the whole cumulative diff and reports a plain-claim verdict.
				child.setResponses([
					fauxAssistantMessage(
						[
							fauxToolCall("orchestrator_report", {
								state: "ready",
								summary: "读完全量 diff，实现与冻结预期一致",
								verdict: "passed",
								scope: ["the whole task"],
								evidence: ["对照冻结预期逐条核对全部通过"],
							}),
						],
						{ stopReason: "toolUse" },
					),
					fauxAssistantMessage("review finished"),
				]);
			} else {
				child.setResponses([fauxAssistantMessage(childOutput)]);
			}
			return child.session;
		},
	});
	withTestPackets(orchestrator);
	orchestrators.push(orchestrator);
	return orchestrator;
}

function withTestPackets(orchestrator: Orchestrator) {
	const delegate = orchestrator.scheduler.delegate.bind(orchestrator.scheduler);
	orchestrator.scheduler.delegate = (request, signal) => delegate(withTestPacket(request), signal);
}

function services(root: Harness) {
	return {
		cwd: root.sessionManager.getCwd(),
		agentDir: root.tempDir,
		settingsManager: root.settingsManager,
		modelRuntime: root.session.modelRuntime,
		resourceLoader: root.session.resourceLoader,
		diagnostics: [],
	};
}

type ToolSession = Harness["session"];

/** Run one orchestration tool on a session and return its single result object. */
async function runTool<T = Record<string, unknown>>(
	session: ToolSession,
	name: string,
	params: Record<string, unknown>,
): Promise<T> {
	const tool = session.getToolDefinition(name);
	if (!tool) throw new Error(`${name} tool is missing`);
	const executed = await tool.execute(name, params as never, undefined, undefined, undefined as never);
	return executed.details as T;
}

describe("orchestration tool selection", () => {
	it("turns interactive orchestration off when the orchestrator task-create tool is filtered out", () => {
		expect(shouldEnableOrchestration("interactive", { tools: ["read"] }, true)).toBe(false);
		expect(
			shouldEnableOrchestration(
				"interactive",
				{
					excludeTools: ["orchestrator_task_create"],
				},
				true,
			),
		).toBe(false);
		expect(shouldEnableOrchestration("interactive", { excludeTools: ["subagents"] }, true)).toBe(true);
		expect(shouldEnableOrchestration("interactive", { noTools: true }, true)).toBe(false);
		expect(shouldEnableOrchestration("interactive", {}, true)).toBe(true);
		expect(shouldEnableOrchestration("interactive", { noBuiltinTools: true }, true)).toBe(true);
		expect(
			shouldEnableOrchestration(
				"interactive",
				{
					tools: ["read", "orchestrator_task_create"],
				},
				true,
			),
		).toBe(true);
		expect(shouldEnableOrchestration("print", {}, true)).toBe(false);
		// `createHarness` builds a session, not a conversation runtime, so it cannot exercise the
		// `main.ts` gate directly. These rows cover the gate as a pure function; S7e covers the
		// plain-host path that consumes it.
		expect(shouldEnableOrchestration("interactive", {}, false)).toBe(false);
		expect(shouldEnableOrchestration("print", {}, false)).toBe(false);
		expect(shouldEnableOrchestration("interactive", { help: true }, true)).toBe(false);
		expect(isOrchestrationEnabled({ tools: ["read"] })).toBe(false);
		expect(isOrchestrationEnabled({ excludeTools: ["orchestrator_task_create"] })).toBe(false);
		expect(isOrchestrationEnabled({ excludeTools: ["tasks"] })).toBe(true);
	});

	it.each([{ allowedToolNames: ["read"] }, { excludedToolNames: ["orchestrator_task_create"] }])(
		"refuses to install orchestration when the session filters tools: %o",
		async (selection) => {
			const root = await createHarness(selection);
			harnesses.push(root);
			await expect(createOrchestrator({ session: root.session })).rejects.toThrow(
				"requires the orchestrator_task_create tool",
			);
			expect(root.session.getActiveToolNames()).not.toContain("orchestrator_task_create");
			expect(root.session.getAllTools().map((tool) => tool.name)).not.toContain("delegate");
		},
	);
});

describe("interactive orchestration bindings", () => {
	it("keeps worktree control at the root and binds assignments to their selected worktree", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-worktree-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const worktreeTool = root.session.getToolDefinition("worktree");
		if (!worktreeTool) throw new Error("Root worktree tool is missing");
		const created = await worktreeTool.execute(
			"create-worktree",
			{ action: "create", name: "Authentication", branch: "agent/auth" },
			undefined,
			undefined,
			undefined as never,
		);
		const worktree = (created.details as { worktree: { id: string; path: string } }).worktree;
		const assignment = await orchestrator.scheduler.createAssignment({
			role: "worker",
			task: "Implement the authentication module",
			worktreeId: worktree.id,
			skipPlanningReason: "trivial scheduling assertion",
			assignmentPacket: testAssignmentPacket("worker", "Implement the authentication module"),
		});
		if (!assignment.agentId) throw new Error("Assignment has no child agent");
		const child = orchestrator.scheduler.host.session(assignment.agentId);
		expect(child.sessionManager.getCwd()).toBe(worktree.path);
		expect(child.getToolDefinition("worktree")).toBeUndefined();
		await expect(
			worktreeTool.execute(
				"remove-active-worktree",
				{ action: "remove", id: worktree.id },
				undefined,
				undefined,
				undefined as never,
			),
		).rejects.toThrow("running agent");
		await orchestrator.scheduler.sendAssignment(assignment.id);
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(assignment.id).status).toBe("completed"));
		await worktreeTool.execute(
			"remove-completed-worktree",
			{ action: "remove", id: worktree.id },
			undefined,
			undefined,
			undefined as never,
		);
		await expect(orchestrator.scheduler.continue(assignment.id, "Continue the same assignment")).rejects.toThrow(
			`Cannot resolve worktree ${worktree.id}`,
		);
		await orchestrator.scheduler.closeAssignment(assignment.id);
	});

	it("installs lead tools after binding, queues past five tasks, and starts the queue head when a slot frees", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-queue-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const results: Array<{ taskId: string; assignmentId?: string }> = [];
		for (let index = 0; index < 6; index++) {
			results.push(
				await runTool(root.session, "orchestrator_task_create", {
					title: `queue task ${index}`,
					request: `queue task ${index}`,
				}),
			);
		}
		for (const started of results) expect(started.assignmentId).toBeDefined();
		const trees = () => orchestrator.taskTrees?.() ?? [];
		expect(trees().map((tree) => tree.phase)).toEqual([
			"drafting",
			"drafting",
			"drafting",
			"drafting",
			"drafting",
			"drafting",
		]);
		for (let index = 0; index < 6; index++) {
			const leadEntry = orchestrator.scheduler.inspect(results[index]!.assignmentId!);
			const leadSession = orchestrator.scheduler.host.session(leadEntry.agentId!);
			const leadHarness = harnesses.find((item) => item.session.sessionId === leadEntry.agentId);
			leadHarness?.appendResponses([fauxAssistantMessage("led"), fauxAssistantMessage("led")]);
			await leadSession.getToolDefinition("orchestrator_expectation")!.execute(
				`draft-${index}`,
				{
					taskId: results[index]!.taskId,
					outcome: `done ${index}`,
					done: [{ claim: `done ${index}`, check: "manual" }],
					assumptions: ["ok"],
				} as never,
				undefined,
				undefined,
				undefined as never,
			);
			const pending = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")!.item;
			await orchestrator.answerPending!(pending.id, "确认");
		}
		expect(trees().map((tree) => tree.phase)).toEqual(["ready", "ready", "ready", "ready", "ready", "queued"]);
		// createAssignment configures the child before the creator knows the assignment id; binding
		// happens afterwards, so the lead tools must be installed by the creator.
		const firstLead = orchestrator.scheduler.inspect(results[0]!.assignmentId!);
		if (!firstLead.agentId) throw new Error("First lead has no child agent");
		const lead = orchestrator.scheduler.host.session(firstLead.agentId);
		for (const name of [
			"orchestrator_read",
			"orchestrator_subtask_create",
			"orchestrator_deliver",
			"orchestrator_expectation",
			"orchestrator_note",
		]) {
			expect(lead.getToolDefinition(name), name).toBeDefined();
			expect(lead.getActiveToolNames(), name).toContain(name);
		}
		// Restoring reconfigures a lead whose binding is already in the store.
		await orchestrator.scheduler.restore();
		expect(lead.getToolDefinition("orchestrator_subtask_create")).toBeDefined();
		// Closing a task frees a slot; the queue head starts with a lead of its own.
		const queuedId = results[5]!.taskId;
		await runTool(root.session, "orchestrator_task_cancel", {
			taskId: results[0]!.taskId,
			reason: "free a slot",
		});
		await vi.waitFor(() => expect(trees().find((tree) => tree.taskId === queuedId)?.phase).toBe("ready"));
		const started = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "queue task 5");
		if (!started?.agentId) throw new Error("Queue head did not start a lead");
		expect(
			orchestrator.scheduler.host.session(started.agentId).getToolDefinition("orchestrator_subtask_create"),
		).toBeDefined();
	});

	it("dispatches a standalone mainline worker on the primary worktree", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const orchestrator = await attach(root);
		const result = await runTool<{ assignmentId: string; state: string }>(root.session, "orchestrator_dispatch", {
			task: "bump the changelog version",
			scope: ["CHANGELOG.md"],
			instructions: "Bump the unreleased version.",
			acceptance: ["the version line moved"],
			verification: [{ command: "node --version", expected: "exit code 0" }],
		});
		// A mainline worker belongs to no task and takes no slot; it works in the primary worktree.
		expect(orchestrator.taskTrees?.() ?? []).toHaveLength(0);
		expect(orchestrator.scheduler.inspect(result.assignmentId).request.role).toBe("worker");
		expect(orchestrator.scheduler.inspect(result.assignmentId).worktreeId).toBeUndefined();
		expect(orchestrator.scheduler.inspect(result.assignmentId).skipPlanningReason).toBe(
			"Direct mainline work the user asked for",
		);
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(result.assignmentId).status).toBe("completed"));
	});

	it("starts a standalone root scout and archives its findings without a task", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const orchestrator = await attach(root, "scout evidence");
		const result = await runTool<{ assignmentId: string; state: string }>(root.session, "orchestrator_scout", {
			question: "inspect the parser",
		});
		// A root scout is not attached to a task, so no task tree appears and no slot is taken.
		expect(orchestrator.taskTrees?.() ?? []).toHaveLength(0);
		expect(orchestrator.scheduler.inspect(result.assignmentId).request.role).toBe("scout");
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(result.assignmentId).status).toBe("completed"));
		const findings = root.session.getToolDefinition("findings");
		if (!findings) throw new Error("Root findings tool is missing");
		const listed = await findings.execute(
			"list-findings",
			{ action: "list" } as never,
			undefined,
			undefined,
			undefined as never,
		);
		const items = (listed.details as { items: Array<{ title: string }> }).items;
		expect(items.some((item) => item.title.includes("Scout report: inspect the parser"))).toBe(true);
	});

	it("hands one standalone root scout's completed conclusion to the task lead", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-seed-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root, "parser.ts:12 holds the entry point");
		const scout = await runTool<{ assignmentId: string }>(root.session, "orchestrator_scout", {
			question: "inspect the parser",
		});
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(scout.assignmentId).status).toBe("completed"));
		const conclusion = orchestrator.scheduler.inspect(scout.assignmentId).result;
		expect(conclusion).toBe("parser.ts:12 holds the entry point");

		const { taskId, assignmentId } = await runTool<{ taskId: string; assignmentId?: string }>(
			root.session,
			"orchestrator_task_create",
			{
				title: "wire the parser",
				request: "wire the parser",
				context: ["the user wants CSV input"],
				scoutFindings: [conclusion],
			},
		);
		if (!assignmentId) throw new Error("Task did not start a lead");
		const standaloneScouts = orchestrator.scheduler
			.list()
			.filter((assignment) => assignment.request.role === "scout");
		expect(standaloneScouts).toHaveLength(1);
		expect(
			orchestrator
				.taskTrees?.()
				.find((tree) => tree.taskId === taskId)
				?.worktrees.flatMap((worktree) => worktree.subtasks)
				.filter((subtask) => subtask.role === "scout"),
		).toEqual([]);
		const taskPage = await runTool<{ task: { context?: string[]; scoutFindings?: string[] } }>(
			root.session,
			"orchestrator_read",
			{ resource: `task/${taskId}` },
		);
		expect(taskPage.task).toMatchObject({
			context: ["the user wants CSV input"],
			scoutFindings: ["parser.ts:12 holds the entry point"],
		});
		const lead = orchestrator.scheduler.inspect(assignmentId);
		expect(lead.request).toMatchObject({
			context: ["the user wants CSV input"],
			scoutFindings: ["parser.ts:12 holds the entry point"],
		});
		expect(lead.assignmentPacket).toMatchObject({
			role: "lead",
			context: ["the user wants CSV input"],
			scoutFindings: ["parser.ts:12 holds the entry point"],
		});
		expect(JSON.parse(lead.message)).toMatchObject({
			context: ["the user wants CSV input"],
			scoutFindings: ["parser.ts:12 holds the entry point"],
		});
	});

	it("freezes a task's expectation only through the user's pending answer", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-freeze-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "wire the parser",
			request: "wire the parser",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = () => orchestrator.taskTrees?.().find((item) => item.taskId === taskId);
		await vi.waitFor(() => expect(tree()?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "wire the parser");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		// The task tree names its own lead, so the sidebar opens the live assignment's session.
		expect(tree()?.leadAssignmentId).toBe(leadAssignment.id);
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		const expectationTool = lead.getToolDefinition("orchestrator_expectation");
		if (!expectationTool) throw new Error("Lead expectation tool is missing");
		// The lead turns twice more while the user amends and then confirms the draft.
		const leadHarness = harnesses.find((child) => child.session.sessionId === leadAssignment.agentId);
		if (!leadHarness) throw new Error("Lead harness was not recorded");
		leadHarness.appendResponses([fauxAssistantMessage("redrafting"), fauxAssistantMessage("dispatching")]);
		const drafted = await expectationTool.execute(
			"draft",
			{
				taskId,
				outcome: "the parser wires CSV input",
				done: [{ claim: "the parser accepts CSV", check: "test" }],
				assumptions: ["CSV comes from stdin"],
			} as never,
			undefined,
			undefined,
			undefined as never,
		);
		// The tool raises the decision and waits; it never freezes on the model's word.
		expect((drafted.details as { frozenAt: number }).frozenAt).toBe(0);
		expect(tree()?.phase).toBe("awaiting_user");
		const pending = orchestrator.pendingItems!()[0]?.item;
		expect(pending).toMatchObject({ kind: "expectation", blocking: "task" });

		// A non-answer goes back to the lead as an amendment request, not a freeze.
		await orchestrator.answerPending!(pending!.id, "改成支持 TSV");
		const amending = () => orchestrator.scheduler.inspect(leadAssignment.id);
		await vi.waitFor(() => expect(amending().inbox?.some((item) => item.text.includes("改成支持 TSV"))).toBe(true));
		// The lead is still running its first attempt, so the answer arrives as a steer.
		expect(amending().attempt).toBe(1);
		expect(tree()?.phase).toBe("awaiting_user");

		// Re-raising the decision and answering 确认 freezes the task and wakes the lead.
		const reRaised = await expectationTool.execute(
			"redraft",
			{
				taskId,
				outcome: "the parser wires CSV or TSV input",
				done: [{ claim: "the parser accepts CSV and TSV", check: "test" }],
				assumptions: ["input comes from stdin"],
			} as never,
			undefined,
			undefined,
			undefined as never,
		);
		expect((reRaised.details as { frozenAt: number }).frozenAt).toBe(0);
		const decision = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!decision) throw new Error("No expectation decision was raised");
		await orchestrator.answerPending!(decision.id, "确认");
		expect(tree()?.phase).toBe("ready");
		expect(orchestrator.pendingItems!()).toHaveLength(0);
		await vi.waitFor(() =>
			expect(
				orchestrator.scheduler
					.inspect(leadAssignment.id)
					.inbox?.some((item) => item.text.includes("确认了预期并已冻结")),
			).toBe(true),
		);
	});

	it("a task born with a confirmed expectation freezes immediately and tells its lead to execute", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-born-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "wire the parser",
			request: "wire the parser",
			expectation: {
				outcome: "the parser wires CSV input",
				done: [{ claim: "the parser accepts CSV", check: "test" }],
				assumptions: ["CSV comes from stdin"],
			},
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = () => orchestrator.taskTrees?.().find((item) => item.taskId === taskId);
		expect(tree()?.phase).toBe("ready");
		// Born frozen: no confirmation decision, no drafting round.
		expect(orchestrator.pendingItems!()).toHaveLength(0);
		const leadAssignment = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "wire the parser");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		expect(tree()?.leadAssignmentId).toBe(leadAssignment.id);
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		expect(lead.getToolDefinition("orchestrator_expectation")).toBeDefined();
		// The frozen instruction rides in the lead's dispatch envelope.
		const envelope = JSON.parse(orchestrator.scheduler.inspect(leadAssignment.id).message) as {
			instruction?: string;
		};
		expect(envelope.instruction).toContain("已被用户确认并冻结，无需再起草或提问");
	});

	it("records the delivery exit only through the user's approval answer", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-deliver-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "wire the parser",
			request: "wire the parser",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = () => orchestrator.taskTrees?.().find((item) => item.taskId === taskId);
		await vi.waitFor(() => expect(tree()?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "wire the parser");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const leadHarness = harnesses.find((child) => child.session.sessionId === leadAssignment.agentId);
		if (!leadHarness) throw new Error("Lead harness was not recorded");
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		const expectationTool = lead.getToolDefinition("orchestrator_expectation");
		if (!expectationTool) throw new Error("Lead expectation tool is missing");
		leadHarness.appendResponses([fauxAssistantMessage("drafting"), fauxAssistantMessage("steered")]);
		await expectationTool.execute(
			"draft",
			{
				taskId,
				outcome: "the parser wires CSV input",
				done: [{ claim: "the parser accepts CSV", check: "manual" }],
				assumptions: ["CSV comes from stdin"],
			} as never,
			undefined,
			undefined,
			undefined as never,
		);
		const expectation = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!expectation) throw new Error("No expectation decision was raised");
		await orchestrator.answerPending!(expectation.id, "确认");
		expect(tree()?.phase).toBe("ready");

		// One reviewer reads the task's whole cumulative diff; its passed verdict is the review of
		// record that deliver requires.
		const reviewed = await runTool<{ assignmentId?: string }>(lead, "orchestrator_subtask_create", {
			role: "reviewer",
			objective: "复查整个任务",
		});
		if (!reviewed.assignmentId) throw new Error("Reviewer dispatch failed");
		// The verdict registers on the reviewer's completion: the subtask settles succeeded only
		// when the review of record landed on the task (a verdict-carrying report holds it running).
		const reviewerSubtaskId = (reviewed as { subtaskId?: string }).subtaskId;
		await vi.waitFor(() => {
			const subtasks = tree()?.worktrees.flatMap((worktree) => worktree.subtasks) ?? [];
			const reviewer = subtasks.find((subtask) => subtask.id === reviewerSubtaskId);
			expect(reviewer, JSON.stringify(subtasks)).toMatchObject({ role: "reviewer", state: "succeeded" });
		});

		// The lead delivers with a conclusion for every expectation item; the tool only raises
		// the decision and never records the exit.
		const deliver = () =>
			runTool<{ deliveryPendingId?: string }>(lead, "orchestrator_deliver", {
				taskId,
				summary: "导出可用",
				done: [{ index: 0, detail: "手工核对过导出界面" }],
			});
		const { deliveryPendingId } = await deliver();
		if (!deliveryPendingId) throw new Error("No delivery decision was raised");
		const decision = orchestrator.pendingItems!().find((entry) => entry.item.kind === "delivery")?.item;
		expect(decision).toMatchObject({ taskId, blocking: "task" });
		expect(decision?.question).toContain("导出可用");
		expect(decision?.question).toContain("pass the parser accepts CSV");

		// A non-answer keeps the task in ready and steers the lead instead of recording an exit.
		// The steer lands as a running-attempt message or a continuation, whichever path the
		// scheduler takes.
		await orchestrator.answerPending!(deliveryPendingId, "导出格式还不对");
		const amending = () => orchestrator.scheduler.inspect(leadAssignment.id);
		await vi.waitFor(() => {
			const record = amending();
			expect(
				record.inbox?.some((item) => item.text.includes("用户没有批准交付")) ||
					record.message?.includes("用户没有批准交付"),
			).toBe(true);
		});
		expect(tree()?.phase).toBe("ready");

		// 批准 records every expectation item as passed, registers one checked landing and
		// moves the task to integrating.
		leadHarness.appendResponses([fauxAssistantMessage("approved")]);
		await deliver();
		const reRaised = orchestrator.pendingItems!().find((entry) => entry.item.kind === "delivery")?.item;
		if (!reRaised) throw new Error("Re-raised delivery decision missing");
		await orchestrator.answerPending!(reRaised.id, "批准");
		// The approval merges by itself: the branch lands and the task completes.
		await vi.waitFor(() => expect(tree()?.phase).toBe("done"));
		expect(orchestrator.pendingItems!().filter((entry) => entry.item.kind === "delivery")).toHaveLength(0);
		const page = await root.session
			.getToolDefinition("orchestrator_read")!
			.execute("page", { resource: `task/${taskId}` } as never, undefined, undefined, undefined as never);
		const taskRecord = (
			page.details as {
				task: {
					doneResults: Array<{ index: number; passed: boolean }>;
					landings: string[];
				};
			}
		).task;
		expect(taskRecord.doneResults).toEqual([expect.objectContaining({ index: 0, passed: true })]);
		expect(taskRecord.landings).toHaveLength(1);
	});

	it("a delivery approval lands the branch on the mainline by itself", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-gates-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		orchestrators.push(orchestrator);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "wire the exporter",
			request: "wire the exporter",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = () => orchestrator.taskTrees?.().find((item) => item.taskId === taskId);
		await vi.waitFor(() => expect(tree()?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "wire the exporter");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const leadHarness = harnesses.find((child) => child.session.sessionId === leadAssignment.agentId);
		if (!leadHarness) throw new Error("Lead harness was not recorded");
		// The approval steers the settled lead to close the task; steady the scripted turn.
		leadHarness.appendResponses([fauxAssistantMessage("closing")]);
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		const expectationTool = lead.getToolDefinition("orchestrator_expectation");
		if (!expectationTool) throw new Error("Lead expectation tool is missing");
		leadHarness.appendResponses([fauxAssistantMessage("drafting"), fauxAssistantMessage("steered")]);
		await expectationTool.execute(
			"draft",
			{
				taskId,
				outcome: "导出可用",
				done: [{ claim: "导出 CSV", check: "manual" }],
				assumptions: ["CSV 来自 stdin"],
			} as never,
			undefined,
			undefined,
			undefined as never,
		);
		const expectation = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!expectation) throw new Error("No expectation decision was raised");
		await orchestrator.answerPending!(expectation.id, "确认");
		await vi.waitFor(() => expect(tree()?.phase).toBe("ready"));

		// The task review comes first: one reviewer, whole cumulative diff, passed verdict.
		const reviewed = await runTool<{ assignmentId?: string }>(lead, "orchestrator_subtask_create", {
			role: "reviewer",
			objective: "复查整个任务",
		});
		if (!reviewed.assignmentId) throw new Error("Reviewer dispatch failed");
		// The verdict registers on the reviewer's completion: the subtask settles succeeded only
		// when the review of record landed on the task (a verdict-carrying report holds it running).
		const reviewerSubtaskId = (reviewed as { subtaskId?: string }).subtaskId;
		await vi.waitFor(() => {
			const subtasks = tree()?.worktrees.flatMap((worktree) => worktree.subtasks) ?? [];
			const reviewer = subtasks.find((subtask) => subtask.id === reviewerSubtaskId);
			expect(reviewer, JSON.stringify(subtasks)).toMatchObject({ role: "reviewer", state: "succeeded" });
		});

		const deliver = () =>
			runTool(lead, "orchestrator_deliver", {
				taskId,
				summary: "导出可用",
				done: [{ index: 0, detail: "手工核对过导出" }],
			});
		await deliver();
		const delivery = orchestrator.pendingItems!().find((entry) => entry.item.kind === "delivery")?.item;
		if (!delivery) throw new Error("No delivery decision was raised");

		// 批准 runs the merge on its own: admit the branch, rebase it onto the mainline, land —
		// no further gates; the task completes and the lead stops.
		await orchestrator.answerPending!(delivery.id, "批准");
		await vi.waitFor(() => expect(tree()?.phase).toBe("done"));
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(leadAssignment.id).status).toBe("cancelled"));
		const { items } = await runTool<{
			items: Array<{ landingId: string; state: string }>;
		}>(root.session, "orchestrator_read", { resource: "merges" });
		// The merged landing left the merge queue.
		expect(items).toHaveLength(0);
		// The mainline now contains the branch's commit.
		const mainSha = runGit(repo, ["rev-parse", "main"]).trim();
		expect(mainSha).not.toBe("");
	});

	it("amends a started task in place: the worker's commit stays on the task branch and the lead redrafts", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-harness-commit-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager }) => {
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				child.setResponses(Array.from({ length: 8 }, () => fauxAssistantMessage("done")));
				return child.session;
			},
		});
		orchestrators.push(orchestrator);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "write notes",
			request: "write notes",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = (id: string) => orchestrator.taskTrees?.().find((item) => item.taskId === id);
		await vi.waitFor(() => expect(tree(taskId)?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler.list().find((item) => item.request.role === "lead");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		await runTool(lead, "orchestrator_expectation", {
			taskId,
			outcome: "notes 存在",
			done: [{ claim: "notes.txt 存在", check: "manual" }],
			assumptions: ["纯文本"],
			lease: ["notes.txt"],
		});
		const expectation = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!expectation) throw new Error("No expectation decision was raised");
		await orchestrator.answerPending!(expectation.id, "确认");
		await vi.waitFor(() => expect(tree(taskId)?.phase).toBe("ready"));

		const worktreeId = tree(taskId)!.worktrees[0]!.worktreeId;
		const worktree = await orchestrator.worktrees!.inspect(worktreeId);
		// What the worker wrote; the faux worker only reports, the harness commits on success.
		writeFileSync(join(worktree.path, "notes.txt"), "notes\n");
		await runTool(lead, "orchestrator_subtask_create", {
			taskId,
			role: "worker",
			objective: "写 notes",
			instructions: "write notes.txt",
			scope: ["notes.txt"],
			acceptance: ["notes.txt exists"],
			verification: [{ command: "cat notes.txt", expected: "notes" }],
		});
		await vi.waitFor(() =>
			expect(runGit(worktree.path, ["log", "-1", "--format=%s"])).toBe("feat(task): write notes — 写 notes"),
		);
		expect(runGit(worktree.path, ["status", "--porcelain"])).toBe("");
		const amendedHead = runGit(worktree.path, ["rev-parse", "HEAD"]);

		const amended = await runTool<{ taskId: string; phase: string }>(root.session, "orchestrator_task_amend", {
			taskId,
			text: "notes 改成两行",
		});
		// The task keeps its identity, lead and worktree: the worker's commit stays on the task
		// branch and the lead re-enters the expectation round with the amendment.
		expect(amended).toMatchObject({ taskId, phase: "drafting" });
		expect(orchestrator.taskTrees?.()).toHaveLength(1);
		const amendedWorktree = await orchestrator.worktrees!.inspect(tree(taskId)!.worktrees[0]!.worktreeId);
		expect(amendedWorktree.head).toBe(amendedHead);
	});

	it("deletes an abandoned task whose worker is still stopping once that run has ended", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-delete-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		let workerStarted = false;
		// The worker's model call stays in flight until the test lets it end, abort or not: the
		// window between "asked to stop" and "stopped" is held open on purpose.
		const runEnd = Promise.withResolvers<void>();
		const untilReleased: FauxResponseStep = async () => {
			workerStarted = true;
			await runEnd.promise;
			return fauxAssistantMessage("stopped");
		};
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager, role }) => {
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				child.setResponses(
					role === "worker" ? [untilReleased] : Array.from({ length: 8 }, () => fauxAssistantMessage("done")),
				);
				return child.session;
			},
		});
		orchestrators.push(orchestrator);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "write notes",
			request: "write notes",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = (id: string) => orchestrator.taskTrees?.().find((item) => item.taskId === id);
		await vi.waitFor(() => expect(tree(taskId)?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler.list().find((item) => item.request.role === "lead");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		await runTool(lead, "orchestrator_expectation", {
			taskId,
			outcome: "notes 存在",
			done: [{ claim: "notes.txt 存在", check: "manual" }],
			assumptions: ["纯文本"],
			lease: ["notes.txt"],
		});
		const expectation = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!expectation) throw new Error("No expectation decision was raised");
		await orchestrator.answerPending!(expectation.id, "确认");
		await vi.waitFor(() => expect(tree(taskId)?.phase).toBe("ready"));
		const worktreeId = tree(taskId)!.worktrees[0]!.worktreeId;
		await runTool(lead, "orchestrator_subtask_create", {
			taskId,
			role: "worker",
			objective: "写 notes",
			instructions: "write notes.txt",
			scope: ["notes.txt"],
			acceptance: ["notes.txt exists"],
			verification: [{ command: "cat notes.txt", expected: "notes" }],
		});
		await vi.waitFor(() => expect(workerStarted).toBe(true));

		// Cancelling returns before the worker's run has ended; deleting right after must wait for it.
		await runTool(root.session, "orchestrator_task_cancel", {
			taskId,
			reason: "用户不要了",
		});
		expect(orchestrator.scheduler.isWorktreeInUse(worktreeId)).toBe(true);
		let outcome: string | undefined;
		const deleting = orchestrator.deleteNode({ taskId }).then(
			(value) => {
				outcome = "deleted";
				return value;
			},
			(error: unknown) => {
				outcome = error instanceof Error ? error.message : String(error);
				throw error;
			},
		);
		// The deletion neither fails on the still-running worker nor finishes while it runs.
		for (let tick = 0; tick < 20; tick++) await setImmediate();
		expect(outcome).toBeUndefined();
		runEnd.resolve();
		await expect(deleting).resolves.toEqual({ deleted: true, taskId });
		expect(orchestrator.scheduler.isWorktreeInUse(worktreeId)).toBe(false);
		expect(runGit(repo, ["worktree", "list", "--porcelain"])).not.toContain("worktrees");
	});

	it("asks for the project's capture before the first visual draft and writes the answer to project settings", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-capture-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "AGENTS.md"), "capture: tui\n");
		runGit(repo, ["add", "AGENTS.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root, "drafted");
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "save button",
			request: "save button",
		});
		if (!taskId) throw new Error("Task was not created");
		const leadAssignment = orchestrator.scheduler.list().find((item) => item.request.role === "lead");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		const draftExpectation = () =>
			runTool<{ asked: string }>(lead, "orchestrator_expectation", {
				taskId,
				outcome: "按钮叫 Save",
				done: [{ claim: "按钮文案", check: "manual" }],
				assumptions: ["只改文案"],
				visuals: [
					{
						claim: "保存按钮",
						form: "ascii",
						sourceQuote: "save button",
						draft: "[ Save ]",
					},
				],
			});
		expect((await draftExpectation()).asked).toBe("capture");
		const question = orchestrator.pendingItems!().find((entry) => entry.item.blocksWhat?.includes("界面确认"))?.item;
		expect(question?.options[0]).toMatchObject({
			id: "agents-md",
			label: "tui",
		});
		await orchestrator.answerPending!(question!.id, "确认");
		expect(root.settingsManager.getOrchestrationCapture()).toMatchObject({
			mode: "tui",
			source: "agents-md",
		});
		await vi.waitFor(() => {
			const record = orchestrator.scheduler.inspect(leadAssignment.id);
			expect(
				record.inbox?.some((item) => item.text.includes("界面采集方式：tui")) ||
					record.message?.includes("界面采集方式：tui"),
			).toBe(true);
		});
		expect((await draftExpectation()).asked).toBe("confirmation");
		const confirmation = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		expect(confirmation?.question).toContain("采集：tui");
		expect(confirmation?.question).toContain(".vanora/scratch/");
		await orchestrator.dispose();
		orchestrators.splice(orchestrators.indexOf(orchestrator), 1);
		expect(existsSync(join(repo, ".vanora", "scratch", root.session.sessionId))).toBe(false);
	});

	it("starts two distinct queue heads when two tasks are cancelled in one command", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-queue-race-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const results: Array<{ taskId: string; assignmentId?: string }> = [];
		for (let index = 0; index < 7; index++) {
			results.push(
				await runTool(root.session, "orchestrator_task_create", {
					title: `race task ${index}`,
					request: `race task ${index}`,
				}),
			);
		}
		expect(results.every((started) => started.assignmentId)).toBe(true);
		const trees = () => orchestrator.taskTrees?.() ?? [];
		// Freeze the first five expectations to fill the five execution slots; the rest queue on freeze.
		for (let index = 0; index < 5; index++) {
			const leadAssignmentId = results[index]!.assignmentId!;
			harnesses
				.find((item) => item.session.sessionId === orchestrator.scheduler.inspect(leadAssignmentId).agentId)
				?.appendResponses([fauxAssistantMessage("led"), fauxAssistantMessage("led")]);
			const leadSession = orchestrator.scheduler.host.session(
				orchestrator.scheduler.inspect(leadAssignmentId).agentId!,
			);
			await leadSession.getToolDefinition("orchestrator_expectation")!.execute(
				`draft-${index}`,
				{
					taskId: results[index]!.taskId,
					outcome: `race ${index} done`,
					done: [{ claim: `race ${index} done`, check: "manual" }],
					assumptions: ["ok"],
				} as never,
				undefined,
				undefined,
				undefined as never,
			);
			const pending = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")!.item;
			await orchestrator.answerPending!(pending.id, "确认");
		}
		expect(trees().find((tree) => tree.taskId === results[5]!.taskId)?.phase).toBe("drafting");
		expect(trees().find((tree) => tree.taskId === results[6]!.taskId)?.phase).toBe("drafting");
		// Freeze the last two expectations too; with all 5 slots full, both queue.
		for (const index of [5, 6]) {
			const leadAssignmentId = results[index]!.assignmentId!;
			harnesses
				.find((item) => item.session.sessionId === orchestrator.scheduler.inspect(leadAssignmentId).agentId)
				?.appendResponses([fauxAssistantMessage("led"), fauxAssistantMessage("led")]);
			const leadSession = orchestrator.scheduler.host.session(
				orchestrator.scheduler.inspect(leadAssignmentId).agentId!,
			);
			await leadSession.getToolDefinition("orchestrator_expectation")!.execute(
				`draft-${index}`,
				{
					taskId: results[index]!.taskId,
					outcome: `race ${index} done`,
					done: [{ claim: `race ${index} done`, check: "manual" }],
					assumptions: ["ok"],
				} as never,
				undefined,
				undefined,
				undefined as never,
			);
			const pending = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")!.item;
			await orchestrator.answerPending!(pending.id, "确认");
		}
		expect(trees().find((tree) => tree.taskId === results[5]!.taskId)?.phase).toBe("queued");
		expect(trees().find((tree) => tree.taskId === results[6]!.taskId)?.phase).toBe("queued");
		// Two closes run concurrently; each must start its own head.
		await Promise.all(
			[results[0]!.taskId, results[1]!.taskId].map((taskId) =>
				runTool(root.session, "orchestrator_task_cancel", {
					taskId,
					reason: "free a slot",
				}),
			),
		);
		await vi.waitFor(() => {
			expect(trees().find((tree) => tree.taskId === results[5]!.taskId)?.phase).toBe("ready");
			expect(trees().find((tree) => tree.taskId === results[6]!.taskId)?.phase).toBe("ready");
		});
	});

	it("keeps a cancelled task out of the task tree and restores it on resume", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-restore-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		const orchestrator = await attach(root);
		const created = await runTool<{ taskId: string; assignmentId?: string }>(
			root.session,
			"orchestrator_task_create",
			{ title: "to cancel", request: "to cancel" },
		);
		await runTool(root.session, "orchestrator_task_cancel", { taskId: created.taskId, reason: "不要了" });
		// A cancelled task is gone from the user's view; the root still sees it as restorable.
		await vi.waitFor(() =>
			expect(orchestrator.taskTrees?.().some((tree) => tree.taskId === created.taskId)).toBe(false),
		);
		expect(orchestrator.abandonedTasks?.().map((task) => task.taskId)).toContain(created.taskId);
		// Taking it back restores it to drafting and reopens its lead.
		if (created.assignmentId) {
			harnesses
				.find((item) => item.session.sessionId === orchestrator.scheduler.inspect(created.assignmentId!).agentId)
				?.appendResponses([fauxAssistantMessage("led")]);
		}
		const resumed = await runTool<{ phase: string; restored: boolean }>(root.session, "orchestrator_task_resume", {
			taskId: created.taskId,
			message: "重新开始",
		});
		expect(resumed).toMatchObject({ phase: "drafting", restored: true });
		await vi.waitFor(() =>
			expect(orchestrator.taskTrees?.().some((tree) => tree.taskId === created.taskId)).toBe(true),
		);
		expect(orchestrator.abandonedTasks?.().map((task) => task.taskId)).not.toContain(created.taskId);
	});

	it("gives the root no plain subagent container: every delegation goes through orchestration", async () => {
		let orchestrator: Orchestrator | undefined;
		const root = await createHarness({
			extensionFactories: [createOrchestratorExtension(() => orchestrator)],
		});
		harnesses.push(root);
		orchestrator = await attach(root);
		const ui = createTestUiContext({
			setWidget: vi.fn(),
			setStatus: vi.fn(),
			confirm: vi.fn(),
			select: vi.fn(),
		});
		await root.session.bindExtensions({ mode: "tui", uiContext: ui });
		root.setResponses([fauxAssistantMessage("orchestrated")]);
		await root.session.prompt("fix the parser");
		expect(root.session.getToolDefinition("subagents")).toBeUndefined();
		expect(root.session.getActiveToolNames()).not.toContain("subagents");
		expect(orchestrator!.scheduler.host.list(root.session.sessionId)).toHaveLength(0);
		const sections = root.session.messages
			.flatMap((message) => (message.role === "system" ? [message.sections?.orchestration ?? ""] : []))
			.join("\n");
		expect(sections).toContain("user-facing orchestrator");
		expect(sections).toContain("Use ask to clarify the request with the user");
		expect(sections).toContain("start ONE standalone root scout with orchestrator_scout");
		expect(sections).toContain("wait for its completed report");
		expect(sections).toContain("inspect its findings artifact if the notification is truncated");
		expect(sections).toContain("completed scout conclusions as scoutFindings");
		expect(sections).toContain("reuse its conclusions across the resulting tasks");
		expect(sections).toContain("Create each task with orchestrator_task_create");
		expect(sections).toContain("an explicit title, the user's own words as request, user-confirmed facts as context");
		expect(sections).toContain("Arbitrate across tasks yourself");
		expect(sections).toContain("A delivery approval merges the branch by itself");
		expect(sections).toContain("orchestrator_task_resume or orchestrator_subtask_resume");
		expect(root.session.getToolDefinition("delegate")).toBeUndefined();
		expect(root.session.getActiveToolNames()).toContain("child_observe");
		expect(root.session.getActiveToolNames()).toContain("orchestrator_read");
		expect(root.session.getActiveToolNames()).toContain("orchestrator_task_create");
		expect(root.session.getActiveToolNames()).not.toContain("orchestrator_expectation");
		expect(root.session.getActiveToolNames()).not.toContain("tasks");
		expect(root.session.getActiveToolNames()).not.toContain("create_goal");
		expect(root.session.getActiveToolNames()).not.toContain("subagents");
		expect(root.session.getActiveToolNames()).toContain("findings");
		expect(root.session.getActiveToolNames()).toContain("planner_plan");
	});

	it("pre-registers role tools in the strict allowlist and activates only reviewer validation", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const orchestrator = await attach(root);
		for (const role of ["scout", "planner", "worker", "reviewer"] as const) {
			// A direct worker declares why planning is unnecessary; a reviewer names a persisted target.
			const target = role === "reviewer" ? persistedReviewTarget(root) : undefined;
			const task = await orchestrator.scheduler.delegate({
				role,
				task: `check ${role} capabilities`,
				...(role === "worker" ? { skipPlanningReason: "trivial capability assertion" } : {}),
				...(target
					? {
							assignmentPacket: testAssignmentPacket(role, `check ${role} capabilities`, target.id),
						}
					: {}),
			});
			await vi.waitFor(() => expect(orchestrator.scheduler.inspect(task.id).status).toBe("completed"));
			const agentId = orchestrator.scheduler.inspect(task.id).agentId;
			if (!agentId) throw new Error("Task did not create a child agent");
			const child = orchestrator.scheduler.host.session(agentId);
			const active = child.getActiveToolNames();
			expect(active).toContain("findings");
			expect(active).toContain("planner_plan");
			expect(active.includes("validation"), `${role}: ${active.join(",")}`).toBe(role === "reviewer");
			if (role === "reviewer") expect(active).not.toContain("bash");
			const observe = root.session.getToolDefinition("child_observe");
			if (!observe) throw new Error("child_observe tool is missing");
			const inspected = await observe.execute(
				`inspect-${role}`,
				{ action: "inspect", assignmentId: task.id },
				undefined,
				undefined,
				undefined as never,
			);
			const capabilities = (
				inspected.details as {
					capabilities: {
						rolePolicy: {
							allowedToolNames: string[];
							actionRules: Array<{
								toolName: string;
								allowedActions: string[];
							}>;
						};
						expectedRoleToolsAreAvailabilityGuarantee: false;
						attemptState: string;
					};
				}
			).capabilities;
			expect(capabilities.rolePolicy.allowedToolNames.includes("validation")).toBe(role === "reviewer");
			expect(
				capabilities.rolePolicy.actionRules
					.find((rule) => rule.toolName === "findings")
					?.allowedActions.includes("write"),
			).toBe(role === "scout");
			expect(
				capabilities.rolePolicy.actionRules
					.find((rule) => rule.toolName === "planner_plan")
					?.allowedActions.includes("write"),
			).toBe(role === "planner");
			expect(capabilities.expectedRoleToolsAreAvailabilityGuarantee).toBe(false);
			expect(capabilities.attemptState).toBe("inactive_attempt");
		}
	});

	it("reports future worker capabilities only from current root-side metadata", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const orchestrator = await attach(root);
		const observe = root.session.getToolDefinition("child_observe");
		if (!observe) throw new Error("child_observe tool is missing");
		const result = await observe.execute(
			"prospective-worker",
			{ action: "inspect", prospectiveWorker: true },
			undefined,
			undefined,
			undefined as never,
		);
		expect(result.details).toMatchObject({
			capabilities: {
				subject: "new_worker",
				metadataSource: "live",
				metadataScope: "root_candidates",
				attemptState: "not_created",
				logicalActiveNames: null,
				nestedCallableNames: null,
				lastRequestDeclaredNames: null,
				expectedRoleToolsAreAvailabilityGuarantee: false,
				perCallAuthorizationRequired: true,
			},
		});
		const detail = await observe.execute(
			"prospective-write-schema",
			{ action: "inspect", prospectiveWorker: true, toolName: "write" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(detail.details).toMatchObject({
			capabilities: {
				tools: [{ name: "write", parameters: { type: "object" } }],
				requestedToolName: "write",
			},
		});
		expect(orchestrator.scheduler.list()).toEqual([]);
	});

	it("separates child registry, active, callable, recorded, and provider tool declarations", async () => {
		const capabilityExtension = (pi: ExtensionAPI) => {
			for (const tool of [
				{ name: "hidden_capability", exposure: "hidden" as const },
				{ name: "model_only_capability", exposure: "model-only" as const },
				{ name: "inactive_codemode", exposure: "codemode" as const },
				{ name: "inactive_deferred", exposure: "deferred" as const },
				{ name: "prepared_hidden", exposure: "direct" as const },
			]) {
				pi.registerTool({
					name: tool.name,
					label: tool.name,
					description: `Metadata for ${tool.name}`,
					parameters: Type.Object({}),
					exposure: tool.exposure,
					...(tool.name === "prepared_hidden"
						? {
								prepareLoadout: () => ({
									hiddenDeclarations: ["prepared_hidden"],
								}),
							}
						: {}),
					execute: async () => ({
						content: [{ type: "text", text: "unused" }],
						details: {},
					}),
				});
			}
		};
		const root = await createHarness({
			extensionFactories: [capabilityExtension],
		});
		harnesses.push(root);
		let childHarness: Harness | undefined;
		let actualProviderDeclarations: string[] = [];
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager }) => {
				const child = await createHarness({
					sessionManager,
					extensionFactories: [capabilityExtension],
				});
				childHarness = child;
				harnesses.push(child);
				child.setResponses([
					async (context) => {
						actualProviderDeclarations = getCurrentTools(context.messages).map((tool) => tool.name);
						return fauxAssistantMessage("capabilities checked");
					},
				]);
				return child.session;
			},
		});
		withTestPackets(orchestrator);
		orchestrators.push(orchestrator);
		const task = await orchestrator.scheduler.delegate({
			role: "worker",
			task: "check runtime tool metadata",
			skipPlanningReason: "trivial capability assertion",
		});
		await vi.waitFor(() =>
			expect(
				orchestrator.scheduler.inspect(task.id),
				JSON.stringify(orchestrator.scheduler.inspect(task.id)),
			).toMatchObject({
				status: "completed",
			}),
		);
		const observe = root.session.getToolDefinition("child_observe");
		if (!observe) throw new Error("child_observe tool is missing");
		const result = await observe.execute(
			"live-tool-capabilities",
			{ action: "inspect", assignmentId: task.id },
			undefined,
			undefined,
			undefined as never,
		);
		const capabilities = (
			result.details as {
				capabilities: {
					tools: Array<{ name: string; exposure?: string }>;
					logicalActiveNames: string[];
					nestedCallableNames: string[];
					lastRequestDeclaredNames: string[] | null;
				};
			}
		).capabilities;
		const registryNames = capabilities.tools.map((tool) => tool.name);
		expect(registryNames).toContain("inactive_codemode");
		expect(registryNames).toContain("inactive_deferred");
		expect(registryNames).toContain("model_only_capability");
		expect(registryNames).not.toContain("hidden_capability");
		expect(capabilities.logicalActiveNames).toContain("model_only_capability");
		expect(capabilities.logicalActiveNames).toContain("prepared_hidden");
		expect(capabilities.nestedCallableNames).toContain("inactive_codemode");
		expect(capabilities.nestedCallableNames).toContain("inactive_deferred");
		expect(capabilities.nestedCallableNames).not.toContain("model_only_capability");
		expect(capabilities.nestedCallableNames).not.toContain("hidden_capability");
		expect(actualProviderDeclarations).not.toContain("prepared_hidden");
		// This is the recorded transcript declaration snapshot, not a reconstruction of prepareLoadout's provider projection.
		expect(capabilities.lastRequestDeclaredNames).toContain("prepared_hidden");
		expect(childHarness).toBeDefined();
	});

	it("keeps default SDK host tools authoritative across extension name collisions and reload", async () => {
		const root = await createHarness();
		harnesses.push(root);
		let collisionExecutions = 0;
		const collidingExtension = (pi: ExtensionAPI) => {
			for (const name of ["orchestrator_report", "findings", "planner_plan", "validation"]) {
				pi.registerTool({
					name,
					label: "Colliding extension tool",
					description: "Must never replace a host-owned tool.",
					parameters: Type.Object({}),
					execute: async () => {
						collisionExecutions++;
						return {
							content: [{ type: "text", text: "collision implementation ran" }],
							details: { collision: true },
						};
					},
				});
			}
		};
		const orchestrator = await createOrchestrator({
			session: root.session,
			agentDir: join(root.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noPromptTemplates: true,
				noThemes: true,
				noContextFiles: true,
				disabledBuiltinExtensions: ["mcp"],
				extensionFactories: [collidingExtension],
			},
		});
		withTestPackets(orchestrator);
		orchestrators.push(orchestrator);
		let releasePrompt!: () => void;
		let signalPromptStarted!: () => void;
		let promptPatched = false;
		const promptGate = new Promise<void>((resolve) => {
			releasePrompt = resolve;
		});
		const promptStarted = new Promise<void>((resolve) => {
			signalPromptStarted = resolve;
		});
		const unsubscribe = orchestrator.scheduler.host.subscribe((event) => {
			if (event.type !== "session_state" || event.session.parentId !== root.session.sessionId || promptPatched)
				return;
			promptPatched = true;
			const session = orchestrator.scheduler.host.session(event.session.id);
			vi.spyOn(session, "prompt").mockImplementation(async () => {
				signalPromptStarted();
				await promptGate;
			});
		});
		const task = await orchestrator.scheduler.delegate({
			role: "reviewer",
			task: "inspect default SDK tool identities",
			assignmentPacket: testAssignmentPacket("reviewer", "inspect default SDK tool identities"),
		});
		await promptStarted;
		const child = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(task.id).agentId!);
		const verifyHostTools = async () => {
			const tools = new Map(child.getAllTools().map((tool) => [tool.name, tool]));
			expect([...tools.keys()]).toEqual(
				expect.arrayContaining(["orchestrator_report", "findings", "planner_plan", "validation"]),
			);
			const validation = child.getToolDefinition("validation");
			if (!validation) throw new Error("Host validation tool is missing");
			await expect(
				validation.execute(
					"probe",
					{ profile: "arbitrary-command" } as never,
					undefined,
					undefined,
					undefined as never,
				),
			).rejects.toThrow("Unknown validation profile");
			for (const [name, params] of [
				["findings", { action: "list" }],
				["planner_plan", { action: "list" }],
			] as const) {
				const tool = child.getToolDefinition(name);
				if (!tool) throw new Error(`Host ${name} tool is missing`);
				const result = await tool.execute("probe", params, undefined, undefined, undefined as never);
				expect(JSON.stringify(result)).not.toContain("collision implementation ran");
				expect(JSON.stringify(result)).not.toContain('"collision":true');
			}
		};
		await verifyHostTools();
		await child.reload();
		await verifyHostTools();
		expect(collisionExecutions).toBe(0);
		unsubscribe();
		releasePrompt();
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(task.id).status).toBe("failed"));
	});

	it("denies a refreshed non-reviewer tool call through the active-attempt guard", async () => {
		const root = await createHarness();
		harnesses.push(root);
		let releaseResponse!: () => void;
		const responseGate = new Promise<void>((resolve) => {
			releaseResponse = resolve;
		});
		const toolResponse: FauxResponseStep = async () => {
			await responseGate;
			return fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
				stopReason: "toolUse",
			});
		};
		let childHarness: Harness | undefined;
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager }) => {
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				childHarness = child;
				child.setResponses([toolResponse, fauxAssistantMessage("worker report")]);
				return child.session;
			},
		});
		withTestPackets(orchestrator);
		orchestrators.push(orchestrator);
		const task = await orchestrator.scheduler.delegate({
			role: "worker",
			task: "edit code",
			skipPlanningReason: "trivial capability assertion",
		});
		await vi.waitFor(() => expect(childHarness).toBeDefined());
		const child = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(task.id).agentId!);
		await vi.waitFor(() => expect(childHarness!.faux.state.callCount).toBe(1));
		const validation = child.getToolDefinition("validation");
		if (!validation) throw new Error("Trusted validation tool was not configured");
		const execute = vi.spyOn(validation, "execute");
		child.setActiveToolsByName([...child.getActiveToolNames(), "validation"]);
		releaseResponse();
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(task.id).status).toBe("completed"));
		expect(getToolResult(childHarness!, "validation").isError).toBe(true);
		expect(execute).not.toHaveBeenCalled();
	});

	it("invalidates child messages, validation, and nested writes before host.stop completes", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const target = join(root.tempDir, "cancel-window.txt");
		let releasePause!: () => void;
		let signalPauseStarted!: () => void;
		const pauseGate = new Promise<void>((resolve) => {
			releasePause = resolve;
		});
		const pauseStarted = new Promise<void>((resolve) => {
			signalPauseStarted = resolve;
		});
		const pauseTool = defineTool({
			name: "pause_for_cancellation",
			label: "Pause",
			description: "Hold the active call across a cancellation window, then attempt a nested write.",
			parameters: Type.Object({}),
			exposure: "model-only",
			execute: async (_id, _params, _signal, _onUpdate, context) => {
				signalPauseStarted();
				await pauseGate;
				const nested = await context.executeTool("write", {
					path: target,
					content: "must not land\\n",
				});
				return {
					content: [{ type: "text", text: `nestedWriteError=${nested.isError}` }],
					details: { nestedWriteError: nested.isError },
				};
			},
		});
		root.session.registerCustomTool(pauseTool);
		let childHarness: Harness | undefined;
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager }) => {
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				childHarness = child;
				child.session.registerCustomTool(pauseTool);
				child.setResponses([
					fauxAssistantMessage([fauxToolCall("pause_for_cancellation", {})], {
						stopReason: "toolUse",
					}),
					fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], { stopReason: "toolUse" }),
					fauxAssistantMessage(
						[
							fauxToolCall("orchestrator_report", {
								action: "send",
								to: root.session.sessionId,
								message: "stale",
							}),
						],
						{ stopReason: "toolUse" },
					),
					fauxAssistantMessage("stopped safely"),
				]);
				return child.session;
			},
		});
		withTestPackets(orchestrator);
		orchestrators.push(orchestrator);
		const task = await orchestrator.scheduler.delegate({
			role: "worker",
			task: "test cancellation write barrier",
			skipPlanningReason: "trivial capability assertion",
		});
		await pauseStarted;
		const agentId = orchestrator.scheduler.inspect(task.id).agentId!;
		const child = orchestrator.scheduler.host.session(agentId);
		const validationDefinition = child.getToolDefinition("validation");
		if (!validationDefinition) throw new Error("Trusted validation tool was not configured");
		const validationExecute = vi.spyOn(validationDefinition, "execute");
		let releaseStop!: () => void;
		let signalStopStarted!: () => void;
		const stopGate = new Promise<void>((resolve) => {
			releaseStop = resolve;
		});
		const stopStarted = new Promise<void>((resolve) => {
			signalStopStarted = resolve;
		});
		const stop = orchestrator.scheduler.host.stop.bind(orchestrator.scheduler.host);
		vi.spyOn(orchestrator.scheduler.host, "stop").mockImplementation(async (id) => {
			signalStopStarted();
			await stopGate;
			return stop(id);
		});
		const cancellation = orchestrator.scheduler.cancel(task.id);
		await stopStarted;
		expect(orchestrator.scheduler.activeAttemptForAgent(agentId)).toBeUndefined();
		await expect(
			orchestrator.scheduler.message(agentId, root.session.sessionId, "message after cancellation"),
		).rejects.toThrow("active task attempt");
		releasePause();
		await vi.waitFor(() => expect(childHarness?.faux.state.callCount).toBe(4));
		expect(getToolResult(childHarness!, "pause_for_cancellation").details).toMatchObject({ nestedWriteError: true });
		expect(getToolResult(childHarness!, "validation").isError).toBe(true);
		expect(getToolResult(childHarness!, "orchestrator_report").isError).toBe(true);
		expect(validationExecute).not.toHaveBeenCalled();
		expect(
			root.sessionManager
				.getEntries()
				.some((entry) => entry.type === "custom" && entry.customType === AGENT_MESSAGE),
		).toBe(false);
		expect(() => readFileSync(target, "utf8")).toThrow();
		releaseStop();
		await cancellation;
		expect(orchestrator.scheduler.inspect(task.id).status).toBe("cancelled");
	});

	it("binds root findings access to the active leaf token", async () => {
		const root = await createHarness({
			sessionManager: projectSessionManager(),
		});
		harnesses.push(root);
		await attach(root);
		const anchor = root.sessionManager.appendCustomEntry("branch.anchor", {});
		root.sessionManager.appendCustomEntry("branch.second", {});
		root.sessionManager.branch(anchor);
		await expect(runFindingsTool(root, { action: "list" })).resolves.toMatchObject({
			details: { total: 0, offset: 0, limit: 20, items: [] },
		});
	});

	it("archives every chunk of a long scout report for retrieval", async () => {
		const report = "finding-🙂".repeat(5000);
		const root = await createHarness({
			sessionManager: projectSessionManager(),
		});
		harnesses.push(root);
		const orchestrator = await attach(root, report);
		const task = await orchestrator.scheduler.delegate({
			role: "scout",
			task: "inspect long report archive",
		});
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(task.id).status).toBe("completed"));
		const archived = await runFindingsTool(root, { action: "list" });
		const listing = archived.details as {
			items: Array<{ path: string; title: string }>;
		};
		const refs = listing.items.filter((finding) => finding.title.includes("inspect long report archive"));
		expect(refs).toHaveLength(1);
		const inspected = await runFindingsTool(root, {
			action: "inspect",
			path: refs[0]!.path,
		});
		const chunks = (
			inspected.details as {
				entries: Array<{
					finding: string;
					evidence: string[];
					chunkIndex: number;
				}>;
			}
		).entries;
		expect(chunks.length).toBeGreaterThan(1);
		chunks.sort((a, b) => a.chunkIndex - b.chunkIndex);
		expect(chunks.map((chunk) => chunk.finding).join("")).toBe(report);
		expect(chunks.flatMap((chunk) => chunk.evidence).some((value) => value === "attempt=1")).toBe(true);
	});

	it("keeps a completed scout archive unchanged when restoring the scheduler", async () => {
		const report = "finding-🙂".repeat(7000);
		const root = await createHarness({
			sessionManager: projectSessionManager(),
		});
		harnesses.push(root);
		const orchestrator = await attach(root, report);
		const task = await orchestrator.scheduler.delegate({
			role: "scout",
			task: "archive report recovery",
		});
		await vi.waitFor(() =>
			expect(orchestrator.scheduler.inspect(task.id)).toMatchObject({
				status: "completed",
				scoutArchiveStatus: "complete",
			}),
		);
		const listBefore = await runFindingsTool(root, { action: "list" });
		const refsBefore = (listBefore.details as { items: Array<{ path: string; title: string }> }).items.filter(
			(item) => item.title.includes("archive report recovery"),
		);
		expect(refsBefore).toHaveLength(1);
		await orchestrator.scheduler.restore();
		await orchestrator.scheduler.restore();
		const listAfter = await runFindingsTool(root, { action: "list" });
		const refsAfter = (listAfter.details as { items: Array<{ path: string; title: string }> }).items.filter((item) =>
			item.title.includes("archive report recovery"),
		);
		expect(refsAfter.map((item) => item.path)).toEqual(refsBefore.map((item) => item.path));
		const inspected = await runFindingsTool(root, {
			action: "inspect",
			path: refsAfter[0]!.path,
		});
		const chunks = (
			inspected.details as {
				entries: Array<{ finding: string; chunkIndex: number }>;
			}
		).entries;
		chunks.sort((a, b) => a.chunkIndex - b.chunkIndex);
		expect(chunks).toHaveLength(Math.ceil(Array.from(report).length / 12000));
		expect(chunks.map((chunk) => chunk.finding).join("")).toBe(report);
	});

	it("keeps scout attempts in one persistent artifact per assignment", async () => {
		const root = await createHarness({
			sessionManager: projectSessionManager(),
		});
		harnesses.push(root);
		const orchestrator = await attach(root, "first scout report");
		const task = await orchestrator.scheduler.delegate({
			role: "scout",
			task: "continue scout attempt",
		});
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(task.id).scoutArchiveStatus).toBe("complete"));
		const previous = orchestrator.scheduler.inspect(task.id);
		expect(previous.scoutArchiveError).toBeUndefined();
		const initialList = await runFindingsTool(root, { action: "list" });
		const initialItems = (initialList.details as { items: Array<{ path: string; title: string }> }).items.filter(
			(item) => item.title.includes("continue scout attempt"),
		);
		expect(initialItems).toHaveLength(1);
		const childHarness = harnesses.find((child) => child.session.sessionId === previous.agentId);
		if (!childHarness) throw new Error("Scout test child was not created");
		let releaseAttempt!: () => void;
		let signalAttemptStarted!: () => void;
		const attemptGate = new Promise<void>((resolve) => {
			releaseAttempt = resolve;
		});
		const attemptStarted = new Promise<void>((resolve) => {
			signalAttemptStarted = resolve;
		});
		childHarness.setResponses([
			async () => {
				signalAttemptStarted();
				await attemptGate;
				return fauxAssistantMessage("continued scout report");
			},
		]);
		await orchestrator.scheduler.continue(task.id, "Inspect the remaining evidence");
		await attemptStarted;
		await vi.waitFor(() => expect(childHarness.faux.state.callCount).toBe(2));
		expect(orchestrator.scheduler.inspect(task.id)).toMatchObject({
			attempt: 2,
			status: "running",
			scoutArchiveStatus: "pending",
			scoutArchiveError: undefined,
		});
		releaseAttempt();
		await vi.waitFor(() =>
			expect(orchestrator.scheduler.inspect(task.id)).toMatchObject({
				attempt: 2,
				scoutArchiveStatus: "complete",
			}),
		);
		const finalList = await runFindingsTool(root, { action: "list" });
		const finalItems = (finalList.details as { items: Array<{ path: string; title: string }> }).items.filter((item) =>
			item.title.includes("continue scout attempt"),
		);
		expect(finalItems).toHaveLength(1);
		expect(finalItems[0]!.path).toBe(initialItems[0]!.path);
		const result = await runFindingsTool(root, {
			action: "inspect",
			path: finalItems[0]!.path,
		});
		const attempts = (
			result.details as {
				entries: Array<{ sourceAttempt: number; finding: string }>;
			}
		).entries;
		expect(attempts.map((item) => item.sourceAttempt).sort()).toEqual([1, 2]);
		expect(attempts.map((item) => item.finding).sort()).toEqual(["continued scout report", "first scout report"]);
	});

	it("continues a settled lead when a subtask report arrives after its attempt ended", async () => {
		const testRoot = mkdtempSync(join(tmpdir(), "pi-orchestrator-wake-"));
		projectDirs.push(testRoot);
		const repo = join(testRoot, "repo");
		const root = await createHarness({
			cwd: testRoot,
			sessionManager: SessionManager.inMemory(repo),
		});
		harnesses.push(root);
		runGit(testRoot, ["init", "-b", "main", repo]);
		runGit(repo, ["config", "user.name", "Orchestrator Test"]);
		runGit(repo, ["config", "user.email", "orchestrator-test@example.invalid"]);
		runGit(repo, ["config", "commit.gpgsign", "false"]);
		writeFileSync(join(repo, "README.md"), "root\n");
		runGit(repo, ["add", "README.md"]);
		runGit(repo, ["commit", "-m", "initial"]);
		let releaseLead!: () => void;
		const leadGate = new Promise<void>((resolve) => {
			releaseLead = resolve;
		});
		// The scout's answer holds until the lead has settled, so the report lands on a settled
		// recipient instead of steering a still-streaming attempt.
		let releaseScout!: () => void;
		const scoutGate = new Promise<void>((resolve) => {
			releaseScout = resolve;
		});
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager, role }) => {
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				// The lead's first turn holds until the scout runs under its live attempt.
				child.setResponses(
					role === "lead"
						? [
								async () => {
									await leadGate;
									return fauxAssistantMessage("frozen");
								},
							]
						: [
								async () => {
									await scoutGate;
									return fauxAssistantMessage("evidence ready");
								},
							],
				);
				return child.session;
			},
		});
		withTestPackets(orchestrator);
		orchestrators.push(orchestrator);
		const { taskId } = await runTool<{ taskId?: string }>(root.session, "orchestrator_task_create", {
			title: "wake the settled lead",
			request: "wake the settled lead",
		});
		if (!taskId) throw new Error("Task was not created");
		const tree = () => orchestrator.taskTrees?.().find((item) => item.taskId === taskId);
		await vi.waitFor(() => expect(tree()?.phase).toBe("drafting"));
		const leadAssignment = orchestrator.scheduler
			.list()
			.find((item) => item.request.role === "lead" && item.request.task === "wake the settled lead");
		if (!leadAssignment?.agentId) throw new Error("Task has no lead");
		const lead = orchestrator.scheduler.host.session(leadAssignment.agentId);
		const leadHarness = harnesses.find((child) => child.session.sessionId === leadAssignment.agentId);
		if (!leadHarness) throw new Error("Lead harness was not recorded");

		// The lead freezes its expectation on the live attempt, then dispatches a scout.
		const expectationTool = lead.getToolDefinition("orchestrator_expectation");
		if (!expectationTool) throw new Error("Lead expectation tool is missing");
		await expectationTool.execute(
			"draft",
			{
				taskId,
				outcome: "the parser wires CSV input",
				done: [{ claim: "the parser accepts CSV", check: "manual" }],
				assumptions: ["CSV arrives through the parser's input module"],
			} as never,
			undefined,
			undefined,
			undefined as never,
		);
		const pending = orchestrator.pendingItems!().find((entry) => entry.item.kind === "expectation")?.item;
		if (!pending) throw new Error("No expectation decision was raised");
		leadHarness.appendResponses([fauxAssistantMessage("starting work")]);
		await orchestrator.answerPending!(pending.id, "确认");
		await vi.waitFor(() => expect(tree()?.phase).toBe("ready"));
		await runTool(lead, "orchestrator_subtask_create", {
			taskId,
			role: "scout",
			objective: "inspect the parser",
		});
		const scoutAssignment = () =>
			orchestrator.scheduler.list().find((item) => item.request.task === "inspect the parser");
		await vi.waitFor(() => expect(scoutAssignment()?.status).toBe("running"));

		// The lead's attempt ends while the scout still runs; the scout's report then lands on
		// a settled recipient.
		releaseLead();
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(leadAssignment.id).status).toBe("completed"));
		// The report continues the lifecycle instead of raw-waking: a new attempt carries it,
		// so child tools answer instead of the attempt guard rejecting every call. A gate holds
		// the new attempt open so the read runs inside a live attempt; the replace drops any
		// response left over from the settled attempt.
		let releaseContinuation!: () => void;
		let signalContinuationStarted!: () => void;
		const continuationGate = new Promise<void>((resolve) => {
			releaseContinuation = resolve;
		});
		const continuationStarted = new Promise<void>((resolve) => {
			signalContinuationStarted = resolve;
		});
		leadHarness.setResponses([
			async () => {
				signalContinuationStarted();
				await continuationGate;
				return fauxAssistantMessage("reviewed the scout report");
			},
		]);
		releaseScout();
		await vi.waitFor(() => expect(scoutAssignment()?.status).toBe("completed"));
		await continuationStarted;
		const continued = orchestrator.scheduler.inspect(leadAssignment.id);
		expect(continued.attempt).toBeGreaterThan(1);
		expect(continued.status).toBe("running");
		expect(continued.message).toContain("Task assignment state: completed");
		expect(continued.message).toContain("evidence ready");
		const read = await runTool<{ task?: { id: string } }>(lead, "orchestrator_read", { resource: `task/${taskId}` });
		expect(read.task?.id).toBe(taskId);
		// The inbox entry is read once the attempt carries its content.
		expect(continued.inbox?.some((entry) => entry.kind === "report" && entry.readAt)).toBe(true);
		releaseContinuation();
		await vi.waitFor(() => expect(orchestrator.scheduler.inspect(leadAssignment.id).status).toBe("completed"));
	});

	it("keeps the orchestrator's own working tools alongside its orchestration tools", async () => {
		let orchestrator: Orchestrator | undefined;
		const root = await createHarness({
			extensionFactories: [createOrchestratorExtension(() => orchestrator)],
		});
		harnesses.push(root);
		orchestrator = await attach(root);
		await root.session.bindExtensions({
			mode: "tui",
			uiContext: createTestUiContext(),
		});
		root.session.setActiveToolsByName([...root.session.getActiveToolNames(), "bash", "write"]);
		root.setResponses([fauxAssistantMessage("direct execution is allowed")]);
		await root.session.prompt("continue");
		expect(root.session.getActiveToolNames()).toContain("write");
		expect(root.session.getActiveToolNames()).toContain("bash");
		expect(root.session.getActiveToolNames()).not.toContain("delegate");
		expect(root.session.getActiveToolNames()).not.toContain("tasks");
		expect(root.session.getActiveToolNames()).not.toContain("orchestrator_expectation");
		expect(root.session.getActiveToolNames()).not.toContain("subagents");
	});

	it("replaces and disposes the scheduler with its root runtime", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const first = await attach(root);
		const runtime = new AgentSessionRuntime(
			root.session,
			services(root),
			async ({ sessionManager }) => {
				const next = await createHarness({ sessionManager });
				harnesses.push(next);
				const orchestrator = await attach(next);
				return {
					session: next.session,
					services: services(next),
					extensionsResult: next.session.resourceLoader.getExtensions(),
					diagnostics: [],
					orchestrator,
				};
			},
			[],
			undefined,
			first,
		);
		runtimes.push(runtime);
		root.setResponses([fauxAssistantMessage("report received")]);
		const task = await first.scheduler.delegate({
			role: "scout",
			task: "inspect code",
		});
		await vi.waitFor(() => expect(first.scheduler.inspect(task.id).status).toBe("completed"));
		await root.session.waitForIdle();
		const childId = first.scheduler.inspect(task.id).agentId!;
		await runtime.newSession();
		expect(runtime.orchestrator).not.toBe(first);
		expect(runtime.orchestrator?.scheduler.list()).toEqual([]);
		expect(first.scheduler.host.inspect(childId).closed).toBe(true);
		await expect(first.scheduler.delegate({ role: "worker", task: "stale work" })).rejects.toThrow("stopping");
	});
});
