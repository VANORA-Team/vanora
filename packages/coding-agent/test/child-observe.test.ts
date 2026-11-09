import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getCurrentTools } from "@vanora/ai/utils/transcript";
import { fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it } from "vitest";
import type { AgentRole } from "../src/core/agent-roles.ts";
import { plannerPlanActions } from "../src/core/planner-plan.ts";
import { scoutFindingActions } from "../src/core/scout-findings.ts";
import { SessionHost } from "../src/core/session-host.ts";
import { HOST_CHILD, HOST_REPORT, HOST_RESULT } from "../src/core/session-host-state.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { type Assignment, TASK_ENTRY, TaskScheduler } from "../src/core/task-scheduler.ts";
import {
	type ChildObserveCapabilityProvider,
	type ChildRolePolicy,
	createChildObserveTool,
} from "../src/core/tools/child-observe.ts";
import { createHarness, type Harness } from "./suite/harness.ts";

const cleanups: Array<() => void | Promise<void>> = [];

afterEach(async () => {
	for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

async function setup() {
	const tempDir = mkdtempSync(join(tmpdir(), "child-observe-"));
	cleanups.push(() => rmSync(tempDir, { recursive: true, force: true }));
	const root = await createHarness({ sessionManager: SessionManager.create(tempDir, join(tempDir, "sessions")) });
	const children: Harness[] = [];
	const host = new SessionHost({
		createSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			children.push(child);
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
	});
	cleanups.push(() => scheduler.dispose());
	const capabilityProvider: ChildObserveCapabilityProvider = {
		getRolePolicy(role: AgentRole): ChildRolePolicy {
			const base =
				role === "scout" || role === "reviewer"
					? ["read", "grep", "find", "ls", "todo"]
					: role === "planner"
						? ["todo"]
						: [];
			const allowedToolNames = [
				...new Set([
					...base,
					"orchestrator_report",
					"findings",
					"planner_plan",
					...(role === "reviewer" ? ["validation"] : []),
				]),
			];
			return {
				role,
				allowedToolNames,
				actionRules: [
					{ toolName: "findings", allowedActions: [...scoutFindingActions(role)] },
					{ toolName: "planner_plan", allowedActions: [...plannerPlanActions(role)] },
				],
			};
		},
		getAttemptState: (task) => scheduler.getChildAttemptState(task),
		getRootTools: () => root.session.getAllTools(),
	};
	return {
		root,
		host,
		children,
		scheduler,
		capabilityProvider,
		tool: createChildObserveTool(host, scheduler, capabilityProvider),
	};
}

type ChildObserveTool = ReturnType<typeof createChildObserveTool>;
type ChildObserveParams = Parameters<ChildObserveTool["execute"]>[1];

function callTool(tool: ChildObserveTool, id: string, params: ChildObserveParams) {
	return tool.execute(id, params, undefined, undefined, undefined as never);
}

function addTask(root: Harness, agentId: string, id = "task-1") {
	const task: Assignment = {
		id,
		ownerId: root.session.sessionId,
		request: { role: "worker", task: "Implement a parser" },
		status: "failed",
		agentId,
		attempt: 2,
		message: "Retry implementation",
		result: "🙂".repeat(10000),
		error: "Model request failed",
	};
	root.sessionManager.appendCustomEntry(TASK_ENTRY, task);
}

describe("child observe tool", () => {
	it("lists associated children and inspects real, paginated transcript records and task metadata", async () => {
		const { root, host, children, scheduler, tool } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		addTask(root, child.id);
		const manager = children[0].sessionManager;
		manager.appendMessage({ role: "user", content: "Implement the parser", timestamp: Date.now() });
		manager.appendMessage(fauxAssistantMessage("First response"));
		manager.appendMessage(
			fauxAssistantMessage([{ type: "toolCall", id: "call-1", name: "read", arguments: { path: "file.ts" } }]),
		);
		manager.appendMessage({
			role: "toolResult",
			toolCallId: "call-1",
			toolName: "read",
			content: [{ type: "text", text: "file contents" }],
			timestamp: Date.now(),
			isError: false,
		});
		manager.appendMessage(
			fauxAssistantMessage([
				{ type: "thinking", thinking: "private reasoning" },
				{ type: "text", text: "Visible response" },
			]),
		);
		manager.appendCustomEntry("extension.private-state", { secret: "do not expose" });
		manager.appendCustomMessageEntry("peer.message", "Visible peer update", true, { secret: "private details" });
		manager.appendCustomMessageEntry("extension.hidden", "Hidden extension message", false);
		const largeEntryId = manager.appendMessage({
			role: "user",
			content: "large transcript record ".repeat(500),
			timestamp: Date.now(),
		});

		const listed = await callTool(tool, "list", { action: "list" });
		expect(listed.details).toEqual({
			children: [
				{
					assignmentId: "task-1",
					agentId: child.id,
					role: "worker",
					task: "Implement a parser",
					status: "failed",
					attempt: 2,
					onCurrentBranch: true,
					runtimeState: "loaded",
					taskTruncated: false,
				},
			],
			pagination: { offset: 0, limit: 10, total: 1, nextOffset: null },
		});

		const first = await callTool(tool, "inspect-first", { action: "inspect", assignmentId: "task-1", limit: 1 });
		expect(first.details).toMatchObject({
			task: {
				assignmentId: "task-1",
				agentId: child.id,
				status: "failed",
				attempt: 2,
				result: { total: 10000, offset: 0, nextOffset: 4000 },
			},
			capabilities: {
				subject: "child",
				metadataSource: "live",
				metadataScope: "child_registry",
				attemptState: "inactive_attempt",
			},
			transcript: { total: 7, nextOffset: 1, entries: [{ message: { role: "user" } }] },
		});
		const liveCapabilities = (
			first.details as {
				capabilities: {
					tools: Array<{ name: string; parameters?: unknown; exposure?: string }>;
					nestedCallableNames: string[];
					logicalActiveNames: string[];
				};
			}
		).capabilities;
		expect(liveCapabilities.tools.find((tool) => tool.name === "read")).not.toHaveProperty("parameters");
		expect(liveCapabilities.logicalActiveNames).toContain("read");
		expect(liveCapabilities.nestedCallableNames).toContain("read");
		const modelOnly = liveCapabilities.tools.find((tool) => tool.exposure === "model-only");
		if (modelOnly) expect(liveCapabilities.nestedCallableNames).not.toContain(modelOnly.name);
		const readDetail = await callTool(tool, "read-schema", {
			action: "inspect",
			assignmentId: "task-1",
			toolName: "read",
		});
		expect(readDetail.details).toMatchObject({
			capabilities: { requestedToolName: "read", tools: [{ name: "read", parameters: { type: "object" } }] },
		});
		expect(readDetail.details).not.toHaveProperty("transcript");
		const missingTool = await callTool(tool, "unknown-schema", {
			action: "inspect",
			assignmentId: "task-1",
			toolName: "not_registered",
		});
		expect(missingTool.details).toMatchObject({
			capabilities: {
				tools: [],
				metadataMissingNames: expect.arrayContaining([
					"not_registered",
					"orchestrator_report",
					"findings",
					"planner_plan",
				]),
			},
		});
		const second = await callTool(tool, "inspect-second", {
			action: "inspect",
			sessionId: child.id,
			offset: 1,
			limit: 5,
		});
		const result = second.details as { transcript: { entries: Array<{ message?: { content?: unknown } }> } };
		expect(result.transcript.entries).toHaveLength(5);
		expect(JSON.stringify(result)).toContain("Visible response");
		expect(JSON.stringify(result)).toContain("call-1");
		expect(JSON.stringify(result)).toContain("file contents");
		expect(result.transcript.entries).toContainEqual(
			expect.objectContaining({ type: "custom_message", content: "Visible peer update" }),
		);
		expect(JSON.stringify(result)).not.toContain("private reasoning");
		expect(JSON.stringify(result)).not.toContain("extension.private-state");
		expect(JSON.stringify(result)).not.toContain("do not expose");
		expect(JSON.stringify(result)).not.toContain("private details");
		expect(JSON.stringify(result)).not.toContain("Hidden extension message");
		const nextResult = await callTool(tool, "result-page", {
			action: "inspect",
			assignmentId: "task-1",
			resultOffset: 4000,
			resultLimit: 6000,
		});
		expect(
			(nextResult.details as { task: { result: { text: string; nextOffset: number | null } } }).task.result,
		).toMatchObject({
			text: "🙂".repeat(6000),
			nextOffset: null,
		});
		const fragment = await callTool(tool, "fragment-page", {
			action: "inspect",
			sessionId: child.id,
			fragmentEntryId: largeEntryId,
			fragmentOffset: 0,
			fragmentLimit: 8000,
		});
		expect(fragment.details).toMatchObject({
			transcript: { total: expect.any(Number), nextOffset: expect.any(Number) },
		});
		expect(JSON.stringify(fragment.details)).toContain("large transcript record");
		expect(scheduler.list()).toHaveLength(1);
	});

	it("loads persisted task entries by the literal customType and normalizes legacy reported status", async () => {
		// TASK_ENTRY is frozen on-disk data. childTasks skips entries whose customType differs, so a
		// rename hides every historical assignment from list/inspect without an error.
		expect(TASK_ENTRY).toBe("vanora.orchestrator.task");
		const { root, host, tool } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const task: Assignment = {
			id: "legacy-assignment",
			ownerId: root.session.sessionId,
			request: { role: "worker", task: "Legacy reported work" },
			status: "reported",
			agentId: child.id,
			attempt: 1,
			message: "Legacy reported work",
		};
		root.sessionManager.appendCustomEntry("vanora.orchestrator.task", task);
		const listed = await callTool(tool, "legacy-list", { action: "list" });
		expect(listed.details).toMatchObject({
			children: [{ assignmentId: "legacy-assignment", agentId: child.id, status: "completed" }],
		});
	});

	it("reports prospective worker candidates without inventing child availability or metadata", async () => {
		const { tool } = await setup();
		const result = await callTool(tool, "prospective", { action: "inspect", prospectiveWorker: true });
		expect(result.details).toMatchObject({
			capabilities: {
				subject: "new_worker",
				metadataScope: "root_candidates",
				metadataSource: "unknown",
				attemptState: "not_created",
				expectedRoleToolsAreAvailabilityGuarantee: false,
				perCallAuthorizationRequired: true,
				tools: [],
				metadataMissingNames: expect.arrayContaining(["orchestrator_report", "findings", "planner_plan"]),
			},
		});
		await expect(
			callTool(tool, "invalid-selectors", { action: "inspect", prospectiveWorker: true, sessionId: "child" }),
		).rejects.toThrow("exactly one");
		await expect(callTool(tool, "invalid-list", { action: "list", offset: 0, toolName: "read" })).rejects.toThrow(
			"list does not accept field(s): toolName",
		);
	});

	it("accepts assignmentId for assignment identity and does not alias taskId", async () => {
		const { root, host, tool } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		addTask(root, child.id);
		const listed = await callTool(tool, "alias-list", { action: "list" });
		const items = (listed.details as { children: Array<Record<string, unknown>> }).children;
		// The list result keys one assignment per child by assignmentId, not taskId.
		expect(items).toEqual([expect.objectContaining({ assignmentId: "task-1" })]);
		expect(items[0]).not.toHaveProperty("taskId");
		const inspected = await callTool(tool, "alias-inspect", { action: "inspect", assignmentId: "task-1" });
		expect((inspected.details as { task: Record<string, unknown> }).task).toMatchObject({ assignmentId: "task-1" });
		expect((inspected.details as { task: Record<string, unknown> }).task).not.toHaveProperty("taskId");
		// No backward-compatible alias: taskId is no longer an inspect selector.
		await expect(callTool(tool, "alias-task-id", { action: "inspect", taskId: "task-1" } as never)).rejects.toThrow(
			"exactly one of sessionId, assignmentId, or prospectiveWorker=true",
		);
	});

	it("paginates a large persisted host result by sessionId without repeating the full output", async () => {
		const { root, host, children, tool } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const output = "host-result-🙂".repeat(900);
		children[0].sessionManager.appendCustomEntry(HOST_RESULT, {
			id: "delivery-1",
			result: { sessionId: child.id, status: "completed", output },
			background: false,
		});
		const pages: string[] = [];
		let offset = 0;
		while (true) {
			const page = await callTool(tool, `result-page-${offset}`, {
				action: "inspect",
				sessionId: child.id,
				resultOffset: offset,
				resultLimit: 3000,
			});
			const details = page.details as {
				task: null;
				session: { result: { output: { offset: number; total: number; text: string; nextOffset: number | null } } };
			};
			const outputPage = details.session.result.output;
			expect(details.task).toBeNull();
			expect(outputPage.offset).toBe(offset);
			expect(outputPage.total).toBe(Array.from(output).length);
			pages.push(outputPage.text);
			if (outputPage.nextOffset === null) break;
			offset = outputPage.nextOffset;
			expect(JSON.stringify(page.details)).not.toContain(output);
		}
		expect(pages.join("")).toBe(output);
	});

	it("delivers a bounded child completion preview while keeping the full transcript inspectable", async () => {
		const { root, host, children, tool } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const output = `BEGIN🙂\n${"m".repeat(6000)}\nUNIQUE_MIDDLE_MARKER\n${"n".repeat(6000)}\nEND🙂`;
		children[0].setResponses([fauxAssistantMessage(output)]);
		root.setResponses([fauxAssistantMessage("Continue from the completion preview.")]);
		const delivered = new Promise<void>((resolve) => {
			const unsubscribe = root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});

		await host.send(child.id, "Complete the child task", { recipientId: root.session.sessionId, background: true });
		await host.wait(child.id);
		await delivered;

		const report = root.sessionManager
			.getEntries()
			.findLast((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT);
		if (report?.type !== "custom_message") throw new Error("Expected a child completion report");
		const reportText =
			typeof report.content === "string"
				? report.content
				: report.content.map((block) => ("text" in block ? block.text : "")).join("");
		const payload = JSON.parse(reportText.slice(reportText.indexOf("\n") + 1)) as {
			sessionId: string;
			agentId: string;
			deliveryId: string;
			status: string;
			summary: string;
			summaryTruncated: boolean;
		};
		expect(payload).toMatchObject({
			sessionId: child.id,
			agentId: child.id,
			deliveryId: expect.any(String),
			status: "completed",
			summaryTruncated: true,
		});
		expect(payload.summary.length).toBeLessThanOrEqual(2000);
		expect(payload.summary).toContain("BEGIN🙂");
		expect(payload.summary).toContain("END🙂");
		expect(payload.summary).not.toContain("UNIQUE_MIDDLE_MARKER");
		expect(reportText.length).toBeLessThan(3000);

		const savedResult = children[0].sessionManager
			.getEntries()
			.findLast((entry) => entry.type === "custom" && entry.customType === HOST_RESULT);
		if (savedResult?.type !== "custom") throw new Error("Expected a persisted child result");
		expect(savedResult.data).toMatchObject({ result: { output } });

		const inspected = await callTool(tool, "completion-transcript", {
			action: "inspect",
			sessionId: child.id,
			limit: 10,
		});
		const transcript = (inspected.details as { transcript: { entries: Array<{ entryId: string; type: string }> } })
			.transcript;
		const largeRecord = transcript.entries.find((entry) => entry.type === "large_record");
		if (!largeRecord) throw new Error("Expected the child answer to be available as a transcript fragment");
		const fragments: string[] = [];
		let fragmentOffset = 0;
		while (true) {
			const fragment = await callTool(tool, `completion-fragment-${fragmentOffset}`, {
				action: "inspect",
				sessionId: child.id,
				fragmentEntryId: largeRecord.entryId,
				fragmentOffset,
				fragmentLimit: 8000,
			});
			const page = (fragment.details as { transcript: { text: string; nextOffset: number | null } }).transcript;
			fragments.push(page.text);
			if (page.nextOffset === null) break;
			fragmentOffset = page.nextOffset;
		}
		const answerRecord = JSON.parse(fragments.join("")) as {
			message: { content: Array<{ type: string; text?: string }> };
		};
		expect(answerRecord.message.content.find((block) => block.type === "text")?.text).toBe(output);
	});

	it("lists persisted child references after restoration and rejects another root's child", async () => {
		const first = await setup();
		first.root.sessionManager.appendMessage({ role: "user", content: "Root request", timestamp: Date.now() });
		const ownedChild = await first.host.create({ parentId: first.root.session.sessionId });
		const ownedSession = first.host.session(ownedChild.id);
		ownedSession.sessionManager.appendMessage({
			role: "user",
			content: "Persistent child message",
			timestamp: Date.now(),
		});
		const activeNames = new Set(ownedSession.getActiveToolNames());
		ownedSession.sessionManager.appendMessage({
			role: "system",
			content: "Recorded formal tool declaration",
			toolsAdded: ownedSession
				.getAllTools()
				.filter((tool) => activeNames.has(tool.name) && tool.exposure !== "hidden")
				.map(({ name, description, parameters }) => ({ name, description, parameters })),
			timestamp: Date.now(),
		});
		const unknownChild = await first.host.create({ parentId: first.root.session.sessionId });
		const unknownManager = first.host.session(unknownChild.id).sessionManager;
		unknownManager.appendMessage({
			role: "system",
			content: "Remove all formal declarations for the historical-unknown fixture",
			toolsRemoved: getCurrentTools(unknownManager.buildSessionContext().messages).map(({ name }) => ({ name })),
			timestamp: Date.now(),
		});
		await first.host.close(unknownChild.id);
		const externalRoot = await createHarness();
		cleanups.push(() => externalRoot.cleanup());
		first.host.attach(externalRoot.session);
		const foreignChild = await first.host.create({ parentId: externalRoot.session.sessionId });
		first.host.detach(first.root.session.sessionId);
		// Restore the original root in a fresh host: its persisted child link must be sufficient.
		const restoredRoot = await createHarness({
			sessionManager: SessionManager.open(first.root.sessionManager.getSessionFile()!),
		});
		cleanups.push(() => restoredRoot.cleanup());
		let restoredFactoryCalls = 0;
		const restoredHost = new SessionHost({
			createSession: async ({ sessionManager }) => {
				restoredFactoryCalls++;
				const child = await createHarness({ sessionManager });
				cleanups.push(() => child.cleanup());
				return child.session;
			},
		});
		restoredHost.attach(restoredRoot.session);
		cleanups.push(() => restoredHost.dispose());
		const scheduler = new TaskScheduler({
			host: restoredHost,
			root: restoredRoot.session,
			settingsManager: restoredRoot.settingsManager,
			getWorkerTools: () => [],
		});
		cleanups.push(() => scheduler.dispose());
		const tool = createChildObserveTool(restoredHost, scheduler, first.capabilityProvider);
		const listed = await callTool(tool, "list", { action: "list" });
		expect(listed.details).toMatchObject({
			children: [
				{ agentId: ownedChild.id, status: null, runtimeState: "not_loaded" },
				{ agentId: unknownChild.id, status: null, runtimeState: "not_loaded" },
			],
			pagination: { total: 2, nextOffset: null },
		});
		const beforeInspect = restoredHost.list(restoredRoot.session.sessionId);
		const inspected = await callTool(tool, "persisted-inspect", { action: "inspect", sessionId: ownedChild.id });
		expect(inspected.details).toMatchObject({
			session: { id: ownedChild.id, parentId: restoredRoot.session.sessionId },
		});
		expect(restoredHost.list(restoredRoot.session.sessionId)).toEqual(beforeInspect);
		expect(inspected.details).toMatchObject({
			capabilities: {
				metadataSource: "historical",
				metadataScope: "last_request",
				logicalActiveNames: null,
				nestedCallableNames: null,
			},
		});
		const historicalTools = (inspected.details as { capabilities: { tools: Array<Record<string, unknown>> } })
			.capabilities.tools;
		expect(historicalTools.length).toBeGreaterThan(0);
		expect(historicalTools[0]).not.toHaveProperty("exposure");
		const unknown = await callTool(tool, "historical-unknown", { action: "inspect", sessionId: unknownChild.id });
		expect(unknown.details).toMatchObject({
			capabilities: {
				metadataSource: "unknown",
				metadataScope: "none",
				rolePolicy: null,
				expectedRoleTools: null,
				lastRequestDeclaredNames: null,
				logicalActiveNames: null,
				nestedCallableNames: null,
				tools: [],
			},
		});
		expect(restoredFactoryCalls).toBe(0);
		await expect(callTool(tool, "foreign", { action: "inspect", sessionId: foreignChild.id })).rejects.toThrow(
			"not a child of the current root session",
		);
		const ref = restoredRoot.sessionManager
			.getEntries()
			.find((entry) => entry.type === "custom" && entry.customType === HOST_CHILD);
		expect(ref).toBeDefined();
	});
});
