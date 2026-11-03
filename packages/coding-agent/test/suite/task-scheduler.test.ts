import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setImmediate } from "node:timers/promises";
import { Value } from "typebox/value";
import { type FauxResponseStep, fauxAssistantMessage, fauxText, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MAIN_TASK_ENTRY, proposePlan } from "../../src/core/main-task.ts";
import { createOrchestrator, type Orchestrator, type OrchestratorOptions } from "../../src/core/orchestrator.ts";
import { SCOUT_FINDING_ENTRY } from "../../src/core/scout-findings.ts";
import { HOST_CHILD } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import {
	AGENT_MESSAGE,
	type ScheduledTask,
	TASK_ENTRY,
	TASK_REPORT,
	TaskSchema,
} from "../../src/core/task-scheduler.ts";
import { latestTodos } from "../../src/core/todo.ts";
import { createHarness, getMessageText, getToolResult, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];
const temporaryDirs: string[] = [];

afterEach(async () => {
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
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
	} = {},
) {
	const root = await createHarness({
		sessionManager: options.manager,
		initialActiveToolNames: options.initialActiveToolNames,
	});
	harnesses.push(root);
	root.setResponses(Array.from({ length: 80 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
		limits: options.limits,
		createChildSession: async ({ sessionManager }) => {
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
	});
	orchestrators.push(orchestrator);
	return { root, children, orchestrator, scheduler: orchestrator.scheduler };
}

async function finished(
	scheduler: Orchestrator["scheduler"],
	id: string,
	status: ScheduledTask["status"] = "reported",
) {
	await vi.waitFor(() => expect(scheduler.inspect(id).status, JSON.stringify(scheduler.inspect(id))).toBe(status));
	return scheduler.inspect(id);
}

describe("orchestrator task scheduling", () => {
	it("accepts report-awaiting-confirmation status and legacy completed snapshots", () => {
		const snapshot = {
			id: "task-1",
			ownerId: "root-1",
			request: { role: "scout", task: "inspect parser" },
			status: "reported",
			attempt: 1,
			message: "inspect parser",
		};
		expect(Value.Check(TaskSchema, snapshot)).toBe(true);
		expect(Value.Check(TaskSchema, { ...snapshot, status: "completed" })).toBe(true);
		expect(Value.Check(TaskSchema, { ...snapshot, status: "awaiting_confirmation" })).toBe(false);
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
		expect(
			root.sessionManager
				.getBranch()
				.some((entry) => entry.type === "custom" && entry.customType === "pi.scout-finding"),
		).toBe(false);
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
		const archived = root.sessionManager
			.getBranch()
			.flatMap((entry) =>
				entry.type === "custom" && entry.customType === SCOUT_FINDING_ENTRY
					? [entry.data as { sourceTaskId: string; sourceStatus: string; finding: string }]
					: [],
			)
			.filter((finding) => finding.sourceTaskId === scout.id);
		expect(archived).toHaveLength(1);
		expect(archived[0]?.sourceStatus).toBe("cancelled");
		expect(archived[0]?.finding).toContain("[Partial execution material; status=cancelled");
		expect(archived[0]?.finding).toContain("partial scout context");

		const worker = await scheduler.delegate({ role: "worker", task: "cancel worker without scout archive" });
		await vi.waitFor(() => expect(scheduler.inspect(worker.id).status).toBe("running"));
		await vi.waitFor(() => expect(children[1].faux.state.callCount).toBe(2));
		await scheduler.cancel(worker.id);
		await vi.waitFor(() => expect(scheduler.inspect(worker.id).result).toBe("partial scout context"));
		expect(scheduler.inspect(worker.id)).toMatchObject({ result: "partial scout context" });
		expect(scheduler.inspect(worker.id).scoutArchiveStatus).toBeUndefined();
		expect(scheduler.inspect(worker.id).scoutArchiveError).toBeUndefined();
	});

	it("rejects a child whose async creation completes after navigating away and back", async () => {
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
		const task = await scheduler.delegate({ role: "scout", task: "create child during navigation" });
		await creationStarted;
		const running = root.sessionManager
			.getBranch()
			.findLast(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === TASK_ENTRY &&
					Value.Check(TaskSchema, entry.data) &&
					entry.data.id === task.id &&
					entry.data.status === "running",
			);
		if (!running) throw new Error("Running task snapshot was not saved");
		root.sessionManager.branch(anchor);
		releaseCreation();
		await factoryReturned;
		await scheduler.stopAll();
		await vi.waitFor(() => expect(scheduler.host.list(root.session.sessionId)).toHaveLength(0));
		expect(
			root.sessionManager.getEntries().some((entry) => entry.type === "custom" && entry.customType === HOST_CHILD),
		).toBe(false);
		root.sessionManager.branch(running.id);
		scheduler.reconcileAfterTreeNavigation();
		expect(scheduler.inspect(task.id).status).toBe("interrupted");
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
					Value.Check(TaskSchema, entry.data) &&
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
		expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "reported" });
		root.sessionManager.branch(anchor);
	});

	it("requires root evidence to explicitly complete a reported child without accepting the main task", async () => {
		const { scheduler } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect completion evidence" });
		await finished(scheduler, task.id);
		expect(() => scheduler.complete(task.id, [])).toThrow("Completion requires non-empty evidence");
		const completed = scheduler.complete(task.id, ["Reviewed the report and verified the cited source"]);
		expect(completed.status).toBe("completed");
		expect(completed.completionEvidence).toEqual(["Reviewed the report and verified the cited source"]);
		expect(scheduler.getMainTask()).toBeUndefined();
	});

	it("does not treat a child-completed todo as task completion", async () => {
		const { scheduler } = await setup({
			response: () => [
				fauxAssistantMessage([fauxToolCall("todo", { todos: [{ content: "run checks", status: "completed" }] })], {
					stopReason: "toolUse",
				}),
				fauxAssistantMessage("The todo is checked, but this is only self-reported progress."),
			],
		});
		const task = await scheduler.delegate({ role: "reviewer", task: "verify patch" });
		await finished(scheduler, task.id);
		const reported = scheduler.inspect(task.id);
		expect(reported.status).toBe("reported");
		const child = scheduler.host.session(reported.agentId!);
		expect(latestTodos(child.sessionManager.getBranch())).toEqual([{ content: "run checks", status: "completed" }]);
		expect(scheduler.inspect(task.id).status).toBe("reported");
	});

	it("allows a source-only review without forcing a validation command", async () => {
		const { scheduler, children } = await setup({
			response: () => [fauxAssistantMessage("Source review completed.")],
		});
		const task = await scheduler.delegate({ role: "reviewer", task: "inspect the patch and source" });
		await finished(scheduler, task.id);
		const child = children[0];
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
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["patch scope"],
			["Reviewed the changed parser path and its callers."],
		);
		expect(scheduler.complete(task.id, ["Root recorded the reviewer evidence"])).toMatchObject({
			status: "completed",
			reviewOutcome: "passed",
		});
	});

	it("requires a real persisted validation call/result when a reviewer cites one", async () => {
		const { scheduler } = await setup({
			configureChild: (child) => execFileSync("git", ["init"], { cwd: child.tempDir, stdio: "ignore" }),
			response: (index) =>
				index === 0
					? [fauxAssistantMessage("Review complete without running validation.")]
					: [
							fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], {
								stopReason: "toolUse",
							}),
							fauxAssistantMessage("Review complete; diff-check passed."),
						],
		});
		const noValidationTask = await scheduler.delegate({ role: "reviewer", task: "review without validation" });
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
		).toThrow("actual validation call");
		scheduler.recordReviewOutcome(
			noValidationTask.id,
			"incomplete",
			["source review"],
			[],
			["runtime checks not run"],
		);
		expect(scheduler.inspect(noValidationTask.id)).toMatchObject({ status: "reported", reviewOutcome: "incomplete" });
		expect(() => scheduler.complete(noValidationTask.id, ["review incomplete"])).toThrow(
			"Incomplete reviews cannot complete",
		);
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
		expect(scheduler.complete(noValidationTask.id, ["source issue found"])).toMatchObject({
			status: "completed",
			reviewOutcome: "issues_found",
		});

		const task = await scheduler.delegate({ role: "reviewer", task: "review the patch" });
		await finished(scheduler, task.id);
		const reported = scheduler.inspect(task.id);
		const child = scheduler.host.session(reported.agentId!);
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
		).toThrow("actual validation call");
		scheduler.recordReviewOutcome(
			task.id,
			"passed",
			["diff-check"],
			["diff-check completed successfully"],
			[],
			call.id,
		);
		const completed = scheduler.complete(task.id, ["Root accepted the source review evidence"]);
		expect(completed.status).toBe("completed");
		expect(completed.reviewOutcome).toBe("passed");
		expect(completed.validationCallId).toBe(call.id);
		expect(scheduler.getMainTask()).toBeUndefined();
	});

	it("does not reuse validation output from a previous task attempt", async () => {
		const { scheduler } = await setup({
			configureChild: (child) => execFileSync("git", ["init"], { cwd: child.tempDir, stdio: "ignore" }),
			response: () => [
				fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], { stopReason: "toolUse" }),
				fauxAssistantMessage("Attempt one verified the patch."),
				fauxAssistantMessage("Attempt two did not run validation."),
			],
		});
		const task = await scheduler.delegate({ role: "reviewer", task: "review across attempts" });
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
		await scheduler.continue(task.id, "Re-review after changes");
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "reported" }));
		expect(scheduler.inspect(task.id)).toMatchObject({
			reviewOutcome: undefined,
			reviewScope: undefined,
			reviewEvidence: undefined,
			reviewNotRun: undefined,
			validationCallId: undefined,
			completionEvidence: undefined,
		});
		expect(() =>
			scheduler.recordReviewOutcome(
				task.id,
				"passed",
				["current patch"],
				["stale attempt evidence"],
				[],
				firstCall.id,
			),
		).toThrow("actual validation call");
	});

	it("allows a source-based issues_found judgment despite non-zero validation output", async () => {
		const validationCwd = mkdtempSync(join(tmpdir(), "orchestrator-validation-"));
		temporaryDirs.push(validationCwd);
		const { scheduler } = await setup({
			manager: SessionManager.inMemory(validationCwd),
			configureChild: (child) => {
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
			response: () => [
				fauxAssistantMessage([fauxToolCall("validation", { profile: "diff-check" })], { stopReason: "toolUse" }),
				fauxAssistantMessage("Review found trailing whitespace."),
			],
		});
		const task = await scheduler.delegate({ role: "reviewer", task: "check whitespace" });
		await finished(scheduler, task.id);
		const reported = scheduler.inspect(task.id);
		const child = scheduler.host.session(reported.agentId!);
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
		expect(
			JSON.parse(result.message.content.map((part) => (part.type === "text" ? part.text : "")).join("\\n")),
		).toMatchObject({ termination: "exited", exitCode: 2, profile: "diff-check", taskId: task.id, attempt: 1 });
		scheduler.recordReviewOutcome(
			task.id,
			"issues_found",
			["whitespace validation"],
			["diff-check reported trailing whitespace"],
			[],
			call.id,
		);
		expect(scheduler.complete(task.id, ["Root confirmed a whitespace issue"])).toMatchObject({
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
			const { scheduler, children } = await setup({ response: () => [gate.response] });
			const first = await scheduler.delegate({ role, task: "Inspect parser edge cases" });
			const second = await scheduler.delegate({ role, task: "Inspect parser edge cases" });
			expect(second.id).not.toBe(first.id);
			expect(second).not.toHaveProperty("reused");
			expect(scheduler.list()).toHaveLength(2);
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

	it("creates independent contexts when explicitly requested", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "scout", task: "inspect parser", independent: true });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it.each(["reported", "failed", "cancelled"] as const)("does not reuse %s tasks", async (status) => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [
							status === "cancelled"
								? gate.response
								: fauxAssistantMessage("first result", {
										stopReason: status === "failed" ? "error" : "stop",
										errorMessage: status === "failed" ? "invalid input" : undefined,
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

	it("rechecks the main-task write gate when a dependency is about to release", async () => {
		const gate = barrier();
		const { scheduler, children, root } = await setup({ response: () => [gate.response] });
		const blocker = await scheduler.delegate({ role: "scout", task: "hold dependency" });
		await vi.waitFor(() => expect(children).toHaveLength(1));
		const worker = await scheduler.delegate({ role: "worker", task: "wait for dependency", dependsOn: [blocker.id] });
		expect(scheduler.inspect(worker.id).status).toBe("queued");
		root.sessionManager.appendCustomEntry(
			MAIN_TASK_ENTRY,
			proposePlan(undefined, "planned write", "wait for approval", { id: "main-queued", now: Date.now() }),
		);
		gate.release();
		await finished(scheduler, blocker.id);
		await vi.waitFor(() => expect(scheduler.inspect(worker.id).status).toBe("blocked"));
		expect(children).toHaveLength(1);
		expect(scheduler.inspect(worker.id).error).toContain("方案待用户确认");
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
		let nested: Promise<ScheduledTask> | undefined;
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
		expect(children).toHaveLength(0);
		expect(root.faux.state.callCount).toBe(0);
		const next = await scheduler.delegate({ role: "scout", task: "work after cancellation" });
		await finished(scheduler, next.id);
		expect(children).toHaveLength(1);
	});

	it("does not send work cancelled by the child-identity notification", async () => {
		const { scheduler, children } = await setup();
		let cancellation: Promise<ScheduledTask> | undefined;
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
		let dispatch: Promise<ScheduledTask> | undefined;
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
			await finished(scheduler, first.id, operation === "cancel" ? "reported" : "cancelled");
			expect(scheduler.inspect(second.id).status).toBe("cancelled");
			expect(running).not.toContain(second.id);
			expect(children).toHaveLength(operation === "cancel" ? 2 : 1);
		},
	);

	it.each(["delegate", "dependency release"] as const)(
		"cleans up active state after a running-state write fails during %s",
		async (trigger) => {
			const gate = barrier();
			const { scheduler, children, root } = await setup({
				response: () => (trigger === "dependency release" ? [gate.response] : [fauxAssistantMessage("done")]),
			});
			let blocker: ScheduledTask | undefined;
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
				expect(children).toHaveLength(trigger === "delegate" ? 0 : 1);
			} finally {
				storage.mockRestore();
				gate.release();
			}
			const next = await scheduler.delegate({ role: "scout", task: "work after storage recovers" });
			await finished(scheduler, next.id);
			expect(children).toHaveLength(trigger === "delegate" ? 1 : 2);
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
			let blocker: ScheduledTask | undefined;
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
				expect(children).toHaveLength(trigger === "delegate" ? 1 : 2);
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
				data.status !== "queued"
			) {
				failedWrites++;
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
			expect(children).toHaveLength(0);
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
					(phase === "completion" ? data.status === "reported" : data.status === "running" && "agentId" in data)
				) {
					injected = true;
					throw new Error("run-state storage failed");
				}
				return append(type, data);
			});
			try {
				const task = await scheduler.delegate({ role: "scout", task: "failed persistence" });
				await finished(scheduler, task.id, "failed");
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
		let continuation: Promise<ScheduledTask> | undefined;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "reported" || continued) return;
			continued = true;
			children[0].appendResponses([fauxAssistantMessage("feedback fixed")]);
			continuation = scheduler.continue(event.task.id, "fix the review finding");
		});
		const task = await scheduler.delegate({ role: "worker", task: "implement parser" });
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "reported" }));
		await continuation;
		expect(children).toHaveLength(1);
		expect(scheduler.inspect(task.id).result).toBe("feedback fixed");
	});

	it("waits for dependencies and blocks dependents when upstream work fails", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [gate.response]
					: [fauxAssistantMessage("invalid input", { stopReason: "error", errorMessage: "invalid input" })],
		});
		const first = await scheduler.delegate({ role: "scout", task: "find entry" });
		const second = await scheduler.delegate({ role: "reviewer", task: "review entry", dependsOn: [first.id] });
		const third = await scheduler.delegate({ role: "scout", task: "follow review", dependsOn: [second.id] });
		await vi.waitFor(() => expect(children).toHaveLength(1));
		expect(scheduler.inspect(second.id).status).toBe("queued");
		gate.release();
		await finished(scheduler, second.id, "failed");
		await finished(scheduler, third.id, "blocked");
		expect(children).toHaveLength(2);
	});

	it("keeps direct peer messages authenticated, context-only, and within the current root", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "reviewer", task: "review parser" });
		await vi.waitFor(() => expect(children).toHaveLength(2));
		await vi.waitFor(() => expect(children.every((child) => child.faux.state.callCount === 1)).toBe(true));
		const a = scheduler.inspect(first.id);
		const b = scheduler.inspect(second.id);
		const calls = children.map((child) => child.faux.state.callCount);
		const recipient = scheduler.host.session(b.agentId!);
		const sender = scheduler.host.session(a.agentId!);
		await scheduler.message(a.agentId!, b.agentId!, "entry is src/parser.ts:80; please check it");
		expect(children.map((child) => child.faux.state.callCount)).toEqual(calls);
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
		const message = recipient.messages.findLast(
			(item) => item.role === "custom" && item.customType === AGENT_MESSAGE,
		);
		expect(getMessageText(message)).toContain(a.agentId);
		expect(getMessageText(message)).toContain("not user authorization");
		expect(sender.messages.some((item) => item.role === "custom" && item.customType === AGENT_MESSAGE)).toBe(false);
		await expect(scheduler.message("forged-sender", b.agentId!, "take over")).rejects.toThrow("within");
		await expect(scheduler.message(a.agentId!, a.agentId!, "loop")).rejects.toThrow("yourself");
		expect(root.session.getActiveToolNames()).not.toEqual(expect.arrayContaining(["edit", "write", "bash"]));
		for (const child of children) {
			expect(child.session.getActiveToolNames()).toContain("agent_message");
			for (const name of ["delegate", "subagent", "tasks", "ask", "edit", "write", "bash"])
				expect(child.session.getActiveToolNames()).not.toContain(name);
		}
	});

	it.each(["scout", "reviewer"] as const)(
		"gives read-class %s inspection tools, todo, and peer messaging without write or delegation tools",
		async (role) => {
			const { root, scheduler } = await setup({
				initialActiveToolNames: ["read", "grep", "find", "ls", "todo", "ask", "write", "edit", "bash"],
			});
			const readTask = await scheduler.delegate({ role, task: "decide the change order" });
			const reader = await finished(scheduler, readTask.id);
			await root.session.waitForIdle();
			const readTools = scheduler.host.session(reader.agentId!).getActiveToolNames();
			expect(readTools).toEqual(expect.arrayContaining(["read", "grep", "find", "ls", "todo", "agent_message"]));
			for (const name of ["delegate", "tasks", "subagent", "ask", "create_goal", "edit", "write", "bash"])
				expect(readTools).not.toContain(name);

			const workerTask = await scheduler.delegate({ role: "worker", task: "implement the change" });
			const worker = await finished(scheduler, workerTask.id);
			const workerTools = scheduler.host.session(worker.agentId!).getActiveToolNames();
			expect(workerTools).toEqual(
				expect.arrayContaining(["read", "todo", "edit", "write", "bash", "agent_message"]),
			);
			for (const name of ["delegate", "tasks", "subagent", "ask", "create_goal"])
				expect(workerTools).not.toContain(name);
		},
	);

	it("gives the planner todo and peer messaging but no file-reading tools", async () => {
		const { root, scheduler } = await setup({
			initialActiveToolNames: ["read", "grep", "find", "ls", "todo", "ask", "write", "edit", "bash"],
		});
		const plannerTask = await scheduler.delegate({ role: "planner", task: "decide the change order" });
		const planner = await finished(scheduler, plannerTask.id);
		await root.session.waitForIdle();
		const plannerTools = scheduler.host.session(planner.agentId!).getActiveToolNames();
		expect(plannerTools).toEqual(expect.arrayContaining(["todo", "agent_message"]));
		for (const name of ["read", "grep", "find", "ls"]) expect(plannerTools).not.toContain(name);
		for (const name of ["delegate", "tasks", "subagent", "ask", "create_goal", "edit", "write", "bash"])
			expect(plannerTools).not.toContain(name);
	});

	it("starts at least 65 independent children concurrently and converges on cancellation", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		await Promise.all(
			Array.from({ length: 65 }, (_, index) =>
				scheduler.delegate({ role: "scout", task: `independent inspection ${index}`, independent: true }),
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
		const { scheduler, children, root } = await setup();
		const task = await scheduler.delegate({ role: "worker", task: "modify code" });
		await finished(scheduler, task.id);
		children[0].appendResponses([fauxAssistantMessage("fixed")]);
		await scheduler.continue(task.id, "fix the regression");
		await finished(scheduler, task.id);
		expect(children).toHaveLength(1);
		expect(root.session.systemPrompt).not.toContain("require explicit user confirmation");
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

	it("stops running and queued tasks without waking the root with cancellation reports", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "long inspection" });
		const second = await scheduler.delegate({ role: "scout", task: "dependent inspection", dependsOn: [first.id] });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		await scheduler.stopAll();
		expect(scheduler.inspect(first.id).status).toBe("cancelled");
		expect(scheduler.inspect(second.id).status).toBe("cancelled");
		expect(children).toHaveLength(1);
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
		const { scheduler } = await setup();
		const upstream = await scheduler.delegate({ role: "scout", task: "locate parser" });
		await finished(scheduler, upstream.id);
		expect(scheduler.inspect(upstream.id).status).toBe("reported");
		const next = await scheduler.delegate({
			role: "reviewer",
			task: "review located parser",
			dependsOn: [upstream.id],
		});
		await finished(scheduler, next.id);
		const done = scheduler.inspect(next.id);
		// Look the child up by task identity: concurrent creation order is not request order.
		const evidence = scheduler.host.session(done.agentId!).messages.map(getMessageText).join("\n");
		expect(evidence).toContain("child result");
		expect(evidence).toContain(upstream.id);
	});

	it("gives worker harnesses write tools without giving the orchestrator write tools", async () => {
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
		for (const name of ["write", "edit", "bash", "subagent"])
			expect(root.session.getActiveToolNames()).not.toContain(name);
		const child = scheduler.host.session(done.agentId!);
		expect(child.getActiveToolNames()).toContain("write");
		expect(child.getActiveToolNames()).toContain("agent_message");
		for (const name of ["delegate", "tasks", "subagent", "ask"])
			expect(child.getActiveToolNames()).not.toContain(name);
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("write", { path: `${file}.forbidden`, content: "root bypass" })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("refused"),
		]);
		await root.session.prompt("try a direct write");
		expect(existsSync(`${file}.forbidden`)).toBe(false);
		expect(getToolResult(root, "write").isError).toBe(true);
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

	it("cancels all workers after the orchestrator is interrupted", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const task = await scheduler.delegate({ role: "scout", task: "background inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		root.setResponses([gate.response]);
		const prompt = root.session.prompt("wait for my instructions");
		await vi.waitFor(() => expect(root.faux.state.callCount).toBe(1));
		await root.session.abort();
		await prompt;
		await finished(scheduler, task.id, "cancelled");
		gate.release();
	});

	it("exposes the delegation adapter to the model, delivers task reports, and has no plan workflow", async () => {
		const { scheduler, root } = await setup();
		root.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("delegate", {
						role: "scout",
						task: "inspect entry",
						context: ["only inspect"],
						acceptance: ["cite paths"],
					}),
				],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("inspection dispatched"),
			fauxAssistantMessage("evidence received"),
		]);
		await root.session.prompt("inspect this repository");
		const task = scheduler.list()[0];
		await finished(scheduler, task.id);
		await vi.waitFor(() =>
			expect(
				root.session.messages.some((message) => message.role === "custom" && message.customType === TASK_REPORT),
			).toBe(true),
		);
		await root.session.waitForIdle();
		expect(getToolResult(root, "delegate").isError).toBe(false);
		expect(root.session.getActiveToolNames()).not.toContain("plan");
		expect(
			root.sessionManager.getEntries().some((entry) => entry.type === "custom" && entry.customType === TASK_ENTRY),
		).toBe(true);
		expect(root.session.systemPrompt).not.toMatch(/remaining budget|agent budget/i);
	});
});
