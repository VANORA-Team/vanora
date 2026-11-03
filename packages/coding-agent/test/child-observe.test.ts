import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it } from "vitest";
import { SessionHost } from "../src/core/session-host.ts";
import { HOST_CHILD, HOST_RESULT } from "../src/core/session-host-state.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { type ScheduledTask, TASK_ENTRY, TaskScheduler } from "../src/core/task-scheduler.ts";
import { createChildObserveTool } from "../src/core/tools/child-observe.ts";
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
	const scheduler = new TaskScheduler({ host, root: root.session, getWorkerTools: () => [] });
	cleanups.push(() => scheduler.dispose());
	return { root, host, children, scheduler, tool: createChildObserveTool(host, scheduler) };
}

type ChildObserveTool = ReturnType<typeof createChildObserveTool>;
type ChildObserveParams = Parameters<ChildObserveTool["execute"]>[1];

function callTool(tool: ChildObserveTool, id: string, params: ChildObserveParams) {
	return tool.execute(id, params, undefined, undefined, undefined as never);
}

function addTask(root: Harness, agentId: string, id = "task-1") {
	const task: ScheduledTask = {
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
		expect(listed.details).toEqual([
			{
				taskId: "task-1",
				agentId: child.id,
				role: "worker",
				status: "failed",
				attempt: 2,
				currentBranchVisible: true,
				metadataAvailable: true,
			},
		]);

		const first = await callTool(tool, "inspect-first", { action: "inspect", taskId: "task-1", limit: 1 });
		expect(first.details).toMatchObject({
			task: {
				taskId: "task-1",
				agentId: child.id,
				status: "failed",
				attempt: 2,
				result: { total: 10000, offset: 0, nextOffset: 4000 },
			},
			transcript: { total: 7, nextOffset: 1, entries: [{ message: { role: "user" } }] },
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
			taskId: "task-1",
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

	it("lists persisted child references after restoration and rejects another root's child", async () => {
		const first = await setup();
		first.root.sessionManager.appendMessage({ role: "user", content: "Root request", timestamp: Date.now() });
		const ownedChild = await first.host.create({ parentId: first.root.session.sessionId });
		first.host.session(ownedChild.id).sessionManager.appendMessage({
			role: "user",
			content: "Persistent child message",
			timestamp: Date.now(),
		});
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
		const restoredHost = new SessionHost({
			createSession: async ({ sessionManager }) => {
				const child = await createHarness({ sessionManager });
				cleanups.push(() => child.cleanup());
				return child.session;
			},
		});
		restoredHost.attach(restoredRoot.session);
		cleanups.push(() => restoredHost.dispose());
		const scheduler = new TaskScheduler({ host: restoredHost, root: restoredRoot.session, getWorkerTools: () => [] });
		cleanups.push(() => scheduler.dispose());
		const tool = createChildObserveTool(restoredHost, scheduler);
		const listed = await callTool(tool, "list", { action: "list" });
		expect(listed.details).toMatchObject([
			{ agentId: ownedChild.id, status: "unavailable", metadataAvailable: false },
		]);
		const beforeInspect = restoredHost.list(restoredRoot.session.sessionId);
		const inspected = await callTool(tool, "persisted-inspect", { action: "inspect", sessionId: ownedChild.id });
		expect(inspected.details).toMatchObject({
			session: { id: ownedChild.id, parentId: restoredRoot.session.sessionId },
		});
		expect(restoredHost.list(restoredRoot.session.sessionId)).toEqual(beforeInspect);
		await expect(callTool(tool, "foreign", { action: "inspect", sessionId: foreignChild.id })).rejects.toThrow(
			"not a child of the current root session",
		);
		const ref = restoredRoot.sessionManager
			.getEntries()
			.find((entry) => entry.type === "custom" && entry.customType === HOST_CHILD);
		expect(ref).toBeDefined();
	});
});
