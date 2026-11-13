import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setImmediate } from "node:timers/promises";
import { Value } from "typebox/value";
import {
	type FauxModelDefinition,
	type FauxResponseStep,
	fauxAssistantMessage,
	fauxText,
	fauxToolCall,
} from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../../src/core/agent-roles.ts";
import { startJob } from "../../src/core/jobs.ts";
import { createOrchestrator, type Orchestrator, type OrchestratorOptions } from "../../src/core/orchestrator.ts";
import { providerCooldown } from "../../src/core/provider-cooldown.ts";
import { type CreateChildSessionOptions, SessionHost } from "../../src/core/session-host.ts";
import { createSessionHost } from "../../src/core/session-host-sdk.ts";
import { HOST_CHILD } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import {
	AGENT_MESSAGE,
	type Assignment,
	type AssignmentPacket,
	AssignmentSchema,
	childRoleTools,
	LEGACY_TASK_GROUP_ENTRY,
	type ResolvedPlannerStep,
	TASK_ATTEMPT_ENTRY,
	TASK_ENTRY,
	type TaskRequest,
	TaskScheduler,
} from "../../src/core/task-scheduler.ts";
import { latestTodos } from "../../src/core/todo.ts";
import { completeAssignmentWithReview, createHarness, getMessageText, getToolResult, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];
const plainHosts: SessionHost[] = [];
const temporaryDirs: string[] = [];

function testAssignmentPacket(
	role: AgentRole,
	task: string,
	reviewedAssignmentId?: string,
	files?: string[],
): AssignmentPacket {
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
				inputs: [`root request: ${task}`],
				requiredOutputs: ["planner_plan with closed steps and blockers"],
			};
		case "worker":
			return {
				role,
				goal: task,
				files: files ?? [`packages/coding-agent/src/${task.replace(/\W+/g, "-")}.ts`],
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
				evidenceRequirements: ["cite concrete code or validation evidence"],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
	}
}

function withTestPacket(request: TaskRequest): TaskRequest {
	// Most tests exercise scheduling mechanics rather than the planning boundary, so direct worker
	// delegations declare why planning is unnecessary. Planner-linked requests keep planStepId and
	// never gain skipPlanningReason.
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

function initializeValidationRepo(child: Harness): void {
	const cwd = child.sessionManager.getCwd();
	execFileSync("git", ["-C", cwd, "init", "--quiet"], { stdio: "ignore" });
	execFileSync(
		"git",
		[
			"-C",
			cwd,
			"-c",
			"user.name=Task Scheduler Test",
			"-c",
			"user.email=task-scheduler@example.invalid",
			"-c",
			"commit.gpgsign=false",
			"commit",
			"--quiet",
			"--allow-empty",
			"-m",
			"validation baseline",
		],
		{ stdio: "ignore" },
	);
}

/** Persist a scheduler snapshot directly, bypassing dispatch, to exercise the list()/restore() cache. */
function persistedTask(root: Harness, id: string, status: Assignment["status"], anchorId?: string): Assignment {
	const task: Assignment = {
		id,
		ownerId: root.session.sessionId,
		request: { role: "worker", task: `persisted ${id}` },
		status,
		attempt: 1,
		message: `persisted ${id}`,
		...(anchorId ? { anchorId } : {}),
	};
	root.sessionManager.appendCustomEntry(TASK_ENTRY, task);
	return task;
}

function plannerStep(
	id: string,
	status: ResolvedPlannerStep["status"] = "ready",
	dependencies: string[] = [],
): ResolvedPlannerStep {
	return {
		status,
		step: {
			id,
			goal: `Implement ${id}`,
			files: [`src/${id}.ts`],
			symbols: [],
			instructions: `Implement the confirmed behavior for ${id}`,
			scope: [`${id} only`],
			constraints: ["Do not expand scope"],
			dependencies,
			acceptance: [`${id} behavior matches the requirement`],
			verification: [{ command: "npm run check", expected: "passes" }],
		},
		rootDecisions:
			status === "needs_root_decision"
				? [
						{
							id: "decision-1",
							issue: `Unresolved intent for ${id}`,
							whyBlocked: "The expected behavior is ambiguous",
							rootAction: "clarify_intent",
							requiredInput: "Choose the desired behavior",
							evidence: [],
						},
					]
				: [],
	};
}

afterEach(async () => {
	vi.restoreAllMocks();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const host of plainHosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
	for (const directory of temporaryDirs.splice(0)) rmSync(directory, { recursive: true, force: true });
});

function barrier(responseText = "finished") {
	let release!: () => void;
	const promise = new Promise<void>((resolve) => {
		release = resolve;
	});
	const response: FauxResponseStep = async (_context, options) => {
		await new Promise<void>((resolve) => {
			if (options?.signal?.aborted) return resolve();
			const cancel = () => resolve();
			options?.signal?.addEventListener("abort", cancel, { once: true });
			void promise.then(() => {
				options?.signal?.removeEventListener("abort", cancel);
				resolve();
			});
		});
		return fauxAssistantMessage(responseText);
	};
	return { release, response };
}

async function setup(
	options: {
		limits?: OrchestratorOptions["limits"];
		manager?: SessionManager;
		response?: (index: number) => FauxResponseStep[];
		configureChild?: (child: Harness) => void;
		initialActiveToolNames?: string[];
		resolvePlannerStep?: OrchestratorOptions["resolvePlannerStep"];
		resolveWorktree?: OrchestratorOptions["resolveWorktree"];
		models?: FauxModelDefinition[];
		useDefaultChildSessions?: boolean;
	} = {},
) {
	const projectCwd = options.manager ? undefined : mkdtempSync(join(tmpdir(), "pi-task-scheduler-project-"));
	if (projectCwd) temporaryDirs.push(projectCwd);
	const root = await createHarness({
		sessionManager: options.manager ?? SessionManager.inMemory(projectCwd),
		initialActiveToolNames: options.initialActiveToolNames,
		models: options.models,
	});
	harnesses.push(root);
	root.setResponses(Array.from({ length: 80 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const childPrompts: string[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
		limits: options.limits,
		resolvePlannerStep: options.resolvePlannerStep,
		resolveWorktree: options.resolveWorktree,
		...(options.useDefaultChildSessions
			? {}
			: {
					createChildSession: async ({ sessionManager, systemPrompt }) => {
						if (systemPrompt) childPrompts.push(systemPrompt);
						const child = await createHarness({
							sessionManager,
							initialActiveToolNames: options.initialActiveToolNames,
						});
						harnesses.push(child);
						options.configureChild?.(child);
						child.setResponses(options.response?.(children.length) ?? [fauxAssistantMessage("child result")]);
						children.push(child);
						return child.session;
					},
				}),
	});
	const delegate = orchestrator.scheduler.delegate.bind(orchestrator.scheduler);
	orchestrator.scheduler.delegate = (request, signal) => delegate(withTestPacket(request), signal);
	orchestrators.push(orchestrator);
	return { root, children, childPrompts, orchestrator, scheduler: orchestrator.scheduler };
}

// A plain session (no orchestration) with the SDK's `subagents` container, as non-orchestrator
// agents get it from createSessionHost.
async function plainSubagentSetup() {
	const projectCwd = mkdtempSync(join(tmpdir(), "pi-task-scheduler-plain-subagents-"));
	temporaryDirs.push(projectCwd);
	const root = await createHarness({ sessionManager: SessionManager.inMemory(projectCwd) });
	harnesses.push(root);
	root.setResponses(Array.from({ length: 80 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const { host } = await createSessionHost({
		session: root.session,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			children.push(child);
			child.setResponses([fauxAssistantMessage("child result")]);
			return child.session;
		},
	});
	plainHosts.push(host);
	return { root, children, host };
}

function recordHostCreate(): CreateChildSessionOptions[] {
	const calls: CreateChildSessionOptions[] = [];
	const original = SessionHost.prototype.create;
	vi.spyOn(SessionHost.prototype, "create").mockImplementation(function (
		this: SessionHost,
		options: CreateChildSessionOptions,
	) {
		calls.push({ ...options });
		return original.call(this, options);
	});
	return calls;
}

async function finished(scheduler: Orchestrator["scheduler"], id: string, status: Assignment["status"] = "completed") {
	await vi.waitFor(() => expect(scheduler.inspect(id).status, JSON.stringify(scheduler.inspect(id))).toBe(status));
	return scheduler.inspect(id);
}

describe("orchestrator task scheduling", () => {
	it("keeps root-only inspection and worktree controls out of every child role", () => {
		for (const role of ["scout", "planner", "worker", "reviewer"] as const) {
			const tools = childRoleTools(role, () => ["read", "edit", "worktree", "child_observe"]);
			expect(tools).not.toContain("worktree");
			expect(tools).not.toContain("child_observe");
		}
	});

	it("keeps the literal task entry customType and loads legacy reported snapshots", async () => {
		// The TASK_ENTRY customType is on-disk data. Renaming it makes every persisted task
		// invisible to list(), which skips entries with a mismatched customType silently.
		expect(TASK_ENTRY).toBe("vanora.orchestrator.task");
		const { scheduler, root } = await setup();
		const legacy = {
			id: "legacy-reported-task",
			ownerId: root.session.sessionId,
			request: { role: "scout", task: "legacy reported work" },
			status: "reported",
			attempt: 1,
			message: "legacy reported work",
		};
		root.sessionManager.appendCustomEntry("vanora.orchestrator.task", legacy);
		expect(scheduler.inspect(legacy.id).status).toBe("completed");
	});

	it("accepts legacy reported snapshots and completed snapshots", () => {
		const snapshot = {
			id: "task-1",
			ownerId: "root-1",
			request: { role: "scout", task: "inspect parser" },
			status: "reported",
			attempt: 1,
			message: "inspect parser",
		};
		expect(Value.Check(AssignmentSchema, snapshot)).toBe(true);
		expect(Value.Check(AssignmentSchema, { ...snapshot, status: "completed" })).toBe(true);
		expect(Value.Check(AssignmentSchema, { ...snapshot, status: "awaiting_confirmation" })).toBe(false);
	});

	it("repairs a persisted assignment whose status value was removed", async () => {
		const owner = await createHarness();
		harnesses.push(owner);
		// A snapshot written before the blocked -> stalled rename; the schema no longer accepts it.
		owner.sessionManager.appendCustomEntry(TASK_ENTRY, {
			id: "legacy-blocked-task",
			ownerId: owner.session.sessionId,
			request: { role: "scout", task: "legacy stalled work" },
			status: "blocked",
			attempt: 1,
			message: "legacy stalled work",
			error: "A dependency did not complete",
		});
		const snapshot = SessionManager.inMemory(
			owner.tempDir,
			undefined,
			structuredClone([owner.sessionManager.getHeader()!, ...owner.sessionManager.getEntries()]),
		);
		const recovered = await setup({ manager: snapshot });
		expect(recovered.scheduler.inspect("legacy-blocked-task")).toMatchObject({
			status: "interrupted",
			error: "Work interrupted; continue explicitly to resume.",
		});
	});

	it("does not overwrite or archive a scout report after stopAll branch navigation", async () => {
		const gate = barrier();
		const { root, scheduler, children } = await setup({ response: () => [gate.response] });
		const anchor = root.sessionManager.appendCustomEntry("navigation.anchor", {});
		const task = await scheduler.delegate({ role: "scout", task: "inspect during navigation" });
		await vi.waitFor(() => expect(children).toHaveLength(1));
		await vi.waitFor(() => expect(scheduler.inspect(task.id).status).toBe("running"));
		const agentId = scheduler.inspect(task.id).agentId!;
		expect(scheduler.activeAttemptForAgent(agentId)?.id).toBe(task.id);
		await scheduler.stopAll();
		const cancelled = scheduler.inspect(task.id);
		expect(cancelled.status).toBe("cancelled");
		const cancelledLeaf = root.sessionManager.getLeafId()!;
		gate.release();
		root.sessionManager.branch(anchor);
		expect(scheduler.activeAttemptForAgent(agentId)).toBeUndefined();
		await vi.waitFor(() => expect(scheduler.list()).toEqual([]));
		root.sessionManager.branch(cancelledLeaf);
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		expect(scheduler.activeAttemptForAgent(agentId)).toBeUndefined();
		expect(existsSync(join(root.sessionManager.getCwd(), ".vanora", "findings"))).toBe(false);
	});

	it("archives cancelled scout partial output and leaves non-scout archive fields unset", async () => {
		const gate = barrier("partial scout report");
		const { root, scheduler, children } = await setup({
			response: () => [
				fauxAssistantMessage([fauxText("partial scout context"), fauxToolCall("todo", { action: "list" })], {
					stopReason: "toolUse",
				}),
				gate.response,
			],
		});
		const scout = await scheduler.delegate({ role: "scout", task: "cancel scout after partial report" });
		await vi.waitFor(() => expect(scheduler.inspect(scout.id).status).toBe("running"));
		await vi.waitFor(() => expect(children[0].faux.state.callCount).toBe(2));
		await scheduler.cancel(scout.id);
		await vi.waitFor(() =>
			expect(scheduler.inspect(scout.id)).toMatchObject({
				result: "partial scout context",
				scoutArchiveStatus: "complete",
			}),
		);
		const cancelledScout = scheduler.inspect(scout.id);
		expect(cancelledScout).toMatchObject({
			result: "partial scout context",
			scoutArchiveStatus: "complete",
		});
		const findingsTool = root.session.agent.state.tools.find((tool) => tool.name === "findings");
		if (!findingsTool) throw new Error("Root findings tool is missing");
		const listing = await findingsTool.execute("test", { action: "list" }, undefined, undefined);
		const items = (listing.details as { items: Array<{ path: string; title: string }> }).items;
		const archived = items.filter((item) => item.title.includes("cancel scout after partial report"));
		expect(archived).toHaveLength(1);
		const inspected = await findingsTool.execute(
			"test",
			{ action: "inspect", path: archived[0]!.path },
			undefined,
			undefined,
		);
		expect(inspected.details).toMatchObject({ sourceTaskId: scout.id });
		const findings = inspected.details as {
			entries: Array<{ sourceStatus: string; finding: string }>;
		};
		expect(findings.entries).toHaveLength(1);
		expect(findings.entries[0]).toMatchObject({ sourceStatus: "cancelled" });
		expect(findings.entries[0]?.finding).toContain("[Partial execution material; status=cancelled");
		expect(findings.entries[0]?.finding).toContain("partial scout context");

		const worker = await scheduler.delegate({ role: "worker", task: "cancel worker without scout archive" });
		await vi.waitFor(() => expect(scheduler.inspect(worker.id).status).toBe("running"));
		await vi.waitFor(() => expect(children[1].faux.state.callCount).toBe(2));
		await scheduler.cancel(worker.id);
		await vi.waitFor(() => expect(scheduler.inspect(worker.id).result).toBe("partial scout context"));
		expect(scheduler.inspect(worker.id)).toMatchObject({ result: "partial scout context" });
		expect(scheduler.inspect(worker.id).scoutArchiveStatus).toBeUndefined();
		expect(scheduler.inspect(worker.id).scoutArchiveError).toBeUndefined();
	});

	it("discards async child creation that settles after navigating away and back", async () => {
		const root = await createHarness();
		harnesses.push(root);
		let releaseCreation!: () => void;
		let signalCreationStarted!: () => void;
		let signalFactoryReturned!: () => void;
		const creationGate = new Promise<void>((resolve) => {
			releaseCreation = resolve;
		});
		const creationStarted = new Promise<void>((resolve) => {
			signalCreationStarted = resolve;
		});
		const factoryReturned = new Promise<void>((resolve) => {
			signalFactoryReturned = resolve;
		});
		const orchestrator = await createOrchestrator({
			session: root.session,
			createChildSession: async ({ sessionManager }) => {
				signalCreationStarted();
				await creationGate;
				const child = await createHarness({ sessionManager });
				harnesses.push(child);
				child.setResponses([fauxAssistantMessage("fresh attempt")]);
				signalFactoryReturned();
				return child.session;
			},
		});
		orchestrators.push(orchestrator);
		const scheduler = orchestrator.scheduler;
		const anchor = root.sessionManager.appendCustomEntry("async-create.anchor", {});
		const assignment = scheduler.createAssignment({
			role: "scout",
			task: "create child during navigation",
			assignmentPacket: testAssignmentPacket("scout", "create child during navigation"),
		});
		await creationStarted;
		// The created assignment snapshot is persisted before child creation, so it can be located on
		// the branch and used to navigate back while the child factory is still parked.
		const createdEntry = root.sessionManager
			.getBranch()
			.findLast(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === TASK_ENTRY &&
					Value.Check(AssignmentSchema, entry.data) &&
					entry.data.status === "created",
			);
		if (!createdEntry) throw new Error("Created assignment snapshot was not saved");
		const createdId = scheduler.list()[0]?.id;
		if (!createdId) throw new Error("Created assignment was not listed");
		root.sessionManager.branch(anchor);
		root.sessionManager.branch(createdEntry.id);
		releaseCreation();
		await factoryReturned;
		await expect(assignment).rejects.toThrow("Session host is shutting down");
		await vi.waitFor(() => expect(scheduler.host.list(root.session.sessionId)).toHaveLength(0));
		expect(
			root.sessionManager.getEntries().some((entry) => entry.type === "custom" && entry.customType === HOST_CHILD),
		).toBe(false);
		// The interrupted creation leaves a readable created assignment with no child agent.
		const restored = scheduler.inspect(createdId);
		expect(restored.status).toBe("created");
		expect(restored.agentId).toBeUndefined();
	});

	it("reconciles a navigated-to running snapshot and allows explicit continuation", async () => {
		const gate = barrier();
		const { root, scheduler } = await setup({ response: () => [gate.response, fauxAssistantMessage("resumed")] });
		const anchor = root.sessionManager.appendCustomEntry("navigation.anchor", {});
		const task = await scheduler.delegate({ role: "scout", task: "resume after navigating back" });
		await vi.waitFor(() => expect(scheduler.inspect(task.id).status).toBe("running"));
		const runningEntry = root.sessionManager
			.getBranch()
			.findLast(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === TASK_ENTRY &&
					Value.Check(AssignmentSchema, entry.data) &&
					entry.data.id === task.id &&
					entry.data.status === "running",
			);
		if (!runningEntry) throw new Error("Running task snapshot was not persisted");
		await scheduler.stopAll();
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		gate.release();
		root.sessionManager.branch(runningEntry.id);
		scheduler.reconcileAfterTreeNavigation();
		expect(scheduler.inspect(task.id).status).toBe("interrupted");
		await scheduler.continue(task.id, "Resume from the previous branch");
		await finished(scheduler, task.id);
		expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" });
		root.sessionManager.branch(anchor);
	});

	it("settles child execution without a completion ceremony", async () => {
		const { scheduler } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect completion evidence" });
		const completed = await finished(scheduler, task.id);
		expect(completed.status).toBe("completed");
	});

	it("keeps todo progress separate from assignment completion", async () => {
		const { scheduler } = await setup({
			response: () => [
				fauxAssistantMessage([fauxToolCall("todo", { todos: [{ content: "run checks", status: "completed" }] })], {
					stopReason: "toolUse",
				}),
				fauxAssistantMessage("Checks pass; the parser behavior matches the requested scope."),
			],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the patch under review" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "verify patch",
			assignmentPacket: testAssignmentPacket("reviewer", "verify patch", target.id),
		});
		await finished(scheduler, task.id);
		const completed = scheduler.inspect(task.id);
		expect(completed.status).toBe("completed");
		const child = scheduler.host.session(completed.agentId!);
		expect(latestTodos(child.sessionManager.getBranch())).toEqual([{ content: "run checks", status: "completed" }]);
	});

	it("allows a source-only review without forcing a validation command", async () => {
		const { scheduler, children } = await setup({
			response: () => [fauxAssistantMessage("Source review completed.")],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "inspect the patch and source",
			assignmentPacket: testAssignmentPacket("reviewer", "inspect the patch and source", target.id),
		});
		await finished(scheduler, task.id);
		const child = children[1];
		expect(
			child.sessionManager
				.getBranch()
				.some(
					(entry) =>
						entry.type === "message" &&
						entry.message.role === "assistant" &&
						entry.message.content.some((part) => part.type === "toolCall" && part.name === "validation"),
				),
		).toBe(false);
		// A passed review needs a recorded successful validation run, so the source-only
		// review cannot be recorded as passed on its own.
		expect(() =>
			scheduler.recordReviewOutcome(task.id, "passed", ["patch scope"], ["Reviewed the parser path."]),
		).toThrow("must cite a validation call recorded on this attempt");
		const at = new Date().toISOString();
		scheduler.recordValidation(task.id, {
			callId: "review-check",
			profile: "check",
			termination: "exited",
			exitCode: 0,
			snapshotStable: true,
			startedAt: at,
			finishedAt: at,
		});
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["patch scope"],
			["Reviewed the parser path."],
			[],
			"review-check",
		);
		expect(scheduler.inspect(task.id)).toMatchObject({
			status: "completed",
			reviewOutcome: "passed",
		});
	});

	it("refuses a reviewer whose reviewed attempt is not completed", async () => {
		const { scheduler } = await setup({
			configureChild: initializeValidationRepo,
			response: () => [fauxAssistantMessage("worker finished")],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		expect(["running", "queued"]).toContain(scheduler.inspect(target.id).status);
		await expect(
			scheduler.delegate({
				role: "reviewer",
				task: "review the running patch",
				assignmentPacket: testAssignmentPacket("reviewer", "review the running patch", target.id),
			}),
		).rejects.toThrow("only a completed attempt can be reviewed");
	});

	it("records the last passing citation for a passed verdict even when a later one failed", async () => {
		const { scheduler } = await setup({
			configureChild: initializeValidationRepo,
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("worker finished")]
					: [
							fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
								stopReason: "toolUse",
							}),
							fauxAssistantMessage("Review complete; diff-check passed."),
						],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "review the patch",
			assignmentPacket: testAssignmentPacket("reviewer", "review the patch", target.id),
		});
		await finished(scheduler, task.id);
		const completed = scheduler.inspect(task.id);
		const child = scheduler.host.session(completed.agentId!);
		const branch = child.sessionManager.getBranch();
		const call = branch
			.flatMap((entry) =>
				entry.type === "message" && entry.message.role === "assistant"
					? entry.message.content.filter((part) => part.type === "toolCall" && part.name === "validation")
					: [],
			)
			.at(-1);
		if (!call || call.type !== "toolCall") throw new Error("Faux reviewer did not call validation");
		// A later run that reported an issue cites the failed call after the passing one.
		scheduler.recordValidation(task.id, {
			callId: "v-issue",
			profile: "diff-check",
			termination: "exited",
			exitCode: 1,
			snapshotStable: true,
			startedAt: new Date().toISOString(),
			finishedAt: new Date().toISOString(),
		});
		expect(() =>
			scheduler.recordReviewOutcome(
				task.id,
				"passed",
				["diff-check"],
				[{ claim: "the last run found a whitespace issue", validationCallId: "v-issue" }],
				[],
				"v-issue",
			),
		).toThrow(/did not pass/);
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["diff-check"],
			[
				{ claim: "diff-check passed", validationCallId: call.id },
				{ claim: "the last run found a whitespace issue", validationCallId: "v-issue" },
			],
		);
		const reviewed = scheduler.inspect(task.id);
		expect(reviewed.reviewOutcome).toBe("passed");
		expect(reviewed.validationCallId).toBe(call.id);
	});

	it("requires a real persisted validation call/result when a reviewer cites one", async () => {
		const { scheduler } = await setup({
			configureChild: initializeValidationRepo,
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("worker finished")]
					: index === 1
						? [fauxAssistantMessage("Review complete without running validation.")]
						: [
								fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
									stopReason: "toolUse",
								}),
								fauxAssistantMessage("Review complete; diff-check passed."),
							],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const noValidationTask = await scheduler.delegate({
			role: "reviewer",
			task: "review without validation",
			assignmentPacket: testAssignmentPacket("reviewer", "review without validation", target.id),
		});
		await finished(scheduler, noValidationTask.id);
		expect(() =>
			scheduler.recordReviewOutcome(
				noValidationTask.id,
				"passed",
				["source review"],
				["validation call fabricated"],
				[],
				"fake-call",
			),
		).toThrow("validation call recorded on this attempt");
		scheduler.recordReviewOutcome(
			noValidationTask.id,
			"incomplete",
			["source review"],
			[],
			["runtime checks not run"],
		);
		expect(scheduler.inspect(noValidationTask.id)).toMatchObject({
			status: "completed",
			reviewOutcome: "incomplete",
		});
		const noExitChild = scheduler.host.session(scheduler.inspect(noValidationTask.id).agentId!);
		const abortedCall = fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
			stopReason: "toolUse",
		});
		const abortedCallId = abortedCall.content.find((part) => part.type === "toolCall")?.id;
		if (!abortedCallId) throw new Error("Could not construct aborted validation call");
		noExitChild.sessionManager.appendMessage(abortedCall);
		noExitChild.sessionManager.appendMessage({
			role: "toolResult",
			toolCallId: abortedCallId,
			toolName: "validation",
			content: [{ type: "text", text: "Validation aborted before a command exited" }],
			isError: true,
			timestamp: Date.now(),
		});
		scheduler.recordReviewOutcome(
			noValidationTask.id,
			"issues_found",
			["source review"],
			["The validation process was aborted before exit."],
			["validation did not finish"],
		);
		expect(scheduler.inspect(noValidationTask.id)).toMatchObject({
			status: "completed",
			reviewOutcome: "issues_found",
		});

		const task = await scheduler.delegate({
			role: "reviewer",
			task: "review the patch",
			assignmentPacket: testAssignmentPacket("reviewer", "review the patch", target.id),
		});
		await finished(scheduler, task.id);
		const completed = scheduler.inspect(task.id);
		const child = scheduler.host.session(completed.agentId!);
		const branch = child.sessionManager.getBranch();
		const call = branch
			.flatMap((entry) =>
				entry.type === "message" && entry.message.role === "assistant"
					? entry.message.content.filter((part) => part.type === "toolCall" && part.name === "validation")
					: [],
			)
			.at(-1);
		if (!call || call.type !== "toolCall") throw new Error("Faux reviewer did not call validation");
		const result = branch.find(
			(entry) =>
				entry.type === "message" &&
				entry.message.role === "toolResult" &&
				entry.message.toolCallId === call.id &&
				entry.message.toolName === "validation",
		);
		expect(result).toBeDefined();
		expect(() =>
			scheduler.recordReviewOutcome(task.id, "passed", ["diff-check"], ["fabricated"], [], "fake-call"),
		).toThrow("validation call recorded on this attempt");
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["diff-check"],
			["diff-check completed successfully"],
			[],
			call.id,
		);
		const reviewed = scheduler.inspect(task.id);
		expect(reviewed.status).toBe("completed");
		expect(reviewed.reviewOutcome).toBe("passed");
		expect(reviewed.validationCallId).toBe(call.id);
	});

	it("persists attempt validation provenance under the literal taskId key and resolves it", async () => {
		// TASK_ATTEMPT_ENTRY has no schema. findValidationResult reads data.taskId with ad-hoc
		// in-checks, so renaming this persisted key makes every attempt silently unresolvable.
		expect(TASK_ATTEMPT_ENTRY).toBe("vanora.orchestrator.attempt");
		const { scheduler, root } = await setup({
			configureChild: initializeValidationRepo,
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("worker finished")]
					: [
							fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
								stopReason: "toolUse",
							}),
							fauxAssistantMessage("Review complete; diff-check passed."),
						],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "review with persisted attempt",
			assignmentPacket: testAssignmentPacket("reviewer", "review with persisted attempt", target.id),
		});
		await finished(scheduler, task.id);
		const completed = scheduler.inspect(task.id);
		const child = scheduler.host.session(completed.agentId!);
		const branch = child.sessionManager.getBranch();
		const attemptEntry = branch.find(
			(entry) => entry.type === "custom" && entry.customType === "vanora.orchestrator.attempt",
		);
		if (attemptEntry?.type !== "custom") throw new Error("Attempt entry was not persisted");
		const data = attemptEntry.data as Record<string, unknown>;
		expect(Object.keys(data).sort()).toEqual([
			"agentId",
			"anchorId",
			"attempt",
			"navigationGeneration",
			"ownerId",
			"taskId",
		]);
		// The value stored under the frozen key is the assignment id, not a TaskGroup id.
		expect(data.taskId).toBe(task.id);
		expect(data.ownerId).toBe(root.session.sessionId);
		expect(data.agentId).toBe(completed.agentId);
		expect(data).not.toHaveProperty("assignmentId");
		const call = branch
			.flatMap((entry) =>
				entry.type === "message" && entry.message.role === "assistant"
					? entry.message.content.filter((part) => part.type === "toolCall" && part.name === "validation")
					: [],
			)
			.at(-1);
		if (!call || call.type !== "toolCall") throw new Error("Faux reviewer did not call validation");
		// A successful resolution proves findValidationResult matched the persisted taskId key.
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["diff-check"],
			["diff-check completed successfully"],
			[],
			call.id,
		);
		expect(scheduler.inspect(task.id).validationCallId).toBe(call.id);
	});

	it("persists dispatch entries under the literal taskId key", async () => {
		// TASK_DISPATCH is counted by customType and its data is read without a schema. The key
		// rename would silently stop matching persisted dispatches while new writes look fine.
		const { scheduler, root } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect dispatch persistence" });
		await finished(scheduler, task.id);
		const dispatches = root.sessionManager
			.getEntries()
			.filter((entry) => entry.type === "custom" && entry.customType === "vanora.orchestrator.dispatch");
		expect(dispatches).toHaveLength(1);
		const dispatch = dispatches[0];
		if (dispatch?.type !== "custom") throw new Error("Dispatch entry was not persisted");
		const data = dispatch.data as Record<string, unknown>;
		expect(Object.keys(data).sort()).toEqual(["ownerId", "taskId"]);
		// The dispatch payload stores the assignment id under the frozen taskId key.
		expect(data.taskId).toBe(task.id);
		expect(data.ownerId).toBe(root.session.sessionId);
		expect(data).not.toHaveProperty("assignmentId");
	});

	it("does not reuse validation output from a previous task attempt", async () => {
		const { scheduler } = await setup({
			configureChild: initializeValidationRepo,
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("worker finished")]
					: [
							fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
								stopReason: "toolUse",
							}),
							fauxAssistantMessage("Attempt one verified the patch."),
							fauxAssistantMessage("Attempt two did not run validation."),
						],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "review across attempts",
			assignmentPacket: testAssignmentPacket("reviewer", "review across attempts", target.id),
		});
		await finished(scheduler, task.id);
		const firstAttempt = scheduler.inspect(task.id);
		const child = scheduler.host.session(firstAttempt.agentId!);
		const firstCall = child.sessionManager
			.getBranch()
			.flatMap((entry) =>
				entry.type === "message" && entry.message.role === "assistant"
					? entry.message.content.filter((part) => part.type === "toolCall" && part.name === "validation")
					: [],
			)
			.at(-1);
		if (!firstCall || firstCall.type !== "toolCall") throw new Error("Attempt one validation call missing");
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["attempt one scope"],
			["attempt one evidence"],
			[],
			firstCall.id,
		);
		expect(scheduler.inspect(task.id).validations).toHaveLength(1);
		await scheduler.continue(task.id, "Re-review after changes");
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		expect(scheduler.inspect(task.id)).toMatchObject({
			reviewOutcome: undefined,
			reviewScope: undefined,
			reviewEvidence: undefined,
			reviewNotRun: undefined,
			validationCallId: undefined,
		});
		// Old attempts' runs must not endorse the new attempt's code: continue() drops them.
		expect(scheduler.inspect(task.id).validations ?? []).toHaveLength(0);
		// A new attempt also drops the reviewer's target link, so a stale validation call cannot be reused
		// through this reviewer row at all: a fresh reviewer assignment is required.
		expect(() =>
			scheduler.recordReviewOutcome(
				task.id,
				"passed",
				["current patch"],
				["stale attempt evidence"],
				[],
				firstCall.id,
			),
		).toThrow("reviewer assignment with a reviewedAssignmentId");
	});

	it("allows a source-based issues_found judgment despite non-zero validation output", async () => {
		const validationCwd = mkdtempSync(join(tmpdir(), "orchestrator-validation-"));
		temporaryDirs.push(validationCwd);
		// Both the worker and the reviewer child share one cwd, so initialize the baseline repository once.
		let initialized = false;
		const { scheduler } = await setup({
			manager: SessionManager.inMemory(validationCwd),
			configureChild: (child) => {
				if (initialized) return;
				initialized = true;
				const cwd = child.sessionManager.getCwd();
				execFileSync("git", ["init"], { cwd, stdio: "ignore" });
				execFileSync("git", ["config", "user.email", "test@example.com"], { cwd });
				execFileSync("git", ["config", "user.name", "Test"], { cwd });
				const file = join(cwd, "check.txt");
				writeFileSync(file, "clean\n");
				execFileSync("git", ["add", "-f", "check.txt"], { cwd });
				execFileSync(
					"git",
					[
						"-c",
						"user.name=Test",
						"-c",
						"user.email=test@example.com",
						"-c",
						"commit.gpgsign=false",
						"commit",
						"-m",
						"baseline",
					],
					{ cwd, stdio: "ignore" },
				);
				writeFileSync(file, "trailing whitespace \n");
				expect(() => execFileSync("git", ["diff", "--check"], { cwd })).toThrow();
			},
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("worker finished")]
					: [
							fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
								stopReason: "toolUse",
							}),
							fauxAssistantMessage("Review found trailing whitespace."),
						],
		});
		const target = await scheduler.delegate({ role: "worker", task: "implement the reviewed patch" });
		await finished(scheduler, target.id);
		const task = await scheduler.delegate({
			role: "reviewer",
			task: "check whitespace",
			assignmentPacket: testAssignmentPacket("reviewer", "check whitespace", target.id),
		});
		await finished(scheduler, task.id);
		const completed = scheduler.inspect(task.id);
		const child = scheduler.host.session(completed.agentId!);
		const call = child.sessionManager
			.getBranch()
			.flatMap((entry) =>
				entry.type === "message" && entry.message.role === "assistant"
					? entry.message.content.filter((part) => part.type === "toolCall" && part.name === "validation")
					: [],
			)
			.at(-1);
		if (!call || call.type !== "toolCall") throw new Error("Validation call missing");
		const result = child.sessionManager
			.getBranch()
			.find(
				(entry) =>
					entry.type === "message" && entry.message.role === "toolResult" && entry.message.toolCallId === call.id,
			);
		if (!result || result.type !== "message" || result.message.role !== "toolResult") {
			throw new Error("Validation result missing");
		}
		expect(result.message.details).toMatchObject({
			termination: "exited",
			exitCode: 2,
			profile: "diff-check",
			assignmentId: task.id,
			attempt: 1,
		});
		scheduler.recordReviewOutcome(
			task.id,
			"issues_found",
			["whitespace validation"],
			["diff-check reported trailing whitespace"],
			[],
			call.id,
		);
		expect(scheduler.inspect(task.id)).toMatchObject({
			status: "completed",
			reviewOutcome: "issues_found",
		});
	});

	it.each([false, true])(
		"isolates failing UI listeners when the error observer also fails: %s",
		async (failingObserver) => {
			const { scheduler, root } = await setup();
			const errors = vi.fn();
			root.session.extensionRunner.onError(errors);
			if (failingObserver) {
				root.session.extensionRunner.onError(() => {
					throw new Error("error observer failed");
				});
			}
			scheduler.subscribe(() => {
				throw new Error("UI failed");
			});
			const task = await scheduler.delegate({ role: "scout", task: "inspect code" });
			await finished(scheduler, task.id);
			expect(errors).toHaveBeenCalledWith(expect.objectContaining({ error: "UI failed" }));
		},
	);

	it.each(["scout", "planner", "reviewer", "worker"] as const)(
		"creates a new task for identical running tasks for %s",
		async (role) => {
			const gate = barrier();
			const { root, scheduler, children } = await setup({ response: () => [gate.response] });
			// A reviewer can only be created against a persisted worker or planner assignment.
			const target = role === "reviewer" ? persistedTask(root, "review-target", "completed") : undefined;
			const packet = testAssignmentPacket(role, "Inspect parser edge cases", target?.id);
			const first = await scheduler.delegate({ role, task: "Inspect parser edge cases", assignmentPacket: packet });
			const second = await scheduler.delegate({ role, task: "Inspect parser edge cases", assignmentPacket: packet });
			expect(second.id).not.toBe(first.id);
			expect(second).not.toHaveProperty("reused");
			expect(scheduler.list().filter((task) => task.id !== target?.id)).toHaveLength(2);
			await vi.waitFor(() => expect(children).toHaveLength(2));
			gate.release();
			await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
		},
	);

	it.each([
		["inspect parser", "investigate database schema"],
		["inspect parser cache", "parser cache errors"],
		["!!!", "inspect parser"],
	])("keeps distinct targets independent: %s / %s", async (firstText, secondText) => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: firstText });
		const second = await scheduler.delegate({ role: "scout", task: secondText });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it("keeps read and write tasks separate even for identical text", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "worker", task: "inspect parser" });
		expect(second.id).not.toBe(first.id);
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it("creates separate tasks for identical requests", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		expect(second.id).not.toBe(first.id);
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it("requires a complete role packet before creating an agent session", async () => {
		const { root, scheduler, children } = await setup();
		for (const role of ["scout", "planner", "worker", "reviewer"] as const) {
			await expect(
				scheduler.createAssignment({
					role,
					task: `assign ${role}`,
					...(role === "worker" ? { skipPlanningReason: "trivial scheduling assertion" } : {}),
				}),
			).rejects.toThrow("structured assignment packet");
			expect(children).toHaveLength(0);
		}
		for (const role of ["scout", "planner", "worker", "reviewer"] as const) {
			const target = role === "reviewer" ? persistedTask(root, "review-target", "completed") : undefined;
			const assignment = await scheduler.createAssignment({
				role,
				task: `assign ${role}`,
				...(role === "worker" ? { skipPlanningReason: "trivial scheduling assertion" } : {}),
				assignmentPacket: testAssignmentPacket(role, `assign ${role}`, target?.id),
			});
			expect(assignment.status).toBe("created");
		}
		expect(children).toHaveLength(4);
		expect(children.every((child) => child.faux.state.callCount === 0)).toBe(true);
	});

	it("requires a skipPlanningReason before creating a direct worker assignment", async () => {
		const { scheduler, children } = await setup();
		await expect(
			scheduler.createAssignment({
				role: "worker",
				task: "direct worker without planning declaration",
				assignmentPacket: testAssignmentPacket("worker", "direct worker without planning declaration"),
			}),
		).rejects.toThrow("explicit skipPlanningReason");
		expect(children).toHaveLength(0);

		const assignment = await scheduler.createAssignment({
			role: "worker",
			task: "direct worker with planning declaration",
			skipPlanningReason: "trivial scheduling assertion",
			assignmentPacket: testAssignmentPacket("worker", "direct worker with planning declaration"),
		});
		expect(assignment.skipPlanningReason).toBe("trivial scheduling assertion");
		expect(children).toHaveLength(1);
	});

	it("rejects blocked planner steps while allowing unrelated ready steps", async () => {
		const steps = new Map([
			["needs-decision", plannerStep("needs-decision", "needs_root_decision")],
			["independent", plannerStep("independent")],
			["downstream", plannerStep("downstream", "ready", ["needs-decision"])],
		]);
		const { scheduler, children } = await setup({
			resolvePlannerStep: async (_path, stepId) => steps.get(stepId),
		});
		const plannerPath = ".vanora/plans/plan.md";
		await expect(
			scheduler.createAssignment({
				role: "worker",
				task: "execute plan",
				plannerPath,
				planStepId: "needs-decision",
			}),
		).rejects.toThrow("needs a root decision");
		await expect(
			scheduler.createAssignment({ role: "worker", task: "execute plan", plannerPath, planStepId: "downstream" }),
		).rejects.toThrow("depends on blocked step");
		const assignment = await scheduler.createAssignment({
			role: "worker",
			task: "execute plan",
			plannerPath,
			planStepId: "independent",
		});
		expect(assignment.assignmentPacket).toMatchObject({
			role: "worker",
			goal: "Implement independent",
			dependencies: [],
		});
		expect(assignment.message).toContain('"planStepId":"independent"');
		expect(children).toHaveLength(1);
	});

	it("unlocks a planner dependency only after every assignment for its step completes", async () => {
		const steps = new Map([
			["base", plannerStep("base")],
			["next", plannerStep("next", "ready", ["base"])],
		]);
		const { scheduler } = await setup({ resolvePlannerStep: async (_path, stepId) => steps.get(stepId) });
		const plannerPath = ".vanora/plans/plan.md";
		const first = await scheduler.createAssignment({
			role: "worker",
			task: "execute plan",
			plannerPath,
			planStepId: "base",
		});
		const second = await scheduler.createAssignment({
			role: "worker",
			task: "execute plan",
			plannerPath,
			planStepId: "base",
		});
		await scheduler.sendAssignment(first.id);
		await finished(scheduler, first.id);
		// A completed step no longer releases its dependents: the attempt needs a passing review.
		await expect(
			scheduler.createAssignment({ role: "worker", task: "execute plan", plannerPath, planStepId: "next" }),
		).rejects.toThrow("which has not passed review");
		await scheduler.sendAssignment(second.id);
		await finished(scheduler, second.id);
		await completeAssignmentWithReview(scheduler, first.id);
		await completeAssignmentWithReview(scheduler, second.id);
		const next = await scheduler.createAssignment({
			role: "worker",
			task: "execute plan",
			plannerPath,
			planStepId: "next",
		});
		expect(next).toMatchObject({
			status: "created",
			assignmentPacket: { dependencies: ["base"] },
		});
	});

	it.each(["completed", "stalled", "cancelled"] as const)("does not reuse %s tasks", async (status) => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [
							status === "cancelled"
								? gate.response
								: fauxAssistantMessage("first result", {
										stopReason: status === "stalled" ? "error" : "stop",
										errorMessage: status === "stalled" ? "invalid input" : undefined,
									}),
						]
					: [fauxAssistantMessage("new result")],
		});
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		if (status === "cancelled") {
			await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
			await scheduler.cancel(first.id);
		}
		await finished(scheduler, first.id, status);
		const second = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await finished(scheduler, second.id);
		expect(children).toHaveLength(2);
		gate.release();
	});

	it("starts dependency-blocked work without model polling when dependencies report", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) => (index === 0 ? [gate.response] : [fauxAssistantMessage("done")]),
		});
		const blocker = await scheduler.delegate({ role: "scout", task: "inspect upstream" });
		await vi.waitFor(() => expect(children).toHaveLength(1));
		const tasks = await Promise.all(
			[1, 2].map((index) =>
				scheduler.delegate({ role: "scout", task: `inspect ${index}`, dependsOn: [blocker.id] }),
			),
		);
		await vi.waitFor(() => expect(children).toHaveLength(3));
		expect(tasks.map((task) => scheduler.inspect(task.id).status)).toEqual(["queued", "queued"]);
		gate.release();
		await Promise.all([finished(scheduler, blocker.id), ...tasks.map((task) => finished(scheduler, task.id))]);
		expect(children).toHaveLength(3);
	});

	it("reserves the running task before a listener delegates more work", async () => {
		const gate = barrier();
		let running = 0;
		let peak = 0;
		const { scheduler, children } = await setup({
			response: () => [
				async (context, options, state, model) => {
					running++;
					peak = Math.max(peak, running);
					try {
						return await gate.response(context, options, state, model);
					} finally {
						running--;
					}
				},
			],
		});
		let reentered = false;
		let nested: Promise<Assignment> | undefined;
		scheduler.subscribe((event) => {
			if (event.type === "task" && event.task.status === "running" && !reentered) {
				reentered = true;
				nested = scheduler.delegate({ role: "scout", task: "nested inspection" });
			}
		});
		const first = await scheduler.delegate({ role: "scout", task: "initial inspection" });
		const second = await nested!;
		try {
			await vi.waitFor(() => expect(running).toBe(2));
			expect(scheduler.inspect(second.id).status).toBe("running");
			expect(children).toHaveLength(2);
		} finally {
			gate.release();
		}
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
		expect(children).toHaveLength(2);
		expect(peak).toBe(2);
	});

	it.each(["cancel", "stopAll"] as const)("settles a run when a running listener calls %s", async (operation) => {
		const { scheduler, children, root } = await setup();
		let cancellation: Promise<unknown> | undefined;
		let cancelled = false;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "running" || cancelled) return;
			cancelled = true;
			cancellation = operation === "cancel" ? scheduler.cancel(event.task.id) : scheduler.stopAll();
		});
		const task = await scheduler.delegate({ role: "scout", task: "cancel before creation" });
		await cancellation;
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		expect(children).toHaveLength(1);
		expect(root.faux.state.callCount).toBe(0);
		const next = await scheduler.delegate({ role: "scout", task: "work after cancellation" });
		await finished(scheduler, next.id);
		expect(children).toHaveLength(2);
	});

	it("does not send work cancelled by the child-identity notification", async () => {
		const { scheduler, children } = await setup();
		let cancellation: Promise<Assignment> | undefined;
		scheduler.subscribe((event) => {
			if (event.type === "task" && event.task.status === "running" && event.task.agentId && !cancellation) {
				cancellation = scheduler.cancel(event.task.id);
			}
		});
		const task = await scheduler.delegate({ role: "scout", task: "cancel before prompt" });
		await finished(scheduler, task.id, "cancelled");
		await cancellation;
		expect(children).toHaveLength(1);
		expect(children[0].faux.state.callCount).toBe(0);
		const next = await scheduler.delegate({ role: "scout", task: "new inspection" });
		await finished(scheduler, next.id);
		expect(children).toHaveLength(2);
	});

	it("installs the stop barrier before cancellation listeners can reenter", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const task = await scheduler.delegate({ role: "scout", task: "running inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		let recursive: Promise<void> | undefined;
		let dispatch: Promise<Assignment> | undefined;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "cancelled") return;
			recursive = scheduler.stopAll();
			dispatch = scheduler.delegate({ role: "scout", task: "must not start while stopping" });
			void dispatch.catch(() => undefined);
		});
		const stopping = scheduler.stopAll();
		await stopping;
		expect(recursive).toBe(stopping);
		await expect(dispatch).rejects.toThrow("stopping");
		expect(scheduler.list()).toHaveLength(1);
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		expect(children).toHaveLength(1);
		gate.release();
	});

	it.each(["cancel", "stopAll"] as const)(
		"refreshes queued tasks after a running listener calls %s",
		async (operation) => {
			const gate = barrier();
			const { scheduler, children } = await setup({
				response: (index) => (index === 0 ? [gate.response] : [fauxAssistantMessage("done")]),
			});
			const upstream = await scheduler.delegate({ role: "scout", task: "upstream inspection" });
			const first = await scheduler.delegate({ role: "scout", task: "first dependent", dependsOn: [upstream.id] });
			const second = await scheduler.delegate({
				role: "scout",
				task: "cancelled dependent",
				dependsOn: [upstream.id],
			});
			const running: string[] = [];
			let cancellation: Promise<unknown> | undefined;
			scheduler.subscribe((event) => {
				if (event.type !== "task" || event.task.status !== "running") return;
				running.push(event.task.id);
				if (event.task.id === first.id) {
					cancellation = operation === "cancel" ? scheduler.cancel(second.id) : scheduler.stopAll();
				}
			});
			gate.release();
			await vi.waitFor(() => expect(cancellation).toBeDefined());
			await cancellation;
			await finished(scheduler, first.id, operation === "cancel" ? "completed" : "cancelled");
			expect(scheduler.inspect(second.id).status).toBe("cancelled");
			expect(running).not.toContain(second.id);
			expect(children).toHaveLength(3);
		},
	);

	it.each(["delegate", "dependency release"] as const)(
		"cleans up active state after a running-state write fails during %s",
		async (trigger) => {
			const gate = barrier();
			const { scheduler, children, root } = await setup({
				response: () => (trigger === "dependency release" ? [gate.response] : [fauxAssistantMessage("done")]),
			});
			let blocker: Assignment | undefined;
			if (trigger === "dependency release") {
				blocker = await scheduler.delegate({ role: "scout", task: "hold dependency" });
				await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
			}
			const errors = vi.fn();
			scheduler.subscribe((event) => {
				if (event.type === "error") errors(event.error);
			});
			const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
			let injected = false;
			const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
				if (
					type === TASK_ENTRY &&
					typeof data === "object" &&
					data !== null &&
					"status" in data &&
					data.status === "running" &&
					!injected
				) {
					injected = true;
					throw new Error("running-state storage failed");
				}
				return append(type, data);
			});
			try {
				const dispatch = scheduler.delegate({
					role: "scout",
					task: "cannot start",
					...(blocker ? { dependsOn: [blocker.id] } : {}),
				});
				if (trigger === "delegate") {
					await expect(dispatch).rejects.toThrow("running-state storage failed");
				} else {
					const task = await dispatch;
					gate.release();
					if (blocker) await finished(scheduler, blocker.id);
					await finished(scheduler, task.id, "failed");
					await vi.waitFor(() => expect(errors).toHaveBeenCalledWith("running-state storage failed"));
				}
				await scheduler.stopAll();
				expect(injected).toBe(true);
				expect(scheduler.list().find((task) => task.request.task === "cannot start")).toMatchObject({
					status: "failed",
					error: "running-state storage failed",
				});
				expect(children).toHaveLength(trigger === "delegate" ? 1 : 2);
			} finally {
				storage.mockRestore();
				gate.release();
			}
			const next = await scheduler.delegate({ role: "scout", task: "work after storage recovers" });
			await finished(scheduler, next.id);
			expect(children).toHaveLength(trigger === "delegate" ? 2 : 3);
		},
	);

	it.each(["delegate", "dependency release"] as const)(
		"locks dispatch until runtime recreation when start and failure writes both fail during %s",
		async (trigger) => {
			const gate = barrier();
			const providerCalls: string[] = [];
			const directory = await createHarness();
			harnesses.push(directory);
			const original = await setup({
				manager: SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions")),
				response: () => [
					async (context, options, state, model) => {
						const text = context.messages.map(getMessageText).join("\n");
						providerCalls.push(text);
						return text.includes("hold dependency")
							? gate.response(context, options, state, model)
							: fauxAssistantMessage("done");
					},
				],
			});
			const { scheduler, root, children } = original;
			const earlier = await scheduler.delegate({ role: "scout", task: "earlier inspection" });
			await finished(scheduler, earlier.id);
			await root.session.waitForIdle();
			let blocker: Assignment | undefined;
			if (trigger === "dependency release") {
				blocker = await scheduler.delegate({ role: "scout", task: "hold dependency" });
				await vi.waitFor(() => expect(providerCalls).toHaveLength(2));
			}
			const errors = vi.fn();
			scheduler.subscribe((event) => {
				if (event.type === "error") errors(event.error);
			});
			const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
			let failedWrites = 0;
			const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
				if (
					type === TASK_ENTRY &&
					typeof data === "object" &&
					data !== null &&
					"status" in data &&
					(data.status === "running" || data.status === "failed")
				) {
					failedWrites++;
					throw new Error("persistent storage failure");
				}
				return append(type, data);
			});
			try {
				const dispatch = scheduler.delegate({
					role: "scout",
					task: "rejected inspection A",
					...(blocker ? { dependsOn: [blocker.id] } : {}),
				});
				if (trigger === "delegate") {
					await expect(dispatch).rejects.toThrow("persistent storage failure");
				} else {
					await dispatch;
					gate.release();
					if (blocker) await finished(scheduler, blocker.id);
					await vi.waitFor(() => expect(failedWrites).toBe(2));
				}
				// Let reservation cleanup and its follow-up pump run while storage still fails.
				await setImmediate();
				expect(failedWrites).toBe(2);
				expect(children).toHaveLength(trigger === "delegate" ? 2 : 3);
				expect(errors).toHaveBeenCalledWith("persistent storage failure");
			} finally {
				storage.mockRestore();
				gate.release();
			}
			const task = scheduler.list().find((item) => item.request.task === "rejected inspection A")!;
			expect(task.status).toBe("queued");
			let rejection: unknown;
			const unrelated = await scheduler
				.delegate({ role: "scout", task: "unrelated inspection B" })
				.catch((error: unknown) => {
					rejection = error;
				});
			if (unrelated) await finished(scheduler, unrelated.id);
			expect(providerCalls.some((text) => text.includes("rejected inspection A"))).toBe(false);
			expect(rejection).toMatchObject({ message: expect.stringContaining("recreate") });
			await expect(scheduler.continue(earlier.id, "unrelated feedback")).rejects.toThrow("recreate");
			await expect(scheduler.continue(task.id, "cannot resume A in the faulted runtime")).rejects.toThrow(
				"recreate",
			);
			const snapshot = SessionManager.inMemory(
				root.tempDir,
				undefined,
				structuredClone([root.sessionManager.getHeader()!, ...root.sessionManager.getEntries()]),
			);
			await scheduler.cancel(task.id);
			await scheduler.stopAll();
			await expect(
				scheduler.delegate({ role: "scout", task: "cannot unlock through cancellation" }),
			).rejects.toThrow("recreate");
			await original.orchestrator.dispose();
			const recovered = await setup({ manager: snapshot });
			expect(recovered.scheduler.inspect(task.id).status).toBe("interrupted");
			const next = await recovered.scheduler.delegate({ role: "scout", task: "work after recreation" });
			await finished(recovered.scheduler, next.id);
			expect(recovered.scheduler.inspect(task.id).status).toBe("interrupted");
			expect(recovered.children.slice(0, -1).every((child) => child.faux.state.callCount === 0)).toBe(true);
			await recovered.scheduler.continue(task.id, "explicitly resume inspection A");
			await finished(recovered.scheduler, task.id);
			const resumed = recovered.scheduler.host.session(recovered.scheduler.inspect(task.id).agentId!);
			expect(resumed.messages.map(getMessageText).join("\n")).toContain("explicitly resume inspection A");
			await root.session.waitForIdle();
			expect(providerCalls.some((text) => text.includes("rejected inspection A"))).toBe(false);
		},
	);

	it("settles cancellation and disposal errors while storage remains unavailable", async () => {
		const { scheduler, root, children, orchestrator } = await setup();
		const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
		let failedWrites = 0;
		const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
			if (
				type === TASK_ENTRY &&
				typeof data === "object" &&
				data !== null &&
				"status" in data &&
				(data.status === "running" || data.status === "failed" || data.status === "cancelled")
			) {
				if (data.status === "running" || data.status === "failed") failedWrites++;
				throw new Error("storage still unavailable");
			}
			return append(type, data);
		});
		try {
			await expect(scheduler.delegate({ role: "scout", task: "never execute" })).rejects.toThrow(
				"storage still unavailable",
			);
			await setImmediate();
			expect(failedWrites).toBe(2);
			const task = scheduler.list()[0];
			await expect(scheduler.cancel(task.id)).rejects.toThrow("storage still unavailable");
			await expect(scheduler.stopAll()).rejects.toThrow("storage still unavailable");
			await expect(scheduler.delegate({ role: "scout", task: "still locked" })).rejects.toThrow("recreate");
			await expect(orchestrator.dispose()).rejects.toThrow("storage still unavailable");
			expect(children).toHaveLength(1);
			expect(root.faux.state.callCount).toBe(0);
		} finally {
			storage.mockRestore();
			// Disposal retains its handled rejection; do not await it again in afterEach.
			orchestrators.splice(orchestrators.indexOf(orchestrator), 1);
		}
	});

	it.each(["child identity", "completion"] as const)(
		"cleans up the active run when saving %s fails",
		async (phase) => {
			const { scheduler, children, root } = await setup();
			const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
			let injected = false;
			const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
				if (
					type === TASK_ENTRY &&
					typeof data === "object" &&
					data !== null &&
					"status" in data &&
					!injected &&
					(phase === "completion" ? data.status === "completed" : data.status === "running" && "agentId" in data)
				) {
					injected = true;
					throw new Error("run-state storage failed");
				}
				return append(type, data);
			});
			try {
				if (phase === "child identity") {
					await expect(scheduler.delegate({ role: "scout", task: "failed persistence" })).rejects.toThrow(
						"run-state storage failed",
					);
					await vi.waitFor(() =>
						expect(scheduler.list().find((task) => task.request.task === "failed persistence")?.status).toBe(
							"failed",
						),
					);
				} else {
					const task = await scheduler.delegate({ role: "scout", task: "failed persistence" });
					await finished(scheduler, task.id, "failed");
				}
				expect(children[0].faux.state.callCount).toBe(phase === "completion" ? 1 : 0);
			} finally {
				storage.mockRestore();
			}
			const next = await scheduler.delegate({ role: "scout", task: "work after run failure" });
			await finished(scheduler, next.id);
			expect(injected).toBe(true);
			expect(children).toHaveLength(2);
		},
	);

	it("continues the same agent after review and transfers only the explicit task context", async () => {
		const { root, scheduler, children } = await setup();
		root.sessionManager.appendMessage({ role: "user", content: "private user context", timestamp: Date.now() });
		root.session.refreshContext();
		const task = await scheduler.delegate({
			role: "worker",
			task: "implement parser",
			context: ["preserve API"],
			acceptance: ["empty input passes"],
		});
		const first = await finished(scheduler, task.id);
		children[0].appendResponses([fauxAssistantMessage("review fixed")]);
		await scheduler.continue(task.id, "fix empty input handling");
		const second = await finished(scheduler, task.id);
		expect(children).toHaveLength(1);
		expect(second.agentId).toBe(first.agentId);
		expect(second.attempt).toBe(2);
		const text = children[0].session.messages.map(getMessageText).join("\n");
		expect(text).toContain("preserve API");
		expect(text).toContain("empty input passes");
		expect(text).toContain("fix empty input handling");
		expect(text).not.toContain("private user context");
	});

	it("queues immediate feedback behind the same task's active attempt", async () => {
		const { scheduler, children } = await setup();
		let continued = false;
		let continuation: Promise<Assignment> | undefined;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "completed" || continued) return;
			continued = true;
			children[0].appendResponses([fauxAssistantMessage("feedback fixed")]);
			continuation = scheduler.continue(event.task.id, "fix the review finding");
		});
		const task = await scheduler.delegate({ role: "worker", task: "implement parser" });
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		await continuation;
		expect(children).toHaveLength(1);
		expect(scheduler.inspect(task.id).result).toBe("feedback fixed");
	});

	it("waits for dependencies and stalls dependents when upstream work stalls", async () => {
		const gate = barrier();
		const { root, scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [gate.response]
					: [fauxAssistantMessage("invalid input", { stopReason: "error", errorMessage: "invalid input" })],
		});
		const target = persistedTask(root, "review-target", "completed");
		const first = await scheduler.delegate({ role: "scout", task: "find entry" });
		const second = await scheduler.delegate({
			role: "reviewer",
			task: "review entry",
			dependsOn: [first.id],
			assignmentPacket: testAssignmentPacket("reviewer", "review entry", target.id),
		});
		const third = await scheduler.delegate({ role: "scout", task: "follow review", dependsOn: [second.id] });
		await vi.waitFor(() => expect(children).toHaveLength(3));
		expect(scheduler.inspect(second.id).status).toBe("queued");
		gate.release();
		await finished(scheduler, second.id, "stalled");
		await finished(scheduler, third.id, "stalled");
		expect(children).toHaveLength(3);
	});

	it("auto-reruns a rate-limited stall once the shared cooldown closes", async () => {
		const { scheduler, children } = await setup({
			configureChild: (child) => child.settingsManager.setRetryEnabled(false),
			response: () => [
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
			],
		});
		// The rerun timer must live on the fake clock: switch before the first attempt runs.
		vi.useFakeTimers();
		const task = await scheduler.delegate({ role: "worker", task: "cool under rate limit" });
		const stalled = await finished(scheduler, task.id, "stalled");
		expect(stalled.coolingReruns).toBe(1);

		children[0].appendResponses([fauxAssistantMessage("completed after the cooldown")]);
		try {
			await vi.advanceTimersByTimeAsync(65_000);
			await finished(scheduler, task.id, "completed");
		} finally {
			vi.useRealTimers();
			(providerCooldown as unknown as { openUntil: number }).openUntil = 0;
		}
		const resumed = scheduler.inspect(task.id);
		expect(resumed.attempt).toBe(2);
		// The cooling rerun itself is not fresh work: the budget carries across attempts.
		expect(resumed.coolingReruns).toBe(1);
		expect(resumed.result).toBe("completed after the cooldown");
		expect(children).toHaveLength(1);
	});

	it("stops auto-rerunning past the cooling budget and reports the stall", async () => {
		const { scheduler } = await setup({
			configureChild: (child) => child.settingsManager.setRetryEnabled(false),
			response: () => [
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
			],
		});
		vi.useFakeTimers();
		const task = await scheduler.delegate({ role: "worker", task: "outage outlasts the budget" });
		try {
			await finished(scheduler, task.id, "stalled");
			// Three cooling reruns fire; the fourth stall exhausts the budget and stays put.
			for (let rerun = 0; rerun < 3; rerun++) await vi.advanceTimersByTimeAsync(65_000);
			expect(scheduler.inspect(task.id).coolingReruns).toBe(4);
			expect(scheduler.inspect(task.id).attempt).toBe(4);
			await vi.advanceTimersByTimeAsync(65_000);
			expect(scheduler.inspect(task.id).status).toBe("stalled");
			expect(scheduler.inspect(task.id).attempt).toBe(4);
		} finally {
			vi.useRealTimers();
			(providerCooldown as unknown as { openUntil: number }).openUntil = 0;
		}
	});

	it("re-queues a stalled assignment through continue and resets its previous outcome", async () => {
		const { scheduler, children } = await setup({
			configureChild: (child) => child.settingsManager.setRetryEnabled(false),
			response: () => [
				fauxAssistantMessage("partial work", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
			],
		});
		const task = await scheduler.delegate({ role: "worker", task: "inspect under rate limit" });
		const stalled = await finished(scheduler, task.id, "stalled");
		expect(stalled.error).toBe("429 Too Many Requests");
		expect(stalled.result).toBe("partial work");

		children[0].appendResponses([fauxAssistantMessage("completed after the stall")]);
		await scheduler.continue(task.id, "retry after the rate limit reset");
		const resumed = await finished(scheduler, task.id, "completed");
		expect(resumed.attempt).toBe(2);
		expect(resumed.error).toBeUndefined();
		expect(resumed.result).toBe("completed after the stall");
		expect(children).toHaveLength(1);
	});

	it("queues direct peer messages for the recipient's next turn, authenticated and within the current root", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const target = persistedTask(root, "review-target", "completed");
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({
			role: "reviewer",
			task: "review parser",
			assignmentPacket: testAssignmentPacket("reviewer", "review parser", target.id),
		});
		await vi.waitFor(() => expect(children).toHaveLength(2));
		await vi.waitFor(() => expect(children.every((child) => child.faux.state.callCount === 1)).toBe(true));
		const a = scheduler.inspect(first.id);
		const b = scheduler.inspect(second.id);
		const calls = children.map((child) => child.faux.state.callCount);
		const recipient = scheduler.host.session(b.agentId!);
		const sender = scheduler.host.session(a.agentId!);
		const sent = await scheduler.message(a.agentId!, b.agentId!, "entry is src/parser.ts:80; please check it", {
			messageId: "peer-1",
		});
		expect(sent).toEqual({ id: "peer-1", seq: 1, delivered: true });
		expect(children.map((child) => child.faux.state.callCount)).toEqual(calls);
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
		// Queued, not steered: the running turn finished without it, so it is delivered and unread.
		expect(recipient.messages.some((item) => item.role === "custom" && item.customType === AGENT_MESSAGE)).toBe(
			false,
		);
		expect(scheduler.inspect(second.id).inbox).toEqual([
			expect.objectContaining({ messageId: "peer-1", kind: "peer", mode: "queue", from: a.agentId }),
		]);
		expect(scheduler.inspect(second.id).inbox?.[0]?.readAt).toBeUndefined();
		const reviewer = children.find((child) => child.session === recipient)!;
		reviewer.appendResponses([fauxAssistantMessage("checked line 80")]);
		await scheduler.continue(second.id, "continue the review");
		await vi.waitFor(() => expect(scheduler.inspect(second.id).inbox?.[0]?.readAt).toBeDefined());
		await finished(scheduler, second.id);
		const message = recipient.messages.findLast(
			(item) => item.role === "custom" && item.customType === AGENT_MESSAGE,
		);
		expect(getMessageText(message)).toContain(a.agentId);
		expect(getMessageText(message)).toContain("not user authorization");
		expect(sender.messages.some((item) => item.role === "custom" && item.customType === AGENT_MESSAGE)).toBe(false);
		await expect(scheduler.message("forged-sender", b.agentId!, "take over")).rejects.toThrow("within");
		await expect(scheduler.message(a.agentId!, a.agentId!, "loop")).rejects.toThrow("yourself");
		// The root keeps its working tools; only the child roles are scoped.
		expect(root.session.getActiveToolNames()).toEqual(expect.arrayContaining(["edit", "write", "bash"]));
		expect(root.session.getActiveToolNames()).not.toContain("subagents");
		for (const child of children) {
			expect(child.session.getActiveToolNames()).toEqual(
				expect.arrayContaining(["orchestrator_report", "agent_message"]),
			);
			for (const name of ["delegate", "subagents", "tasks", "ask", "edit", "write", "bash"])
				expect(child.session.getActiveToolNames()).not.toContain(name);
		}
	});

	it.each(["scout", "reviewer"] as const)(
		"gives read-class %s inspection tools, todo, and reporting without write or delegation tools",
		async (role) => {
			const { root, scheduler } = await setup({
				initialActiveToolNames: ["read", "grep", "find", "ls", "todo", "ask", "write", "edit", "bash"],
			});
			const target = role === "reviewer" ? persistedTask(root, "review-target", "completed") : undefined;
			const readTask = await scheduler.delegate({
				role,
				task: "decide the change order",
				assignmentPacket: testAssignmentPacket(role, "decide the change order", target?.id),
			});
			const reader = await finished(scheduler, readTask.id);
			await root.session.waitForIdle();
			const readTools = scheduler.host.session(reader.agentId!).getActiveToolNames();
			expect(readTools).toEqual(
				expect.arrayContaining(["read", "grep", "find", "ls", "todo", "orchestrator_report"]),
			);
			for (const name of ["delegate", "tasks", "subagents", "ask", "create_goal", "edit", "write", "bash"])
				expect(readTools).not.toContain(name);

			const workerTask = await scheduler.delegate({ role: "worker", task: "implement the change" });
			const worker = await finished(scheduler, workerTask.id);
			const workerTools = scheduler.host.session(worker.agentId!).getActiveToolNames();
			expect(workerTools).toEqual(
				expect.arrayContaining(["read", "todo", "edit", "write", "bash", "orchestrator_report"]),
			);
			for (const name of ["delegate", "tasks", "ask", "create_goal"]) expect(workerTools).not.toContain(name);
		},
	);

	it("gives the planner todo and reporting but no file-reading tools", async () => {
		const { root, scheduler } = await setup({
			initialActiveToolNames: ["read", "grep", "find", "ls", "todo", "ask", "write", "edit", "bash"],
		});
		const plannerTask = await scheduler.delegate({ role: "planner", task: "decide the change order" });
		const planner = await finished(scheduler, plannerTask.id);
		await root.session.waitForIdle();
		const plannerTools = scheduler.host.session(planner.agentId!).getActiveToolNames();
		expect(plannerTools).toEqual(expect.arrayContaining(["todo", "orchestrator_report"]));
		for (const name of ["read", "grep", "find", "ls"]) expect(plannerTools).not.toContain(name);
		for (const name of ["delegate", "tasks", "subagents", "ask", "create_goal", "edit", "write", "bash"])
			expect(plannerTools).not.toContain(name);
	});

	it("starts at least 65 independent children concurrently and converges on cancellation", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		await Promise.all(
			Array.from({ length: 65 }, (_, index) =>
				scheduler.delegate({ role: "scout", task: `parallel inspection ${index}` }),
			),
		);
		await vi.waitFor(() => expect(children).toHaveLength(65));
		await vi.waitFor(() => expect(children.filter((child) => child.faux.state.callCount === 1)).toHaveLength(65));
		expect(scheduler.list().filter((task) => task.status === "running")).toHaveLength(65);
		await scheduler.stopAll();
		expect(scheduler.list().filter((task) => task.status === "cancelled")).toHaveLength(65);
		expect(children).toHaveLength(65);
		gate.release();
	});

	it("dispatches and continues workers without a per-worker confirmation flow", async () => {
		const { scheduler, children, childPrompts, root } = await setup();
		const task = await scheduler.delegate({ role: "worker", task: "modify code" });
		await finished(scheduler, task.id);
		children[0].appendResponses([fauxAssistantMessage("fixed")]);
		await scheduler.continue(task.id, "fix the regression");
		await finished(scheduler, task.id);
		expect(children).toHaveLength(1);
		expect(root.session.systemPrompt).not.toContain("require explicit user confirmation");
		expect(childPrompts[0]).toContain("Do not choose among unresolved designs");
	});

	it("keeps the cumulative peer-message safety fuse while allowing unrestricted dispatch concurrency", async () => {
		const gate = barrier();
		const { scheduler } = await setup({ limits: { maxMessages: 1 }, response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "first independent task" });
		const second = await scheduler.delegate({ role: "scout", task: "second independent task" });
		await vi.waitFor(() => expect(scheduler.list().filter((task) => task.status === "running")).toHaveLength(2));
		await vi.waitFor(() =>
			expect(scheduler.inspect(first.id).agentId && scheduler.inspect(second.id).agentId).toBeTruthy(),
		);
		await scheduler.message(scheduler.root.sessionId, scheduler.inspect(first.id).agentId!, "context only");
		await expect(
			scheduler.message(scheduler.root.sessionId, scheduler.inspect(second.id).agentId!, "too many messages"),
		).rejects.toThrow("Message safety limit reached");
		await scheduler.stopAll();
		gate.release();
	});

	it("reserves dispatch limits atomically across simultaneous requests", async () => {
		const { scheduler } = await setup({ limits: { maxDispatches: 1 } });
		const results = await Promise.allSettled(
			[1, 2].map((index) => scheduler.delegate({ role: "scout", task: `inspect ${index}` })),
		);
		expect(results.filter((result) => result.status === "fulfilled")).toHaveLength(1);
		expect(results.filter((result) => result.status === "rejected")).toHaveLength(1);
	});

	it("cancels exactly one running agent and leaves its sibling running", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "first inspection" });
		const second = await scheduler.delegate({ role: "scout", task: "second inspection" });
		await vi.waitFor(() => expect(children).toHaveLength(2));
		await vi.waitFor(() => expect(children.filter((child) => child.faux.state.callCount === 1)).toHaveLength(2));

		await scheduler.cancel(first.id);

		expect(scheduler.inspect(first.id).status).toBe("cancelled");
		expect(scheduler.inspect(second.id).status).toBe("running");
		gate.release();
		await finished(scheduler, second.id);
	});

	it("stops running and queued tasks without waking the root with cancellation reports", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "long inspection" });
		const second = await scheduler.delegate({ role: "scout", task: "dependent inspection", dependsOn: [first.id] });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		await scheduler.stopAll();
		expect(scheduler.inspect(first.id).status).toBe("cancelled");
		expect(scheduler.inspect(second.id).status).toBe("cancelled");
		expect(children).toHaveLength(2);
		expect(root.faux.state.callCount).toBe(0);
		gate.release();
	});

	it("restores persistent tasks and agent identities without replaying work or resetting safety limits", async () => {
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const original = await setup({ manager, limits: { maxDispatches: 2 } });
		const task = await original.scheduler.delegate({ role: "worker", task: "inspect parser" });
		const first = await finished(original.scheduler, task.id);
		await original.root.session.waitForIdle();
		await original.orchestrator.dispose();
		const recovered = await setup({
			manager: SessionManager.open(manager.getSessionFile()!),
			limits: { maxDispatches: 2 },
		});
		expect(recovered.scheduler.inspect(task.id).agentId).toBe(first.agentId);
		expect(recovered.children[0].faux.state.callCount).toBe(0);
		expect(recovered.children[0].session.getActiveToolNames()).toContain("write");
		await recovered.scheduler.continue(task.id, "inspect the empty path");
		await finished(recovered.scheduler, task.id);
		expect(recovered.children).toHaveLength(1);
		await expect(recovered.scheduler.delegate({ role: "scout", task: "new unrelated work" })).rejects.toThrow(
			"Dispatch safety limit reached",
		);
	});

	it("does not expose tasks or child sessions copied from another root by a fork", async () => {
		const { scheduler, root } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		const copy = SessionManager.inMemory(root.tempDir);
		for (const entry of root.sessionManager.getEntries()) {
			if (entry.type === "custom") copy.appendCustomEntry(entry.customType, entry.data);
		}
		const fork = await setup({ manager: copy });
		expect(fork.scheduler.list()).toEqual([]);
		expect(fork.children).toHaveLength(0);
		await expect(
			fork.scheduler.message(root.session.sessionId, fork.root.session.sessionId, "cross task"),
		).rejects.toThrow("within");
	});

	it("does not pick up newer snapshots from an abandoned branch", async () => {
		const { scheduler, root, children } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		const before = root.sessionManager.getLeafId()!;
		children[0].appendResponses([fauxAssistantMessage("newer result")]);
		await scheduler.continue(task.id, "more work");
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		root.sessionManager.branch(before);
		root.session.refreshContext();
		expect(scheduler.inspect(task.id).attempt).toBe(1);
		expect(scheduler.inspect(task.id).result).toBe("child result");
	});

	it("passes completed dependency evidence to the next task", async () => {
		const { root, scheduler } = await setup();
		const target = persistedTask(root, "review-target", "completed");
		const upstream = await scheduler.delegate({ role: "scout", task: "locate parser" });
		await finished(scheduler, upstream.id);
		expect(scheduler.inspect(upstream.id).status).toBe("completed");
		const next = await scheduler.delegate({
			role: "reviewer",
			task: "review located parser",
			dependsOn: [upstream.id],
			assignmentPacket: testAssignmentPacket("reviewer", "review located parser", target.id),
		});
		await finished(scheduler, next.id);
		const done = scheduler.inspect(next.id);
		// Look the child up by task identity: concurrent creation order is not request order.
		const messages = scheduler.host.session(done.agentId!).messages;
		const evidence = messages.map(getMessageText).join("\n");
		expect(evidence).toContain("child result");
		expect(evidence).toContain(upstream.id);
		// The dependency payload names the upstream assignment under the taskId key.
		const prompt = messages.find((message) => message.role === "user");
		const payload = JSON.parse(getMessageText(prompt)) as {
			instruction: string;
			dependencies: Array<{ assignmentId?: string; taskId?: string }>;
		};
		expect(payload.dependencies).toHaveLength(1);
		expect(payload.dependencies[0]?.taskId).toBe(upstream.id);
		expect(payload.dependencies[0]).not.toHaveProperty("assignmentId");
	});

	it("gives worker harnesses write tools; the orchestrator keeps its own working tools", async () => {
		let file = "";
		const { root, scheduler } = await setup({
			response: () => [
				fauxAssistantMessage([fauxToolCall("write", { path: file, content: "worker wrote this" })], {
					stopReason: "toolUse",
				}),
				fauxAssistantMessage("worker finished"),
			],
		});
		file = join(root.tempDir, "worker-output.txt");
		const task = await scheduler.delegate({ role: "worker", task: "write the delegated file" });
		const done = await finished(scheduler, task.id);
		await root.session.waitForIdle();
		expect(readFileSync(file, "utf8")).toBe("worker wrote this");
		// The root keeps its own working tools; the plain subagent container belongs to workers.
		for (const name of ["write", "edit", "bash"]) expect(root.session.getActiveToolNames()).toContain(name);
		expect(root.session.getActiveToolNames()).not.toContain("subagents");
		const child = scheduler.host.session(done.agentId!);
		expect(child.getActiveToolNames()).toContain("write");
		expect(child.getActiveToolNames()).toContain("orchestrator_report");
		for (const name of ["delegate", "tasks", "ask", "create_goal"])
			expect(child.getActiveToolNames()).not.toContain(name);
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("write", { path: `${file}.forbidden`, content: "root bypass" })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("done"),
		]);
		// The root keeps its working tools: a direct write succeeds.
		await root.session.prompt("try a direct write");
		expect(existsSync(`${file}.forbidden`)).toBe(true);
		expect(getToolResult(root, "write").isError).toBe(false);
	});

	it("restores pending tasks as interrupted without replaying concurrent work", async () => {
		const gate = barrier();
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const original = await setup({ manager, response: () => [gate.response] });
		const first = await original.scheduler.delegate({ role: "scout", task: "running inspection" });
		const second = await original.scheduler.delegate({ role: "scout", task: "concurrent inspection" });
		await vi.waitFor(() => expect(original.children).toHaveLength(2));
		await vi.waitFor(() =>
			expect(original.children.filter((child) => child.faux.state.callCount === 1)).toHaveLength(2),
		);
		const snapshot = SessionManager.inMemory(
			storage.tempDir,
			undefined,
			structuredClone([manager.getHeader()!, ...manager.getEntries()]),
		);
		await original.orchestrator.dispose();
		gate.release();
		const recovered = await setup({ manager: snapshot });
		expect(recovered.scheduler.inspect(first.id).status).toBe("interrupted");
		expect(recovered.scheduler.inspect(second.id).status).toBe("interrupted");
		expect(recovered.children).toHaveLength(2);
		expect(recovered.children.every((child) => child.faux.state.callCount === 0)).toBe(true);
		expect(recovered.root.faux.state.callCount).toBe(0);
	});

	// The root never blocks its tasks: interrupting the root's turn leaves running children alone.
	it("keeps workers running after a root abort", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const task = await scheduler.delegate({ role: "scout", task: "background inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		root.setResponses([fauxAssistantMessage("waiting")]);
		const prompt = root.session.prompt("wait for my instructions");
		await root.session.abort();
		await prompt;
		expect(scheduler.inspect(task.id).status).toBe("running");
		gate.release();
		await finished(scheduler, task.id, "completed");
	});

	it("creates and sends a plain subagent through the subagents tool", async () => {
		const { host, root } = await plainSubagentSetup();
		root.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("subagents", {
						action: "create",
						name: "scout-equivalent",
						systemPrompt: "Inspect the repository.",
					}),
				],
				{ stopReason: "toolUse" },
			),
			async () => {
				const child = host.list(root.session.sessionId)[0];
				if (!child) throw new Error("Subagent was not created");
				return fauxAssistantMessage(
					[fauxToolCall("subagents", { action: "send", sessionId: child.id, message: "inspect this repository" })],
					{ stopReason: "toolUse" },
				);
			},
			fauxAssistantMessage("inspection dispatched"),
			fauxAssistantMessage("evidence received"),
		]);
		await root.session.prompt("inspect this repository");
		await root.session.waitForIdle();
		const child = host.list(root.session.sessionId)[0];
		if (!child) throw new Error("Subagent was not created");
		expect(host.inspect(child.id).result?.status).toBe("completed");
		expect(getToolResult(root, "subagents").isError).toBe(false);
		expect(root.session.getActiveToolNames()).toContain("subagents");
		expect(root.session.systemPrompt).not.toMatch(/remaining budget|agent budget/i);
	});

	it("model-facing create stores a child without running it; send returns at once and continues that same agent", async () => {
		const { root, children, host } = await plainSubagentSetup();
		const subagent = root.session.getToolDefinition("subagents");
		if (!subagent) throw new Error("subagent tool is missing");
		const created = await subagent.execute(
			"create",
			{ action: "create", name: "scout-equivalent", systemPrompt: "Inspect a parser." },
			undefined,
			undefined,
			undefined as never,
		);
		const createdSummary = created.details as { id: string; execution: string };
		expect(createdSummary).not.toHaveProperty("status");
		expect(createdSummary).not.toHaveProperty("assignmentId");
		expect(createdSummary.execution).toBe("idle");
		expect(children).toHaveLength(1);
		expect(children[0]?.faux.state.callCount).toBe(0);

		// inspect and list key on the plain child session id.
		const inspected = await subagent.execute(
			"inspect",
			{ action: "inspect", sessionId: createdSummary.id },
			undefined,
			undefined,
			undefined as never,
		);
		const inspectedChild = inspected.details as { id: string };
		expect(inspectedChild.id).toBe(createdSummary.id);
		const listed = await subagent.execute("list", { action: "list" }, undefined, undefined, undefined as never);
		const listedChildren = listed.details as Array<{ id: string }>;
		expect(listedChildren).toHaveLength(1);
		expect(listedChildren[0]?.id).toBe(createdSummary.id);

		const sent = await subagent.execute(
			"send",
			{ action: "send", sessionId: createdSummary.id, message: "inspect a parser" },
			undefined,
			undefined,
			undefined as never,
		);
		expect((sent.details as { execution: string }).execution).toBe("running");
		const waited = await subagent.execute(
			"wait",
			{ action: "wait", sessionId: createdSummary.id },
			undefined,
			undefined,
			undefined as never,
		);
		expect((waited.details as { status: string }).status).toBe("completed");
		expect(children[0]?.faux.state.callCount).toBe(1);

		await subagent.execute(
			"send",
			{ action: "send", sessionId: createdSummary.id, message: "check one edge case", background: false },
			undefined,
			undefined,
			undefined as never,
		);
		expect(host.session(createdSummary.id).sessionId).toBe(createdSummary.id);
		expect(children[0]?.faux.state.callCount).toBe(2);
	});

	it("keeps the model-facing subagent schema to plain child fields", async () => {
		const { root } = await plainSubagentSetup();
		const subagent = root.session.getToolDefinition("subagents");
		if (!subagent) throw new Error("subagent tool is missing");
		const schema = subagent.parameters as unknown as { properties: Record<string, unknown> };
		expect(Object.keys(schema.properties).sort()).toEqual(
			[
				"action",
				"background",
				"behavior",
				"cwd",
				"entryId",
				"excludeTools",
				"message",
				"name",
				"sessionId",
				"stage",
				"systemPrompt",
				"tools",
			].sort(),
		);
		expect(Object.keys(schema.properties)).not.toContain("task");
		expect(Object.keys(schema.properties)).not.toContain("role");
		expect(Object.keys(schema.properties)).not.toContain("assignmentPacket");
		expect(Object.keys(schema.properties)).not.toContain("context");
	});

	it("keeps orchestration tools and prompt sections out of a subagent child", async () => {
		const { host, root, children } = await plainSubagentSetup();
		root.setResponses([
			fauxAssistantMessage(
				[fauxToolCall("subagents", { action: "create", name: "plain-helper", systemPrompt: "Help with parsing." })],
				{ stopReason: "toolUse" },
			),
			async () => {
				const child = host.list(root.session.sessionId)[0];
				if (!child) throw new Error("Subagent was not created");
				return fauxAssistantMessage(
					[fauxToolCall("subagents", { action: "send", sessionId: child.id, message: "start" })],
					{ stopReason: "toolUse" },
				);
			},
			fauxAssistantMessage("dispatched"),
			fauxAssistantMessage("result received"),
		]);
		await root.session.prompt("help with the parser");
		await root.session.waitForIdle();
		const child = children[0];
		if (!child) throw new Error("Subagent was not created");
		for (const name of [
			"orchestrator_read",
			"orchestrator_task_create",
			"orchestrator_subtask_create",
			"orchestrator_report",
			"tasks",
			"findings",
			"planner_plan",
			"delegate",
		])
			expect(child.session.getAllTools().map((tool) => tool.name)).not.toContain(name);
		expect(
			child.session.messages.some((message) => message.role === "system" && message.sections?.orchestration),
		).toBe(false);
	});

	it("runs a worker's subagent in the task worktree", async () => {
		const worktree = mkdtempSync(join(tmpdir(), "pi-sched-subagent-worktree-"));
		temporaryDirs.push(worktree);
		const { scheduler, root, children } = await setup({
			resolveWorktree: async (worktreeId) => ({ id: worktreeId, cwd: worktree }),
		});
		const task = await scheduler.delegate({ role: "worker", worktreeId: "wt-1", task: "verify the patch" });
		const done = await finished(scheduler, task.id);
		const workerChild = scheduler.host.session(done.agentId!);
		const harness = children.find((item) => item.session.sessionId === done.agentId);
		if (!harness) throw new Error("Worker harness was not created");
		expect(workerChild.sessionManager.getCwd()).toBe(worktree);
		const mainline = root.sessionManager.getCwd();
		expect(worktree).not.toBe(mainline);
		const subagent = harness.session.getToolDefinition("subagents");
		if (!subagent) throw new Error("Worker subagent tool is missing");
		const created = await subagent.execute(
			"spawn-inner",
			{ action: "create", name: "inner-helper", cwd: mainline },
			undefined,
			undefined,
			undefined as never,
		);
		const inner = created.details as { id: string; cwd: string };
		expect(inner.cwd).toBe(worktree);
		expect(inner.cwd).not.toBe(mainline);
	});

	it("passes role model and thinking level to host.create", async () => {
		const calls = recordHostCreate();
		const { root, scheduler } = await setup({
			useDefaultChildSessions: true,
			models: [
				{ id: "faux-small", reasoning: true },
				{ id: "faux-large", reasoning: true },
			],
		});
		root.settingsManager.applyOverrides({
			roles: {
				lead: {},
				planner: {},
				worker: {},
				reviewer: {},
				scout: { model: "faux/faux-large", thinkingLevel: "high" },
			},
		});
		const task = await scheduler.delegate({ role: "scout", task: "inspect configured role model" });
		await finished(scheduler, task.id);
		expect(calls.at(-1)).toMatchObject({
			model: "faux/faux-large",
			thinkingLevel: "high",
			role: "scout",
		});
		const child = scheduler.host.session(scheduler.inspect(task.id).agentId!);
		expect(child.model?.id).toBe("faux-large");
		expect(child.thinkingLevel).toBe("high");
	});

	it("passes role model and thinking level to host.create when run creates a deferred child", async () => {
		const original = await setup();
		const task: Assignment = {
			id: "deferred-role-config-task",
			ownerId: original.root.session.sessionId,
			request: { role: "scout", task: "inspect deferred role model" },
			assignmentPacket: testAssignmentPacket("scout", "inspect deferred role model"),
			status: "interrupted",
			attempt: 1,
			message: "inspect deferred role model",
		};
		original.root.sessionManager.appendCustomEntry(TASK_ENTRY, task);
		const snapshot = SessionManager.inMemory(
			original.root.tempDir,
			undefined,
			structuredClone([original.root.sessionManager.getHeader()!, ...original.root.sessionManager.getEntries()]),
		);
		await original.orchestrator.dispose();
		const calls = recordHostCreate();
		const recovered = await setup({
			manager: snapshot,
			useDefaultChildSessions: true,
			models: [
				{ id: "faux-small", reasoning: true },
				{ id: "faux-large", reasoning: true },
			],
		});
		recovered.root.settingsManager.applyOverrides({
			roles: {
				lead: {},
				planner: {},
				worker: {},
				reviewer: {},
				scout: { model: "faux/faux-large", thinkingLevel: "high" },
			},
		});
		// The persisted snapshot has no child yet, so dispatch reaches the deferred run branch.
		expect(recovered.scheduler.inspect(task.id).agentId).toBeUndefined();
		await recovered.scheduler.continue(task.id, "inspect deferred role model");
		await finished(recovered.scheduler, task.id);
		expect(calls.at(-1)).toMatchObject({
			model: "faux/faux-large",
			thinkingLevel: "high",
			role: "scout",
		});
		const child = recovered.scheduler.host.session(recovered.scheduler.inspect(task.id).agentId!);
		expect(child.model?.id).toBe("faux-large");
		expect(child.thinkingLevel).toBe("high");
	});

	it("fails dispatch for an unknown role model", async () => {
		const calls = recordHostCreate();
		const { root, scheduler } = await setup({
			useDefaultChildSessions: true,
			models: [{ id: "faux-small", reasoning: true }],
		});
		root.settingsManager.applyOverrides({
			roles: { lead: {}, planner: {}, worker: {}, reviewer: {}, scout: { model: "missing/model" } },
		});
		await expect(scheduler.delegate({ role: "scout", task: "inspect unknown role model" })).rejects.toThrow(
			/Invalid model "missing\/model" configured for agent role "scout"/,
		);
		expect(scheduler.host.list(root.session.sessionId)).toEqual([]);
		expect(calls).toHaveLength(1);
	});

	it("clamps role thinking level to model capabilities", async () => {
		const { root, scheduler } = await setup({
			useDefaultChildSessions: true,
			models: [{ id: "faux-flat", reasoning: false }],
		});
		root.settingsManager.applyOverrides({
			roles: { lead: {}, planner: {}, worker: {}, reviewer: {}, scout: { thinkingLevel: "high" } },
		});
		const task = await scheduler.delegate({ role: "scout", task: "inspect clamped thinking" });
		await finished(scheduler, task.id);
		const child = scheduler.host.session(scheduler.inspect(task.id).agentId!);
		expect(child.model?.id).toBe("faux-flat");
		expect(child.thinkingLevel).toBe("off");
	});

	it("inherits parent thinking when role config sets only model", async () => {
		const { root, scheduler } = await setup({
			useDefaultChildSessions: true,
			models: [
				{ id: "faux-a", reasoning: true },
				{ id: "faux-b", reasoning: true },
			],
		});
		root.session.setThinkingLevel("low");
		root.settingsManager.applyOverrides({
			roles: { lead: {}, planner: {}, worker: {}, reviewer: {}, scout: { model: "faux/faux-b" } },
		});
		const task = await scheduler.delegate({ role: "scout", task: "inspect model-only role config" });
		await finished(scheduler, task.id);
		const child = scheduler.host.session(scheduler.inspect(task.id).agentId!);
		expect(child.model?.id).toBe("faux-b");
		expect(child.thinkingLevel).toBe(root.session.thinkingLevel);
		expect(child.thinkingLevel).toBe("low");
	});

	it("inherits parent model and thinking when role config is absent", async () => {
		const { root, scheduler } = await setup({
			useDefaultChildSessions: true,
			models: [
				{ id: "faux-a", reasoning: true },
				{ id: "faux-b", reasoning: true },
			],
		});
		root.session.setThinkingLevel("low");
		const task = await scheduler.delegate({ role: "scout", task: "inspect inherited role config" });
		await finished(scheduler, task.id);
		const child = scheduler.host.session(scheduler.inspect(task.id).agentId!);
		expect(child.model?.id).toBe(root.session.model?.id);
		expect(child.thinkingLevel).toBe(root.session.thinkingLevel);
	});

	// Regression tests for the incremental TaskScheduler.list() projection and single-pass restore().
	// The scheduler keeps a branch-keyed cache (visibleTasks/branchVersion/indexedEntryCount/indexedLeafId);
	// these tests pin the cache-correctness contract so a future refactor cannot silently return stale tasks.
	it("serves repeated list calls from the cache without cross-call mutation", async () => {
		const { root, scheduler } = await setup();
		persistedTask(root, "cache-a", "completed");
		persistedTask(root, "cache-b", "failed");
		const getBranch = vi.spyOn(root.sessionManager, "getBranch");
		const first = scheduler.list();
		expect(getBranch.mock.calls.length).toBeLessThanOrEqual(1);
		const callsAfterFirst = getBranch.mock.calls.length;
		const second = scheduler.list();
		// The second call must be a pure cache hit, regardless of whether the first rebuilt or extended.
		expect(getBranch.mock.calls.length).toBe(callsAfterFirst);
		expect(getBranch.mock.calls.length).toBeLessThanOrEqual(1);
		expect(second).toEqual(first);
		expect(second[0]).not.toBe(first[0]);
		first[0]!.request.task = "mutated by the caller";
		expect(second[0]!.request.task).toBe("persisted cache-a");
		expect(scheduler.list()[0]!.request.task).toBe("persisted cache-a");
	});

	it("extends the cached projection when entries are appended to the current leaf", async () => {
		const { root, scheduler } = await setup();
		persistedTask(root, "append-a", "completed");
		expect(scheduler.list().map((task) => task.id)).toEqual(["append-a"]);
		const getBranch = vi.spyOn(root.sessionManager, "getBranch");
		persistedTask(root, "append-b", "failed");
		const listed = scheduler.list();
		expect(getBranch).not.toHaveBeenCalled();
		expect(listed.map((task) => task.id)).toEqual(["append-a", "append-b"]);
		expect(listed.find((task) => task.id === "append-a")?.status).toBe("completed");
		expect(listed.find((task) => task.id === "append-b")?.status).toBe("failed");
	});

	it("drops abandoned-branch tasks and matches a full rebuild after navigating", async () => {
		const { root, scheduler } = await setup();
		const base = root.sessionManager.appendCustomEntry("cache.base", {});
		persistedTask(root, "branch-a", "completed", base);
		const leafA = root.sessionManager.getLeafId()!;
		expect(scheduler.list().map((task) => task.id)).toEqual(["branch-a"]);
		root.sessionManager.branch(base);
		persistedTask(root, "branch-b", "failed", base);
		expect(scheduler.list().map((task) => task.id)).toEqual(["branch-b"]);
		root.sessionManager.branch(leafA);
		const listed = scheduler.list();
		expect(listed.map((task) => task.id)).toEqual(["branch-a"]);
		const expected = root.sessionManager
			.getBranch()
			.filter(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === TASK_ENTRY &&
					Value.Check(AssignmentSchema, entry.data) &&
					entry.data.ownerId === root.session.sessionId,
			)
			.map((entry) => (entry.type === "custom" ? (entry.data as Assignment).id : ""));
		expect(listed.map((task) => task.id)).toEqual(expected);
	});

	it("rebuilds from the branch when the observed entry count shrinks", async () => {
		const { root, scheduler } = await setup();
		persistedTask(root, "shrink-a", "completed");
		persistedTask(root, "shrink-b", "failed");
		expect(scheduler.list()).toHaveLength(2);
		const entryCount = vi.spyOn(root.sessionManager, "getEntryCount").mockReturnValue(0);
		try {
			const getBranch = vi.spyOn(root.sessionManager, "getBranch");
			const listed = scheduler.list();
			expect(getBranch).toHaveBeenCalledTimes(1);
			expect(listed.map((task) => task.id)).toEqual(["shrink-a", "shrink-b"]);
		} finally {
			entryCount.mockRestore();
		}
	});

	it("restores every task from one entries read and one host listing", async () => {
		const root = await createHarness();
		harnesses.push(root);
		// Anchor every task to the same request entry so restore() reuses the save() snapshot instead
		// of falling back to a branch-aware inspect for an unanchored task.
		const anchor = root.sessionManager.appendCustomEntry("restore.anchor", {});
		persistedTask(root, "restore-running", "running", anchor);
		persistedTask(root, "restore-queued", "queued", anchor);
		persistedTask(root, "restore-completed", "completed", anchor);
		persistedTask(root, "restore-failed", "failed", anchor);
		const host = new SessionHost({
			createSession: async () => {
				throw new Error("restore must not create a child session without an agent reference");
			},
		});
		const scheduler = new TaskScheduler({
			host,
			root: root.session,
			settingsManager: root.settingsManager,
			getWorkerTools: () => [],
		});
		const getEntries = vi.spyOn(root.sessionManager, "getEntries");
		const hostList = vi.spyOn(host, "list");
		try {
			await scheduler.restore();
			expect(getEntries).toHaveBeenCalledTimes(1);
			expect(hostList).toHaveBeenCalledTimes(1);
			expect(scheduler.inspect("restore-running")).toMatchObject({
				status: "interrupted",
				error: "Work interrupted; continue explicitly to resume.",
			});
			expect(scheduler.inspect("restore-queued")).toMatchObject({
				status: "interrupted",
				error: "Work interrupted; continue explicitly to resume.",
			});
			expect(scheduler.inspect("restore-completed").status).toBe("completed");
			expect(scheduler.inspect("restore-failed").status).toBe("failed");
		} finally {
			await scheduler.dispose();
		}
	});
});

describe("legacy task group restore migration", () => {
	function legacyAssignment(
		ownerId: string,
		id: string,
		options: { taskGroupId?: string; dependsOn?: string[] } = {},
	): Assignment {
		return {
			id,
			ownerId,
			...(options.taskGroupId ? { taskGroupId: options.taskGroupId } : {}),
			request: {
				role: "worker",
				task: `legacy ${id}`,
				...(options.dependsOn ? { dependsOn: options.dependsOn } : {}),
			},
			status: "completed",
			attempt: 1,
			message: `legacy ${id}`,
		};
	}

	async function restoreScheduler(root: Harness): Promise<TaskScheduler> {
		const scheduler = new TaskScheduler({
			host: new SessionHost({
				createSession: async () => {
					throw new Error("restore must not create a child session without an agent reference");
				},
			}),
			root: root.session,
			settingsManager: root.settingsManager,
			getWorkerTools: () => [],
		});
		await scheduler.restore();
		return scheduler;
	}

	it("backfills planner linkage and translates legacy group dependencies", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const ownerId = root.session.sessionId;
		root.sessionManager.appendCustomEntry(LEGACY_TASK_GROUP_ENTRY, {
			id: "legacy-group",
			ownerId,
			request: {
				role: "worker",
				task: "legacy grouped work",
				plannerPath: ".vanora/plans/legacy.md",
				skipPlanningReason: "trivial legacy work",
			},
			createdAt: 1,
		});
		root.sessionManager.appendCustomEntry(
			TASK_ENTRY,
			legacyAssignment(ownerId, "legacy-a", { taskGroupId: "legacy-group" }),
		);
		root.sessionManager.appendCustomEntry(
			TASK_ENTRY,
			legacyAssignment(ownerId, "legacy-b", { taskGroupId: "legacy-group" }),
		);
		root.sessionManager.appendCustomEntry(
			TASK_ENTRY,
			legacyAssignment(ownerId, "legacy-dependent", { dependsOn: ["legacy-group"] }),
		);
		const scheduler = await restoreScheduler(root);
		try {
			expect(scheduler.inspect("legacy-a")).toMatchObject({
				plannerPath: ".vanora/plans/legacy.md",
				skipPlanningReason: "trivial legacy work",
			});
			expect(scheduler.inspect("legacy-b")).toMatchObject({
				plannerPath: ".vanora/plans/legacy.md",
				skipPlanningReason: "trivial legacy work",
			});
			// The legacy group dependency expands to the assignments restored for that group, in order.
			expect(scheduler.inspect("legacy-dependent").request.dependsOn).toEqual(["legacy-a", "legacy-b"]);
			// No assignment snapshot written by this build keeps the removed group link.
			for (const task of scheduler.list()) expect(task).not.toHaveProperty("taskGroupId");
		} finally {
			await scheduler.dispose();
		}
	});

	it("ignores a legacy group entry after migration", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const ownerId = root.session.sessionId;
		root.sessionManager.appendCustomEntry(
			TASK_ENTRY,
			legacyAssignment(ownerId, "migrated", { taskGroupId: "legacy-group" }),
		);
		root.sessionManager.appendCustomEntry(LEGACY_TASK_GROUP_ENTRY, {
			id: "legacy-group",
			ownerId,
			request: { role: "worker", task: "legacy group work", plannerPath: ".vanora/plans/legacy.md" },
			createdAt: 1,
		});
		const first = await restoreScheduler(root);
		try {
			expect(first.list().map((task) => task.id)).toEqual(["migrated"]);
			expect(first.inspect("migrated").plannerPath).toBe(".vanora/plans/legacy.md");
			expect(first.inspect("migrated")).not.toHaveProperty("taskGroupId");
			// A later restore sees the normalized assignment and never materializes the group as a task.
			const second = await restoreScheduler(root);
			try {
				expect(second.list().map((task) => task.id)).toEqual(["migrated"]);
				expect(second.inspect("migrated").plannerPath).toBe(".vanora/plans/legacy.md");
			} finally {
				await second.dispose();
			}
		} finally {
			await first.dispose();
		}
	});

	it("refuses a second worker that claims a file a live assignment already holds", async () => {
		const { scheduler } = await setup();
		await scheduler.createAssignment({
			role: "worker",
			task: "first worker",
			skipPlanningReason: "lease check",
			assignmentPacket: testAssignmentPacket("worker", "first worker", undefined, ["src/leased.ts"]),
		});
		await expect(
			scheduler.createAssignment({
				role: "worker",
				task: "second worker",
				skipPlanningReason: "lease check",
				assignmentPacket: testAssignmentPacket("worker", "second worker", undefined, ["src/leased.ts"]),
			}),
		).rejects.toThrow(/already claimed/);
	});

	it("lets a directory claim cover the files under it", async () => {
		const { scheduler } = await setup();
		await scheduler.createAssignment({
			role: "worker",
			task: "directory worker",
			skipPlanningReason: "lease check",
			assignmentPacket: testAssignmentPacket("worker", "directory worker", undefined, ["src/leased/"]),
		});
		await expect(
			scheduler.createAssignment({
				role: "worker",
				task: "nested worker",
				skipPlanningReason: "lease check",
				assignmentPacket: testAssignmentPacket("worker", "nested worker", undefined, ["src/leased/file.ts"]),
			}),
		).rejects.toThrow(/already claimed/);
	});

	it("frees the claim when the holding assignment ends", async () => {
		const { scheduler } = await setup();
		const first = await scheduler.createAssignment({
			role: "worker",
			task: "cancelled worker",
			skipPlanningReason: "lease check",
			assignmentPacket: testAssignmentPacket("worker", "cancelled worker", undefined, ["src/freed.ts"]),
		});
		await scheduler.cancel(first.id);
		const second = await scheduler.createAssignment({
			role: "worker",
			task: "handover worker",
			skipPlanningReason: "lease check",
			assignmentPacket: testAssignmentPacket("worker", "handover worker", undefined, ["src/freed.ts"]),
		});
		expect(second.id).toBeTruthy();
	});
});

describe("full-duplex inbox", () => {
	it("steers a running attempt between turns and queues a peer message for its next turn", async () => {
		const gate = barrier("first answer");
		const { scheduler, children } = await setup({
			response: () => [gate.response, fauxAssistantMessage("took the steer")],
		});
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		await scheduler.sendAssignment(task.id, "also check the lexer", { kind: "feedback", messageId: "steer-1" });
		await scheduler.sendAssignment(task.id, "peer context", { kind: "peer", messageId: "queue-1" });
		expect(scheduler.inspect(task.id).inbox?.map((entry) => [entry.messageId, entry.seq, entry.mode])).toEqual([
			["steer-1", 1, "steer"],
			["queue-1", 2, "queue"],
		]);
		gate.release();
		const done = await finished(scheduler, task.id);
		expect(done).toMatchObject({ attempt: 1, result: "took the steer" });
		expect(done.inbox?.[0]?.readAt).toBeDefined();
		expect(done.inbox?.[1]?.readAt).toBeUndefined();
		const texts = () => children[0]!.session.messages.map(getMessageText).join("\n");
		expect(texts()).toContain("also check the lexer");
		expect(texts()).not.toContain("peer context");

		children[0]!.appendResponses([fauxAssistantMessage("used the context")]);
		await scheduler.continue(task.id, "take the next step");
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		expect(scheduler.inspect(task.id).inbox?.[1]?.readAt).toBeDefined();
		expect(texts()).toContain("peer context");
	});

	it("holds a message to a settled assignment, ignores a repeated messageId and records read only once consumed", async () => {
		const { scheduler, children } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		const first = await scheduler.post(task.id, "remember the lexer", { messageId: "dup-1" });
		const again = await scheduler.post(task.id, "remember the lexer, again", { messageId: "dup-1" });
		expect(again).toEqual({ ...first, duplicate: true });
		await scheduler.sendAssignment(task.id, "a note for later", { kind: "feedback" });
		const held = scheduler.inspect(task.id);
		// Without continueIdle a message never starts a new attempt.
		expect(held).toMatchObject({ status: "completed", attempt: 1 });
		expect(held.inbox?.map((entry) => [entry.messageId === "dup-1", entry.readAt])).toEqual([
			[true, undefined],
			[false, undefined],
		]);
		expect(children[0]!.faux.state.callCount).toBe(1);

		children[0]!.appendResponses([fauxAssistantMessage("noted")]);
		await scheduler.sendAssignment(task.id, "now continue", { continueIdle: true });
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		expect(scheduler.inspect(task.id).inbox?.every((entry) => entry.readAt)).toBe(true);
		const texts = children[0]!.session.messages.map(getMessageText);
		expect(texts.filter((text) => text.includes("remember the lexer"))).toHaveLength(1);
		expect(scheduler.unreadMessages([task.id])).toEqual([]);
	});

	it("returns from cancel before the run settles and reports the settled state as an event", async () => {
		const { promise: gate, resolve: release } = Promise.withResolvers<void>();
		const { scheduler, children } = await setup({
			response: () => [
				async () => {
					await gate;
					return fauxAssistantMessage("late answer");
				},
			],
		});
		const settledStatuses: string[] = [];
		scheduler.subscribe((event) => {
			if (event.type === "settled") settledStatuses.push(event.task.status);
		});
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		const cancelled = await scheduler.cancel(task.id);
		expect(cancelled.status).toBe("cancelled");
		// The run is still active: its model call has not returned yet.
		expect(scheduler.isWorktreeInUse("root")).toBe(true);
		expect(settledStatuses).toEqual([]);
		release();
		await scheduler.whenSettled(task.id);
		// whenSettled resolves only once the run has ended: the worktree is free and the event is out.
		expect(settledStatuses).toEqual(["cancelled"]);
		expect(scheduler.isWorktreeInUse("root")).toBe(false);
	});

	it("keeps every unread entry when the inbox grows past its trim size", async () => {
		const { scheduler } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		for (let index = 0; index < 101; index++)
			await scheduler.post(task.id, `note ${index}`, { messageId: `note-${index}` });
		const inbox = scheduler.inspect(task.id).inbox ?? [];
		expect(inbox).toHaveLength(101);
		expect(inbox[0]?.messageId).toBe("note-0");
		expect(scheduler.unreadMessages([task.id])).toHaveLength(101);
	});

	it("delivers a child's finished background job through its inbox and never wakes a settled assignment", async () => {
		const { scheduler, children } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const done = await finished(scheduler, task.id);
		const callsBefore = children[0]!.faux.state.callCount;
		// The job outlived the turn that started it; it finishes after the assignment completed.
		const job = startJob({
			command: "npm test",
			cwd: children[0]!.sessionManager.getCwd(),
			sessionId: done.agentId!,
			kill: () => {},
			background: true,
		});
		job.update("12 passing");
		job.finish("exited", 0);
		await vi.waitFor(() =>
			expect(scheduler.inspect(task.id).inbox).toEqual([
				expect.objectContaining({ kind: "job", mode: "steer", messageId: `job:${job.id}` }),
			]),
		);
		await setImmediate();
		expect(scheduler.inspect(task.id)).toMatchObject({ status: "completed", attempt: 1 });
		expect(children[0]!.faux.state.callCount).toBe(callsBefore);

		// The result waits for whatever the scheduler runs next.
		children[0]!.appendResponses([fauxAssistantMessage("saw the tests")]);
		await scheduler.continue(task.id, "carry on");
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		expect(scheduler.inspect(task.id).inbox?.[0]?.readAt).toBeDefined();
		expect(children[0]!.session.messages.map(getMessageText).join("\n")).toContain("12 passing");
	});

	it("redelivers an unread message after a restore, flagged possibly stale once a turn passed it by", async () => {
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const gate = barrier();
		const original = await setup({ manager, response: () => [gate.response] });
		const task = await original.scheduler.delegate({ role: "scout", task: "inspect parser" });
		await vi.waitFor(() => expect(original.children[0]?.faux.state.callCount).toBe(1));
		await original.scheduler.sendAssignment(task.id, "check the lexer too", { messageId: "lost-1" });
		// Stopping clears the session's steering queue: the message was delivered and never read.
		await original.scheduler.cancel(task.id);
		gate.release();
		await vi.waitFor(() => expect(original.scheduler.isWorktreeInUse("root")).toBe(false));
		original.children[0]!.appendResponses([fauxAssistantMessage("second run")]);
		await original.scheduler.continue(task.id, "carry on");
		await vi.waitFor(() =>
			expect(original.scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }),
		);
		await vi.waitFor(() =>
			expect(original.scheduler.unreadMessages([task.id])).toEqual([
				{ assignmentId: task.id, entry: expect.objectContaining({ messageId: "lost-1", possiblyStale: true }) },
			]),
		);
		await original.root.session.waitForIdle();
		await original.orchestrator.dispose();

		const recovered = await setup({ manager: SessionManager.open(manager.getSessionFile()!) });
		const child = recovered.children[0]!;
		expect(child.faux.state.callCount).toBe(0);
		await recovered.scheduler.continue(task.id, "resume after the restart");
		await vi.waitFor(() => expect(recovered.scheduler.inspect(task.id).inbox?.[0]?.readAt).toBeDefined());
		const redelivered = child.session.messages
			.map(getMessageText)
			.find((text) => text.includes("check the lexer too"));
		expect(redelivered).toContain("[Redelivered after a restart; possibly stale");
	});
});
