import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { FauxResponseFactory, FauxResponseStep, ToolCall, TranscriptContext } from "vanora/ai/compat";
import { fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../../src/core/agent-roles.ts";
import type { ToolDefinition } from "../../src/core/extensions/types.ts";
import { createOrchestrator, type Orchestrator } from "../../src/core/orchestrator.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import type { AssignmentPacket } from "../../src/core/task-scheduler.ts";
import { initTheme } from "../../src/modes/interactive/theme/theme.ts";
import { createHarness as createHarnessBase, type Harness, type HarnessOptions } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];
const projectDirs: string[] = [];

let releaseWorker!: () => void;
let workerGate!: Promise<void>;
let releaseLead!: () => void;
let leadGate!: Promise<void>;

beforeAll(() => initTheme("dark"));

beforeEach(() => {
	// A released gate stays resolved forever, so every test gets fresh ones. Otherwise a paused
	// run prepared for a later test would sail straight through the already-opened gate.
	workerGate = new Promise<void>((resolve) => {
		releaseWorker = resolve;
	});
	leadGate = new Promise<void>((resolve) => {
		releaseLead = resolve;
	});
});

afterEach(async () => {
	// A paused run holds dispose open; free every gate before teardown, receipt-less repeats are no-ops.
	releaseWorker();
	releaseLead();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
	for (const directory of projectDirs.splice(0)) rmSync(directory, { recursive: true, force: true });
});

function projectSessionManager(): SessionManager {
	const cwd = mkdtempSync(join(tmpdir(), "vanora-e2e-project-"));
	projectDirs.push(cwd);
	return SessionManager.inMemory(cwd);
}

function createHarness(options: HarnessOptions = {}): Promise<Harness> {
	return createHarnessBase({ ...options, sessionManager: options.sessionManager ?? projectSessionManager() });
}

function runGit(cwd: string, args: string[]): string {
	const result = spawnSync("git", args, { cwd, encoding: "utf8", shell: false });
	if (result.status !== 0) throw new Error(result.stderr || `git ${args.join(" ")} failed`);
	return result.stdout.trim();
}

/** A single-commit mainline repository plus a root harness bound to it through its session manager. */
async function bootstrapRepo(prefix: string): Promise<{ root: Harness; repo: string }> {
	const testRoot = mkdtempSync(join(tmpdir(), `vanora-e2e-${prefix}-`));
	projectDirs.push(testRoot);
	const repo = join(testRoot, "repo");
	runGit(testRoot, ["init", "-b", "main", repo]);
	runGit(repo, ["config", "user.name", "Orchestration E2E"]);
	runGit(repo, ["config", "user.email", "orchestration-e2e@example.invalid"]);
	runGit(repo, ["config", "commit.gpgsign", "false"]);
	writeFileSync(join(repo, "README.md"), "mainline\n");
	// Planner snapshots land untracked in .vanora/plans of the primary worktree; a real project
	// ignores that directory so the mainline worktree stays clean for rebase-time checks.
	writeFileSync(join(repo, ".gitignore"), ".vanora/\n");
	runGit(repo, ["add", "README.md", ".gitignore"]);
	runGit(repo, ["commit", "-m", "initial"]);
	const root = await createHarness({ cwd: testRoot, sessionManager: SessionManager.inMemory(repo) });
	harnesses.push(root);
	return { root, repo };
}

const PLANNER_PLAN = {
	action: "write",
	goal: "把保存按钮文案改为 Save",
	steps: [
		{
			id: "step-1",
			readiness: "ready",
			rootDecisionIds: [],
			goal: "把保存按钮文案改为 Save",
			files: ["src/button.ts"],
			symbols: [],
			instructions: "把 src/button.ts 中保存按钮的展示文案由「保存」改成 Save。只替换展示字符串。",
			scope: ["src/button.ts 的展示文案"],
			constraints: ["只修改展示文案字符串", "不改变按钮的点击行为"],
			dependencies: [],
			acceptance: ["保存按钮显示 Save"],
			verification: [{ command: "git diff --check", expected: "exit code 0" }],
		},
	],
	rootDecisions: [],
	risks: ["文案写错会被用户界面直接看出"],
	evidence: ["src/button.ts 是保存按钮文案的唯一定义点"],
};

/** A reviewer verdict citing the validation call it actually ran during the same attempt. */
const reviewerVerdictFactory: FauxResponseFactory = (context: TranscriptContext) => {
	const calls: ToolCall[] = [];
	for (const message of context.messages) {
		if (message.role !== "assistant") continue;
		for (const block of message.content) {
			if (block.type === "toolCall" && block.name === "validation") calls.push(block as ToolCall);
		}
	}
	const validationCallId = calls.at(-1)?.id;
	if (!validationCallId) throw new Error("Reviewer script ran before its validation call");
	return fauxAssistantMessage(
		[
			fauxToolCall("orchestrator_report", {
				state: "ready",
				summary: "diff-check 通过，实现与计划一致",
				verdict: "passed",
				scope: ["step-1 的实现与验证"],
				evidence: [{ claim: "diff-check 干净，实现完整", validationCallId }],
			}),
		],
		{ stopReason: "toolUse" },
	);
};

/** The last validation tool call in a child harness's own transcript. */
function lastValidationCallId(child: Harness): string {
	let callId: string | undefined;
	for (const message of child.session.messages) {
		if (message.role !== "assistant") continue;
		for (const block of message.content) {
			if (block.type === "toolCall" && block.name === "validation") callId = (block as ToolCall).id;
		}
	}
	if (!callId) throw new Error("No validation tool call in the child transcript");
	return callId;
}

type CommandTool = ToolDefinition<any, unknown>;

function expectTool(
	parent: { session: { getToolDefinition(name: string): unknown } } | { getToolDefinition(name: string): unknown },
	name: string,
): CommandTool {
	const bearer = "getToolDefinition" in parent ? parent : parent.session;
	const tool = (bearer as { getToolDefinition(name: string): unknown }).getToolDefinition(name);
	if (!tool) throw new Error(`${name} tool is missing`);
	return tool as CommandTool;
}

function runCommand(tool: CommandTool, id: string, params: unknown) {
	return tool.execute(id, params as never, undefined, undefined, undefined as never);
}

function settled(orchestrator: Orchestrator, assignmentId: string, status: string, timeout = 120_000) {
	return vi.waitFor(() => expect(orchestrator.scheduler.inspect(assignmentId).status, assignmentId).toBe(status), {
		timeout,
		interval: 20,
	});
}

function taskTree(orchestrator: Orchestrator, taskId: string) {
	const tree = orchestrator.taskTrees?.().find((candidate) => candidate.taskId === taskId);
	if (!tree) throw new Error(`Task tree ${taskId} not found`);
	return tree;
}

function pendingOf(orchestrator: Orchestrator, kind: string) {
	const found = orchestrator.pendingItems!()
		.map((entry) => entry.item)
		.find((item) => item.kind === kind);
	if (!found) throw new Error(`No pending decision of kind ${kind}`);
	return found;
}

function subtasksOf(orchestrator: Orchestrator, taskId: string) {
	return taskTree(orchestrator, taskId).worktrees[0]!.subtasks;
}

function subtaskOf(orchestrator: Orchestrator, taskId: string, subtaskId: string) {
	const subtask = subtasksOf(orchestrator, taskId).find((candidate) => candidate.id === subtaskId);
	if (!subtask) throw new Error(`Subtask ${subtaskId} not found in task ${taskId}`);
	return subtask;
}

interface ToolResult {
	taskId?: string;
	assignmentId?: string;
	subtaskId?: string;
	state?: string;
	phase?: string;
	deliveryPendingId?: string;
	gate?: string;
	pendingId?: string;
}

/** Run one orchestration tool on a session and return its single result object. */
async function call(
	parent: Parameters<typeof expectTool>[0],
	name: string,
	id: string,
	params: unknown,
): Promise<ToolResult> {
	return (await runCommand(expectTool(parent, name), id, params)).details as ToolResult;
}

/** A direct-implementation worker; the expectation gate refuses it before the user freezes. */
const DIRECT_WORKER = {
	role: "worker",
	objective: "改文案",
	instructions: "把保存按钮文案改成 Save。",
	scope: ["src/button.ts"],
	acceptance: ["保存按钮显示 Save"],
	verification: [{ command: "git diff --check", expected: "exit code 0" }],
};

/** The child harness that runs a scheduler assignment. */
function childOf(orchestrator: Orchestrator, assignmentId: string): Harness {
	const agentId = orchestrator.scheduler.inspect(assignmentId).agentId;
	if (!agentId) throw new Error(`Assignment ${assignmentId} has no child agent`);
	const child = harnesses.find((candidate) => candidate.session.sessionId === agentId);
	if (!child) throw new Error(`No harness recorded for agent ${agentId}`);
	return child;
}

interface AttachOptions {
	/** Per-role faux turns; a role without an entry gets one plain reporting turn. */
	roleScripts?: Partial<Record<AgentRole, FauxResponseStep[]>>;
}

async function attach(root: Harness, options: AttachOptions = {}): Promise<Orchestrator> {
	const scriptFor = (role: AgentRole): FauxResponseStep[] => {
		const custom = options.roleScripts?.[role];
		if (custom) return custom;
		switch (role) {
			case "planner":
				return [
					fauxAssistantMessage([fauxToolCall("planner_plan", PLANNER_PLAN)], { stopReason: "toolUse" }),
					fauxAssistantMessage("plan saved"),
				];
			case "reviewer":
				return [
					fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
						stopReason: "toolUse",
					}),
					reviewerVerdictFactory,
					fauxAssistantMessage("review finished"),
				];
			default:
				return [fauxAssistantMessage(`${role ?? "helper"} turn`)];
		}
	};
	const orchestrator = await createOrchestrator({
		session: root.session,
		createChildSession: async ({ sessionManager, role }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			child.setResponses(scriptFor((role ?? "scout") as AgentRole));
			return child.session;
		},
	});
	orchestrators.push(orchestrator);
	return orchestrator;
}

describe("orchestrator e2e", () => {
	it(
		"runs a request through seeds, frozen expectation, planner, worker, reviewer, delivery and both merge gates, then starts the queued task",
		{ timeout: 240_000 },
		async () => {
			const { root } = await bootstrapRepo("main");
			const orchestrator = await attach(root);

			const created: ToolResult[] = [];
			for (let index = 0; index < 6; index++)
				created.push(
					await call(root, "orchestrator_task_create", `seed-${index}`, {
						title: `保存按钮任务 ${index}`,
						request: `保存按钮任务 ${index}`,
						context: [`任务 ${index} 的用户背景`],
						scoutFindings: ["按钮文案位于 src/button.ts"],
					}),
				);
			expect(created).toHaveLength(6);
			for (const started of created) expect(started.assignmentId).toBeDefined();
			expect(orchestrator.taskTrees!().map((tree) => tree.phase)).toEqual([
				"drafting",
				"drafting",
				"drafting",
				"drafting",
				"drafting",
				"drafting",
			]);
			const taskId = created[0]!.taskId!;
			const queuedTaskId = created[5]!.taskId!;
			const leadAssignmentId = created[0]!.assignmentId!;
			expect(JSON.parse(orchestrator.scheduler.inspect(leadAssignmentId).message)).toMatchObject({
				context: ["任务 0 的用户背景"],
				scoutFindings: ["按钮文案位于 src/button.ts"],
			});
			const lead = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(leadAssignmentId).agentId!);
			const leadHarness = childOf(orchestrator, leadAssignmentId);
			// Steers reach the lead at arbitrary points; keep turns available all through the run.
			for (let index = 0; index < 16; index++) leadHarness.appendResponses([fauxAssistantMessage("led")]);
			const leadExpectation = expectTool(lead, "orchestrator_expectation");
			const leadRead = expectTool(lead, "orchestrator_read");

			// A worker cannot start before the user freezes the expectation.
			await expect(
				call(lead, "orchestrator_subtask_create", "early-worker", { ...DIRECT_WORKER, taskId }),
			).rejects.toThrow(/no confirmed expectation/);

			// The lead drafts; only the user's answer freezes that draft.
			const drafted = await runCommand(leadExpectation, "draft", {
				taskId,
				outcome: "保存按钮显示 Save",
				done: [{ claim: "保存按钮显示 Save", check: "diff" }],
				assumptions: ["文案就是按钮上的文字"],
			});
			expect((drafted.details as { frozenAt: number }).frozenAt).toBe(0);
			expect(taskTree(orchestrator, taskId).phase).toBe("awaiting_user");
			await orchestrator.answerPending!(pendingOf(orchestrator, "expectation").id, "确认");
			expect(taskTree(orchestrator, taskId).phase).toBe("ready");
			// Freeze tasks 1..4 to fill the 5 in-flight execution slots, then freeze task 5 so it queues.
			for (let index = 1; index < 6; index++) {
				const otherTaskId = created[index]!.taskId!;
				const otherAssignmentId = created[index]!.assignmentId!;
				childOf(orchestrator, otherAssignmentId).appendResponses([
					fauxAssistantMessage("led"),
					fauxAssistantMessage("led"),
				]);
				const otherLead = orchestrator.scheduler.host.session(
					orchestrator.scheduler.inspect(otherAssignmentId).agentId!,
				);
				const otherExpectation = expectTool(otherLead, "orchestrator_expectation");
				await runCommand(otherExpectation, `draft-${index}`, {
					taskId: otherTaskId,
					outcome: `保存按钮任务 ${index} 完成`,
					done: [{ claim: `保存按钮任务 ${index} 完成`, check: "diff" }],
					assumptions: ["文案就是按钮上的文字"],
				});
				await orchestrator.answerPending!(pendingOf(orchestrator, "expectation").id, "确认");
			}
			expect(taskTree(orchestrator, queuedTaskId).phase).toBe("queued");
			// The lead plans inside the task's own worktree; the plan lands on the task.
			const planned = await call(lead, "orchestrator_subtask_create", "plan", {
				taskId,
				role: "planner",
				objective: "为文案修改写规划",
			});
			await settled(orchestrator, planned.assignmentId!, "completed");
			const plannedPage = await runCommand(leadRead, "page", { resource: `task/${taskId}` });
			expect((plannedPage.details as { task: { plannerPath?: string } }).task.plannerPath).toMatch(
				/^\.vanora\/plans\//,
			);

			// The worker executes the planner's step in the task worktree and turns the task active.
			const workerDispatch = await call(lead, "orchestrator_subtask_create", "worker", {
				taskId,
				role: "worker",
				objective: "执行 step-1",
				ref: "step-1",
			});
			const workerSubtaskId = workerDispatch.subtaskId!;
			const workerAssignmentId = workerDispatch.assignmentId!;
			await settled(orchestrator, workerAssignmentId, "completed");
			expect(taskTree(orchestrator, taskId).phase).toBe("active");
			expect(subtaskOf(orchestrator, taskId, workerSubtaskId)).toMatchObject({
				role: "worker",
				state: "succeeded",
			});

			// An automatic done item is graded: a forged validation call id is refused.
			await expect(
				call(lead, "orchestrator_deliver", "forged-deliver", {
					taskId,
					summary: "保存按钮显示 Save",
					done: [{ index: 0, validationCallId: "test-validation-bogus" }],
				}),
			).rejects.toThrow("is not on this task's subtasks");

			// The reviewer re-checks the worker and records its own validation.
			const reviewed = await call(lead, "orchestrator_subtask_create", "review", {
				taskId,
				role: "reviewer",
				objective: "复查 step-1",
				ref: workerSubtaskId,
				scope: ["src/button.ts"],
				acceptance: ["保存按钮显示 Save"],
			});
			const reviewerSubtaskId = reviewed.subtaskId!;
			const reviewerAssignmentId = reviewed.assignmentId!;
			await settled(orchestrator, reviewerAssignmentId, "completed");
			expect(orchestrator.scheduler.inspect(reviewerAssignmentId).validations).toHaveLength(1);
			await vi.waitFor(() =>
				expect(orchestrator.scheduler.inspect(workerAssignmentId).review?.outcome).toBe("passed"),
			);
			expect(subtaskOf(orchestrator, taskId, reviewerSubtaskId)).toMatchObject({
				role: "reviewer",
				state: "succeeded",
			});

			// The automatic re-check anchors on the task's latest reviewable (worker/planner) subtask,
			// even though a reviewer subtask ran after it.
			// Deliver cites the reviewer's validation call; only the user records the exit.
			const validationCallId = lastValidationCallId(childOf(orchestrator, reviewerAssignmentId));
			const delivered = await call(lead, "orchestrator_deliver", "deliver", {
				taskId,
				summary: "保存按钮显示 Save",
				done: [{ index: 0, validationCallId }],
			});
			const deliveryDecision = orchestrator.pendingItems!()
				.map((entry) => entry.item)
				.find((item) => item.id === delivered.deliveryPendingId)!;
			expect(deliveryDecision).toMatchObject({ kind: "delivery", blocking: "task" });
			expect(deliveryDecision.question).toContain("保存按钮显示 Save");
			await orchestrator.answerPending!(delivered.deliveryPendingId!, "批准");
			await vi.waitFor(() => expect(taskTree(orchestrator, taskId).phase).toBe("integrating"));
			const approvedPage = await runCommand(leadRead, "page-approved", { resource: `task/${taskId}` });
			const approvedTask = (
				approvedPage.details as {
					task: { landings: string[]; doneResults: { index: number; passed: boolean }[] };
				}
			).task;
			expect(approvedTask.landings).toHaveLength(1);
			expect(approvedTask.doneResults).toEqual([expect.objectContaining({ index: 0, passed: true })]);

			// Landing is root-only and decision-only.
			expect(lead.getToolDefinition("orchestrator_approve")).toBeUndefined();
			const landingId = approvedTask.landings[0]!;
			const listState = async () => {
				const listed = await runCommand(expectTool(root, "orchestrator_read"), "list", { resource: "merges" });
				const items = (listed.details as { items: Array<{ landingId: string; state: string }> }).items;
				return items.find((item) => item.landingId === landingId)?.state;
			};
			expect(await listState()).toBe("checked");

			// The first gate is the user's decision: 先不 steers the lead, 批准 admits the branch.
			const firstGate = await call(root, "orchestrator_approve", "gate-one", { landingId });
			expect(firstGate.gate).toBe("landing_request");
			const attemptBefore = orchestrator.scheduler.inspect(leadAssignmentId).attempt;
			await orchestrator.answerPending!(firstGate.pendingId!, "先不");
			await vi.waitFor(
				() => {
					const steered = orchestrator.scheduler.inspect(leadAssignmentId);
					const steerNote = (steered.inbox ?? []).some((note) => note.text.includes("用户没有批准合并"));
					expect(steerNote || steered.attempt > attemptBefore).toBe(true);
				},
				{ timeout: 20_000 },
			);
			expect(taskTree(orchestrator, taskId).phase).toBe("integrating");
			expect(await listState()).toBe("checked");

			const secondAsk = await call(root, "orchestrator_approve", "gate-one-again", { landingId });
			expect(secondAsk.gate).toBe("landing_request");
			await orchestrator.answerPending!(secondAsk.pendingId!, "批准");

			// A passing re-check raises the second gate on its own.
			const gateTwo = await vi.waitFor(() => {
				const decision = pendingOf(orchestrator, "landing_land");
				expect(decision.landingId).toBe(landingId);
				return decision;
			});
			await vi.waitFor(async () => expect(await listState()).toBe("checked"));
			await orchestrator.answerPending!(gateTwo.id, "批准");
			await vi.waitFor(() => expect(taskTree(orchestrator, taskId).phase).toBe("done"));
			await vi.waitFor(async () => expect(await listState()).toBeUndefined());

			// Task done: the lead stopped, the queued task started, and the finished task left the states.
			await vi.waitFor(() => expect(orchestrator.scheduler.inspect(leadAssignmentId).status).toBe("cancelled"));
			await vi.waitFor(() => expect(taskTree(orchestrator, queuedTaskId).phase).toBe("ready"));
			const states = orchestrator.taskStates!();
			expect(states.find((row) => row.taskId === taskId)).toBeUndefined();
			expect(states.some((row) => row.taskId === queuedTaskId)).toBe(true);
		},
	);

	it("refuses forged deliveries, model-side merging, and unknown landings", { timeout: 120_000 }, async () => {
		const { root } = await bootstrapRepo("counterexamples");
		const orchestrator = await attach(root);
		const created = await call(root, "orchestrator_task_create", "task", {
			title: "导出 CSV 应可下载",
			request: "导出 CSV 应可下载",
		});
		const taskId = created.taskId!;
		const leadAssignmentId = created.assignmentId!;
		const lead = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(leadAssignmentId).agentId!);
		for (let index = 0; index < 4; index++)
			childOf(orchestrator, leadAssignmentId).appendResponses([fauxAssistantMessage("led")]);
		const leadExpectation = expectTool(lead, "orchestrator_expectation");

		// A worker before the user's freeze is refused at the entry gate.
		await expect(
			call(lead, "orchestrator_subtask_create", "early-worker", { ...DIRECT_WORKER, taskId }),
		).rejects.toThrow(/no confirmed expectation/);

		await runCommand(leadExpectation, "draft", {
			taskId,
			outcome: "导出按钮可用",
			done: [{ claim: "导出 CSV 可下载", check: "test" }],
			assumptions: ["数据即当前表格内容"],
		});
		await orchestrator.answerPending!(pendingOf(orchestrator, "expectation").id, "确认");
		expect(orchestrator.pendingItems!().filter((entry) => entry.item.kind === "expectation")).toHaveLength(0);

		// The automatic done item is graded against this task's subtasks; a forged id is refused.
		await expect(
			call(lead, "orchestrator_deliver", "forged-deliver", {
				taskId,
				summary: "导出按钮可用",
				done: [{ index: 0, validationCallId: "test-validation-bogus" }],
			}),
		).rejects.toThrow("is not on this task's subtasks");

		// Merging is root-only and decision-only: approval only raises the user's gate.
		expect(lead.getToolDefinition("orchestrator_approve")).toBeUndefined();
		await expect(
			call(root, "orchestrator_approve", "approve-unknown", { landingId: "pr-does-not-exist" }),
		).rejects.toThrow(/Unknown branch/);
	});

	it(
		"routes overlapping expectation leases to root arbitration and refuses duplicate worker claims",
		{ timeout: 120_000 },
		async () => {
			const { root } = await bootstrapRepo("leases");
			const orchestrator = await attach(root);
			const created = [
				await call(root, "orchestrator_task_create", "task-a", {
					title: "任务甲 更新配置面板",
					request: "任务甲 更新配置面板",
				}),
				await call(root, "orchestrator_task_create", "task-b", {
					title: "任务乙 更新配置面板",
					request: "任务乙 更新配置面板",
				}),
			];
			const [taskA, taskB] = created;
			if (!taskA?.taskId || !taskB?.taskId) throw new Error("Both tasks should exist");
			for (const started of [taskA, taskB]) {
				if (!started.assignmentId) throw new Error("Both tasks should start leads");
				for (let index = 0; index < 4; index++)
					childOf(orchestrator, started.assignmentId).appendResponses([fauxAssistantMessage("led")]);
			}
			const leadA = orchestrator.scheduler.host.session(
				orchestrator.scheduler.inspect(taskA.assignmentId!).agentId!,
			);
			const leadB = orchestrator.scheduler.host.session(
				orchestrator.scheduler.inspect(taskB.assignmentId!).agentId!,
			);

			// Task 甲 drafts and leases the shared file; the draft waits for the user.
			await runCommand(expectTool(leadA, "orchestrator_expectation"), "draft-a", {
				taskId: taskA.taskId,
				outcome: "配置面板展示新字段",
				done: [{ claim: "面板展示新字段", check: "manual" }],
				assumptions: ["字段由用户填写"],
				lease: ["src/a.ts", "src/shared.ts"],
			});
			await vi.waitFor(() => expect(taskTree(orchestrator, taskA.taskId!).phase).toBe("awaiting_user"));

			// Task 乙 claims the same file: the cross-task conflict becomes the root's decision.
			const conflicted = await runCommand(leadB.getToolDefinition("orchestrator_expectation")!, "draft-b", {
				taskId: taskB.taskId,
				outcome: "配置面板展示另一个新字段",
				done: [{ claim: "面板展示另一个新字段", check: "manual" }],
				assumptions: ["字段由用户填写"],
				lease: ["src/shared.ts"],
			});
			const conflict = conflicted.details as { taskId: string; conflict: boolean; conflictPendingId: string };
			expect(conflict.conflict).toBe(true);
			const arbitration = orchestrator.pendingItems!()
				.map((entry) => entry.item)
				.find((item) => item.id === conflict.conflictPendingId)!;
			expect(arbitration).toMatchObject({ kind: "blocked", blocking: "global" });
			expect(
				arbitration.question.startsWith(`任务 ${taskB.taskId}「任务乙 更新配置面板」：Lease conflicts with task`),
			).toBe(true);
			const arbitrationSpy = vi.fn();
			root.session.sendCustomMessage = arbitrationSpy as never;
			await orchestrator.answerPending!(conflict.conflictPendingId, "src/shared.ts 归任务乙");
			expect(arbitrationSpy).toHaveBeenCalledWith(
				expect.objectContaining({
					customType: "vanora.orchestrator.pending-decision",
					content: `用户裁决「${arbitration.question}」：src/shared.ts 归任务乙`,
				}),
				expect.objectContaining({ triggerTurn: true, deliverAs: "steer" }),
			);

			// Two worker assignments cannot claim the same file while the first stays live.
			const packet: AssignmentPacket = {
				role: "worker",
				goal: "更新配置面板",
				files: ["src/shared.ts"],
				symbols: [],
				instructions: "只更新配置面板的展示字段字段。",
				scope: ["src/shared.ts"],
				constraints: ["不改变协议"],
				acceptance: ["面板展示新字段"],
				verification: [{ command: "git diff --check", expected: "exit code 0" }],
			};
			const first = await orchestrator.scheduler.createAssignment({
				role: "worker",
				task: "先更新字段",
				skipPlanningReason: "e2e claim-conflict test",
				assignmentPacket: packet,
			});
			// The claim lives while the assignment stays created/queued/running.
			await expect(
				orchestrator.scheduler.createAssignment({
					role: "worker",
					task: "后更新字段",
					skipPlanningReason: "e2e claim-conflict test",
					assignmentPacket: packet,
				}),
			).rejects.toThrow(/already claimed/);
			// The first assignment is never started; cancel it so cleanup stops it cleanly.
			await orchestrator.scheduler.cancel(first.id);
		},
	);

	it(
		"interrupts running work across a restart and continues it only through explicit resumes",
		{ timeout: 180_000 },
		async () => {
			const { root } = await bootstrapRepo("restart");
			const orchestrator = await attach(root, {
				roleScripts: {
					lead: [
						fauxAssistantMessage("drafting the expectation"),
						async () => {
							await leadGate;
							return fauxAssistantMessage("led");
						},
					],
					worker: [
						async () => {
							await workerGate;
							return fauxAssistantMessage("implemented the requested step");
						},
						fauxAssistantMessage("resumed work"),
					],
				},
			});
			const created = await call(root, "orchestrator_task_create", "task", {
				title: "中断后继续执行",
				request: "中断后继续执行",
			});
			const taskId = created.taskId!;
			const leadAssignmentId = created.assignmentId!;
			const lead = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(leadAssignmentId).agentId!);
			const leadExpectation = expectTool(lead, "orchestrator_expectation");

			// Freeze; the lead's answering turn pauses on the lead gate while the work runs.
			await runCommand(leadExpectation, "draft", {
				taskId,
				outcome: "保存按钮显示 Save",
				done: [{ claim: "保存按钮显示 Save", check: "manual" }],
				assumptions: ["文案就是按钮上的文字"],
			});
			// A steer only lands mid-turn; settle the first run so the confirmation starts attempt 2.
			await settled(orchestrator, leadAssignmentId, "completed");
			await orchestrator.answerPending!(pendingOf(orchestrator, "expectation").id, "确认");
			await vi.waitFor(() => expect(childOf(orchestrator, leadAssignmentId).faux.state.callCount).toBe(2), {
				timeout: 20_000,
			});
			const planned = await call(lead, "orchestrator_subtask_create", "plan", {
				taskId,
				role: "planner",
				objective: "为文案修改写规划",
			});
			await settled(orchestrator, planned.assignmentId!, "completed");
			const dispatched = await call(lead, "orchestrator_subtask_create", "worker", {
				taskId,
				role: "worker",
				objective: "执行 step-1",
				ref: "step-1",
			});
			const workerSubtaskId = dispatched.subtaskId!;
			const workerAssignmentId = dispatched.assignmentId!;
			await vi.waitFor(() => expect(childOf(orchestrator, workerAssignmentId).faux.state.callCount).toBe(1));

			// Restart: every running assignment records the interruption, the store subtask included.
			await orchestrator.scheduler.restore();
			const interruptedWork = orchestrator.scheduler.inspect(workerAssignmentId);
			expect(interruptedWork.status).toBe("interrupted");
			expect(interruptedWork.error).toBe("Work interrupted; continue explicitly to resume.");
			expect(orchestrator.scheduler.inspect(leadAssignmentId).status).toBe("interrupted");
			expect(subtaskOf(orchestrator, taskId, workerSubtaskId).state).toBe("interrupted");
			const stateRow = orchestrator.taskStates!().find((row) => row.taskId === taskId)!;
			expect(stateRow.leadInterrupted).toBe(true);
			expect(stateRow.phase).toBe("active");

			// The user names where to pick up; the lead is queued again for its same agent.
			const resumedTask = await call(root, "orchestrator_task_resume", "resume-task", {
				taskId,
				message: "从步骤 2 继续",
			});
			expect(resumedTask.phase).toBe("active");
			await vi.waitFor(() => expect(orchestrator.scheduler.inspect(leadAssignmentId).status).toBe("queued"));

			// The lead resumes its store subtask in the subtask's same session.
			const resumedSubtask = await call(lead, "orchestrator_subtask_resume", "resume-subtask", {
				subtaskId: workerSubtaskId,
				message: "继续实现",
			});
			expect(resumedSubtask.state).toBe("running");

			releaseWorker();
			await settled(orchestrator, workerAssignmentId, "completed");
			await vi.waitFor(() => expect(subtaskOf(orchestrator, taskId, workerSubtaskId).state).toBe("succeeded"));

			// The paused lead turn may now finish and be continued by its queued resume.
			for (let index = 0; index < 4; index++)
				childOf(orchestrator, leadAssignmentId).appendResponses([fauxAssistantMessage("led")]);
			releaseLead();
			await settled(orchestrator, leadAssignmentId, "completed");
		},
	);

	it(
		"hosts a worker's plain subagent inside the task worktree without touching the task tree",
		{ timeout: 180_000 },
		async () => {
			const { root, repo } = await bootstrapRepo("subagent");
			let orchestrator!: Orchestrator;
			orchestrator = await attach(root, {
				roleScripts: {
					worker: [
						fauxAssistantMessage(
							[
								fauxToolCall("subagents", {
									action: "create",
									name: "polish-button",
									systemPrompt: "打磨保存按钮的细节。",
								}),
							],
							{ stopReason: "toolUse" },
						),
						async () => {
							const workerAgentId = orchestrator.scheduler
								.list()
								.find((assignment) => assignment.request.role === "worker" && assignment.agentId)?.agentId;
							if (!workerAgentId) throw new Error("Worker agent was not bound");
							const child = orchestrator.scheduler.host.list(workerAgentId)[0];
							if (!child) throw new Error("Subagent was not created");
							return fauxAssistantMessage(
								[
									fauxToolCall("subagents", {
										action: "send",
										sessionId: child.id,
										message: "打磨保存按钮",
										background: false,
									}),
								],
								{ stopReason: "toolUse" },
							);
						},
						fauxAssistantMessage("dispatched the helper"),
					],
				},
			});
			const created = await call(root, "orchestrator_task_create", "task", {
				title: "打磨保存按钮",
				request: "打磨保存按钮",
			});
			const taskId = created.taskId!;
			const leadAssignmentId = created.assignmentId!;
			const lead = orchestrator.scheduler.host.session(orchestrator.scheduler.inspect(leadAssignmentId).agentId!);
			for (let index = 0; index < 8; index++)
				childOf(orchestrator, leadAssignmentId).appendResponses([fauxAssistantMessage("led")]);
			const leadExpectation = expectTool(lead, "orchestrator_expectation");

			await runCommand(leadExpectation, "draft", {
				taskId,
				outcome: "保存按钮仪表更精致",
				done: [{ claim: "保存按钮视觉细节完成", check: "manual" }],
				assumptions: ["样式由帮助代理给出"],
			});
			await orchestrator.answerPending!(pendingOf(orchestrator, "expectation").id, "确认");
			const planned = await call(lead, "orchestrator_subtask_create", "plan", {
				taskId,
				role: "planner",
				objective: "为打磨写规划",
			});
			await settled(orchestrator, planned.assignmentId!, "completed");
			const dispatched = await call(lead, "orchestrator_subtask_create", "worker", {
				taskId,
				role: "worker",
				objective: "执行 step-1",
				ref: "step-1",
			});
			await settled(orchestrator, dispatched.assignmentId!, "completed");
			const workerRows = subtasksOf(orchestrator, taskId);

			// The plain subagent lives under the worker's session, in the task's worktree, and it
			// never becomes a task-tree row.
			const workerAgentId = orchestrator.scheduler.inspect(dispatched.assignmentId!).agentId!;
			const subagent = orchestrator.scheduler.host.list(workerAgentId)[0];
			if (!subagent) throw new Error("Subagent was not created");
			expect(orchestrator.scheduler.host.inspect(subagent.id).result?.status).toBe("completed");
			expect(orchestrator.scheduler.host.session(subagent.id).sessionManager.getCwd()).toBe(
				orchestrator.scheduler.host.session(workerAgentId).sessionManager.getCwd(),
			);
			const workerCwd = orchestrator.scheduler.host.session(workerAgentId).sessionManager.getCwd();
			expect(workerCwd.startsWith(repo) && workerCwd !== repo).toBe(true);
			expect(orchestrator.scheduler.host.inspect(subagent.id).parentId).toBe(workerAgentId);
			expect(subtasksOf(orchestrator, taskId).map((row) => row.id)).toEqual(workerRows.map((row) => row.id));
		},
	);
});
