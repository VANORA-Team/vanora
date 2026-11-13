import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SessionHost } from "../../src/core/session-host.ts";
import { createSessionHost } from "../../src/core/session-host-sdk.ts";
import { HOST_DELIVERED, HOST_REPORT, HOST_RESULT, HOST_STATE } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { createHostAgentMessageTool } from "../../src/core/tools/agent-message.ts";
import { createSubagentTool } from "../../src/core/tools/subagent.ts";
import { createHarness, getMessageText, type Harness, type HarnessOptions } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(sessionManager?: SessionManager, childOptions?: HarnessOptions) {
	const root = await createHarness({ sessionManager });
	harnesses.push(root);
	const children: Harness[] = [];
	const host = new SessionHost({
		createSession: async ({ sessionManager }) => {
			const child = await createHarness({ ...childOptions, sessionManager });
			harnesses.push(child);
			children.push(child);
			return child.session;
		},
	});
	hosts.push(host);
	host.attach(root.session);
	return { root, host, children };
}

describe("native child sessions", () => {
	it("caps subagent nesting at three levels past the root", async () => {
		const { host, root } = await setup();
		const rootId = root.session.sessionId;
		const first = await host.create({ parentId: rootId });
		const second = await host.create({ parentId: first.id });
		const third = await host.create({ parentId: second.id });
		await expect(host.create({ parentId: third.id })).rejects.toThrow("Subagents may nest at most 3 levels deep");
	});

	it("configures every created child, nested ones included, with its parent id", async () => {
		const { host, root } = await setup();
		const configured: Array<{ child: string; parent: string }> = [];
		host.configureChildren((child, parentId) => configured.push({ child: child.sessionId, parent: parentId }));
		const first = await host.create({ parentId: root.session.sessionId });
		const nested = await host.create({ parentId: first.id });
		expect(configured).toEqual([
			{ child: first.id, parent: root.session.sessionId },
			{ child: nested.id, parent: first.id },
		]);
	});

	it("continues the same conversation after review without recreating its runtime", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("Implementation ready")]);
		await host.send(child.id, "Implement the parser");
		expect((await host.wait(child.id)).status).toBe("completed");
		expect(host.inspect(child.id).stage).toBe("working");
		host.setStage(child.id, "waiting_review");
		children[0].appendResponses([fauxAssistantMessage("Review findings fixed")]);
		await host.send(child.id, "Review: fix handling of an empty input");
		expect((await host.wait(child.id)).output).toBe("Review findings fixed");
		expect(children).toHaveLength(1);
		expect(host.session(child.id)).toBe(children[0].session);
		expect(children[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining([
				"Implement the parser",
				"Implementation ready",
				"Review: fix handling of an empty input",
			]),
		);
		expect(root.session.messages.map(getMessageText)).not.toContain("Implement the parser");
	});

	it("runs independent children concurrently and closes one without invalidating its parent", async () => {
		const { host, root, children } = await setup();
		const first = await host.create({ parentId: root.session.sessionId });
		const second = await host.create({ parentId: root.session.sessionId });
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		children[0].setResponses([
			async () => {
				await gate;
				return fauxAssistantMessage("first result");
			},
		]);
		children[1].setResponses([fauxAssistantMessage("second result")]);
		await host.send(first.id, "first task");
		await host.send(second.id, "second task");
		expect((await host.wait(second.id)).output).toBe("second result");
		expect(host.inspect(first.id).execution).toBe("running");
		release();
		await host.wait(first.id);
		await host.close(first.id);
		root.setResponses([fauxAssistantMessage("parent still works")]);
		await root.session.prompt("continue parent");
		expect(root.session.getLastAssistantText()).toBe("parent still works");
		expect(children[1].session.messages.map(getMessageText)).not.toContain("first task");
	});

	it("returns a final stall instead of reusing a previous successful answer", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].settingsManager.setRetryEnabled(false);
		children[0].setResponses([
			fauxAssistantMessage("old answer"),
			fauxAssistantMessage("", { stopReason: "error", errorMessage: "invalid request" }),
		]);
		await host.send(child.id, "first task");
		await host.wait(child.id);
		await host.send(child.id, "second task");
		expect(await host.wait(child.id)).toMatchObject({ status: "stalled", output: "", error: "invalid request" });
	});

	it("stalls a retryable model failure after retries are exhausted and keeps the conversation", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].settingsManager.setRetryEnabled(false);
		children[0].setResponses([
			fauxAssistantMessage("partial findings", { stopReason: "error", errorMessage: "429 Too Many Requests" }),
		]);
		await host.send(child.id, "investigate the retry path");
		expect(await host.wait(child.id)).toMatchObject({
			status: "stalled",
			output: "partial findings",
			error: "429 Too Many Requests",
		});
		expect(host.inspect(child.id).execution).toBe("stalled");
		// The stalled execution is not terminal: the same conversation accepts new work.
		children[0].appendResponses([fauxAssistantMessage("resumed findings")]);
		await host.send(child.id, "continue after the stall");
		expect(await host.wait(child.id)).toMatchObject({ status: "completed", output: "resumed findings" });
		expect(children).toHaveLength(1);
		expect(children[0].session.messages.map(getMessageText)).toContain("continue after the stall");
	});

	it("stalls a non-retryable quota model failure instead of failing it", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].settingsManager.setRetryEnabled(false);
		children[0].setResponses([
			fauxAssistantMessage("", { stopReason: "error", errorMessage: "insufficient_quota: billing limit reached" }),
		]);
		await host.send(child.id, "use the paid model");
		expect(await host.wait(child.id)).toMatchObject({
			status: "stalled",
			output: "",
			error: "insufficient_quota: billing limit reached",
		});
	});

	it("keeps a thrown agent error terminal as failed", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		vi.spyOn(children[0].session, "prompt").mockRejectedValue(new Error("agent runtime exploded"));
		await host.send(child.id, "break the runtime");
		expect(await host.wait(child.id)).toMatchObject({ status: "failed", error: "agent runtime exploded" });
		expect(host.inspect(child.id).execution).toBe("failed");
	});

	it("automatically delivers a background result exactly once without copying child history", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("concise report")]);
		root.setResponses([fauxAssistantMessage("parent received report")]);
		const received = new Promise<void>((resolve) => {
			const unsubscribe = root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		await host.send(child.id, "private child task", { recipientId: root.session.sessionId, background: true });
		await host.wait(child.id);
		await received;
		await host.deliver(child.id);
		await host.deliver(child.id);
		const reports = root.session.sessionManager
			.getEntries()
			.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT);
		expect(reports).toHaveLength(1);
		expect(root.session.messages.map(getMessageText).join("\n")).toContain("concise report");
		expect(root.session.messages.map(getMessageText)).not.toContain("private child task");
	});

	it("keeps background work alive after its parent finishes a normal turn", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		children[0].setResponses([
			async () => {
				await gate;
				return fauxAssistantMessage("background finished");
			},
		]);
		root.setResponses([fauxAssistantMessage("parent finished"), fauxAssistantMessage("report acknowledged")]);
		await host.send(child.id, "background task", { recipientId: root.session.sessionId, background: true });
		try {
			await root.session.prompt("finish the parent turn");
			expect(host.inspect(child.id).execution).toBe("running");
		} finally {
			release();
		}
		const delivered = new Promise<void>((resolve) => {
			const unsubscribe = root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		await host.wait(child.id);
		await delivered;
		expect(root.session.messages.map(getMessageText).join("\n")).toContain("background finished");
	});

	it("does not notify the parent for a synchronous result", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("synchronous report")]);
		await host.send(child.id, "task", { recipientId: root.session.sessionId });
		expect((await host.wait(child.id)).output).toBe("synchronous report");
		await host.deliver(child.id);
		expect(root.session.messages).toEqual([]);
	});

	it("holds a result when the requesting parent branch is no longer active", async () => {
		const { host, root, children } = await setup();
		root.setResponses([fauxAssistantMessage("branch one")]);
		await root.session.prompt("original request");
		const anchorId = root.sessionManager.getLeafId()!;
		const child = await host.create({ parentId: root.session.sessionId });
		root.sessionManager.resetLeaf();
		root.session.refreshContext();
		children[0].setResponses([fauxAssistantMessage("old branch report")]);
		await host.send(child.id, "task", { recipientId: root.session.sessionId, background: true, anchorId });
		await host.wait(child.id);
		expect(root.session.messages).toEqual([]);
		root.sessionManager.branch(anchorId);
		root.session.refreshContext();
		root.appendResponses([fauxAssistantMessage("received old branch report")]);
		const received = new Promise<void>((resolve) => {
			const unsubscribe = root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		await host.deliver(child.id);
		await received;
		expect(root.session.messages.map(getMessageText).join("\n")).toContain("old branch report");
	});

	it("restores saved review state and continues the child's original history", async () => {
		const initial = await createHarness();
		harnesses.push(initial);
		const manager = SessionManager.create(initial.tempDir, join(initial.tempDir, "sessions"));
		const { host, root, children } = await setup(manager);
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("implementation")]);
		await host.send(child.id, "implement parser");
		await host.wait(child.id);
		host.setStage(child.id, "waiting_review");
		await host.dispose();
		const restored = await setup(SessionManager.open(manager.getSessionFile()!));
		await restored.host.restore(restored.root.session.sessionId);
		expect(restored.host.inspect(child.id).stage).toBe("waiting_review");
		restored.children[0].setResponses([fauxAssistantMessage("fixed")]);
		await restored.host.send(child.id, "review feedback");
		await restored.host.wait(child.id);
		expect(restored.children[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining(["implement parser", "implementation", "review feedback"]),
		);
	});

	it("waits for automatic retry before returning a result", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].settingsManager.applyOverrides({ retry: { enabled: true, maxRetries: 1, baseDelayMs: 1 } });
		children[0].setResponses([
			// Retryable but not a rate limit: a rate-limited retry holds past the shared provider
			// cooldown window (60s), which is covered in agent-session-retry-events.
			fauxAssistantMessage("", { stopReason: "error", errorMessage: "overloaded_error" }),
			fauxAssistantMessage("recovered result"),
		]);
		await host.send(child.id, "task");
		expect(await host.wait(child.id)).toMatchObject({ status: "completed", output: "recovered result" });
		expect(
			host
				.session(child.id)
				.sessionManager.getEntries()
				.filter((entry) => entry.type === "custom" && entry.customType === HOST_RESULT),
		).toHaveLength(1);
	});

	it("stops an active child and clears queued work before accepting an explicit continuation", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		let started!: () => void;
		const running = new Promise<void>((resolve) => {
			started = resolve;
		});
		children[0].setResponses([
			async (_context, options) => {
				started();
				await new Promise<void>((resolve) => {
					if (options?.signal?.aborted) resolve();
					else options?.signal?.addEventListener("abort", () => resolve(), { once: true });
				});
				return fauxAssistantMessage("", { stopReason: "aborted" });
			},
		]);
		await host.send(child.id, "task");
		await running;
		await expect(host.send(child.id, "unspecified concurrent input")).rejects.toThrow("specify steer or followUp");
		await host.send(child.id, "queued work", { behavior: "followUp" });
		await host.stop(child.id);
		expect((await host.wait(child.id)).status).toBe("cancelled");
		expect(children[0].session.pendingMessageCount).toBe(0);
		expect(children[0].session.messages.map(getMessageText)).not.toContain("queued work");
		children[0].appendResponses([fauxAssistantMessage("explicitly resumed")]);
		await host.send(child.id, "continue after cancellation");
		expect((await host.wait(child.id)).output).toBe("explicitly resumed");
	});

	it("does not revive a stopped parent when its child finishes", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		await host.stop(root.session.sessionId);
		children[0].setResponses([fauxAssistantMessage("late result")]);
		await host.send(child.id, "task", { recipientId: root.session.sessionId, background: true });
		await host.wait(child.id);
		expect(root.faux.state.callCount).toBe(0);
		expect(root.session.messages).toEqual([]);
	});

	it("inherits only the selected branch and rejects unfinished tool calls", async () => {
		const { host, root, children } = await setup();
		root.setResponses([fauxAssistantMessage("selected answer")]);
		await root.session.prompt("selected question");
		const leaf = root.sessionManager.getLeafId()!;
		const child = await host.create({ parentId: root.session.sessionId, entryId: leaf });
		children[0].setResponses([fauxAssistantMessage("child answer")]);
		await host.send(child.id, "child question");
		await host.wait(child.id);
		expect(children[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining(["selected question", "selected answer", "child question"]),
		);
		const pendingId = root.sessionManager.appendMessage(
			fauxAssistantMessage([fauxToolCall("read", { path: "file" })], { stopReason: "toolUse" }),
		);
		await expect(host.create({ parentId: root.session.sessionId, entryId: pendingId })).rejects.toThrow(
			"unfinished tool calls",
		);
	});

	it("recovers an undelivered report and does not repeat it after a lost sender acknowledgement", async () => {
		const directory = await createHarness();
		harnesses.push(directory);
		const manager = SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions"));
		const original = await setup(manager);
		const child = await original.host.create({ parentId: original.root.session.sessionId });
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		original.children[0].setResponses([
			async () => {
				await gate;
				return fauxAssistantMessage("durable report");
			},
		]);
		await original.host.send(child.id, "task", { recipientId: original.root.session.sessionId, background: true });
		original.host.detach(original.root.session.sessionId);
		release();
		await original.host.wait(child.id);
		await original.host.dispose();
		const recovered = await setup(SessionManager.open(manager.getSessionFile()!));
		recovered.root.setResponses([fauxAssistantMessage("report received")]);
		const received = new Promise<void>((resolve) => {
			const unsubscribe = recovered.root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		await recovered.host.restore(recovered.root.session.sessionId);
		await received;
		await recovered.host.deliver(child.id);
		const childManager = recovered.children[0].sessionManager;
		const entries = childManager.getEntries();
		const acknowledgement = entries.findIndex(
			(entry) => entry.type === "custom" && entry.customType === HOST_DELIVERED,
		);
		expect(acknowledgement).toBeGreaterThan(0);
		const beforeAcknowledgement = [childManager.getHeader(), ...entries.slice(0, acknowledgement)];
		await recovered.host.dispose();
		writeFileSync(
			childManager.getSessionFile()!,
			`${beforeAcknowledgement.map((entry) => JSON.stringify(entry)).join("\n")}\n`,
		);
		const reopened = await setup(SessionManager.open(manager.getSessionFile()!));
		await reopened.host.restore(reopened.root.session.sessionId);
		expect(reopened.root.faux.state.callCount).toBe(0);
		expect(
			reopened.root.sessionManager
				.getEntries()
				.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT),
		).toHaveLength(1);
	});

	it("waits for automatic compaction recovery and pre-settlement continuation", async () => {
		let continued = false;
		const { host, root, children } = await setup(undefined, {
			models: [{ id: "faux-1", contextWindow: 1000, maxTokens: 100 }],
			settings: { compaction: { enabled: true, keepRecentTokens: 1, reserveTokens: 0 } },
			extensionFactories: [
				(pi) => {
					pi.on("session_before_compact", (event) => ({
						compaction: {
							summary: "recovered overflow",
							firstKeptEntryId: event.preparation.firstKeptEntryId,
							tokensBefore: event.preparation.tokensBefore,
						},
					}));
					pi.on("agent_before_settle", () => {
						if (continued) return;
						continued = true;
						return {
							entries: [
								{
									type: "custom_message",
									customType: "review-continuation",
									content: "finish checking",
									display: false,
								},
							],
							continue: true,
						};
					});
				},
			],
		});
		const results: string[] = [];
		host.subscribe((event) => {
			if (event.type === "subagent_result") results.push(event.result.output);
		});
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([
			fauxAssistantMessage("", { stopReason: "error", errorMessage: "prompt is too long" }),
			fauxAssistantMessage("draft"),
			fauxAssistantMessage("fully settled result"),
		]);
		await host.send(child.id, "x".repeat(5000));
		expect(await host.wait(child.id)).toMatchObject({ status: "completed", output: "fully settled result" });
		expect(results).toEqual(["fully settled result"]);
		expect(children[0].sessionManager.getEntries().some((entry) => entry.type === "compaction")).toBe(true);
	});

	it("rejects new work while stopping or closing instead of racing the cleanup", async () => {
		const { host, root } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const stopping = host.stop(child.id);
		await expect(host.send(child.id, "race stop")).rejects.toThrow("stopping");
		await stopping;
		const closing = host.close(child.id);
		await expect(host.send(child.id, "race close")).rejects.toThrow("stopping");
		await Promise.all([closing, host.close(child.id)]);
		expect(host.inspect(child.id).closed).toBe(true);
	});

	it.each(["shutdown", "detach"] as const)(
		"releases a child created while its parent is removed by %s",
		async (operation) => {
			const root = await createHarness();
			harnesses.push(root);
			let release!: () => void;
			const gate = new Promise<void>((resolve) => {
				release = resolve;
			});
			let created: Harness | undefined;
			const host = new SessionHost({
				createSession: async ({ sessionManager }) => {
					await gate;
					created = await createHarness({ sessionManager });
					harnesses.push(created);
					return created.session;
				},
			});
			hosts.push(host);
			host.attach(root.session);
			const creation = host.create({ parentId: root.session.sessionId }).catch((error: unknown) => error);
			const shutdown = operation === "shutdown" ? host.dispose() : undefined;
			if (operation === "detach") host.detach(root.session.sessionId);
			release();
			await expect(creation).resolves.toBeInstanceOf(Error);
			await shutdown;
			expect(host.list().filter((entry) => entry.parentId !== undefined)).toEqual([]);
			expect(() => created!.session.extensionRunner.createContext().isIdle()).toThrow("stale");
		},
	);

	it("can cancel waiting without stopping an independent child", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		children[0].setResponses([
			async () => {
				await gate;
				return fauxAssistantMessage("independent result");
			},
		]);
		await host.send(child.id, "independent task");
		const controller = new AbortController();
		const waiting = host.wait(child.id, controller.signal);
		controller.abort();
		try {
			await expect(waiting).rejects.toMatchObject({ name: "AbortError" });
			expect(host.inspect(child.id).execution).toBe("running");
		} finally {
			release();
		}
		expect((await host.wait(child.id)).output).toBe("independent result");
	});

	it("queues simultaneous follow-up input behind the initial prompt", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("initial answer"), fauxAssistantMessage("follow-up answer")]);
		await Promise.all([
			host.send(child.id, "initial task"),
			host.send(child.id, "queued task", { behavior: "followUp" }),
		]);
		expect(await host.wait(child.id)).toMatchObject({ status: "completed", output: "follow-up answer" });
		expect(children[0].session.messages.filter((message) => message.role === "user").map(getMessageText)).toEqual([
			"initial task",
			"queued task",
		]);
	});

	it.each(["running", "interrupted"] as const)(
		"does not automatically resume a restored %s parent on a late report",
		async (execution) => {
			const manager = SessionManager.inMemory();
			manager.appendCustomEntry(HOST_STATE, { stage: "working", execution });
			const { host, root, children } = await setup(manager);
			const child = await host.create({ parentId: root.session.sessionId });
			children[0].setResponses([fauxAssistantMessage("late result")]);
			await host.send(child.id, "task", { recipientId: root.session.sessionId, background: true });
			await host.wait(child.id);
			expect(root.session.messages).toEqual([]);
			expect(host.inspect(root.session.sessionId).execution).toBe("interrupted");
		},
	);

	it("does not start model work when saving its starting state fails", async () => {
		const { host, root, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("must not execute")]);
		const persistence = vi.spyOn(children[0].sessionManager, "appendCustomEntry").mockImplementationOnce(() => {
			throw new Error("storage failed");
		});
		try {
			await expect(host.send(child.id, "unrecorded task")).rejects.toThrow("storage failed");
			await host.wait(child.id).catch(() => undefined);
			expect(children[0].session.messages.filter((message) => message.role === "user")).toEqual([]);
		} finally {
			persistence.mockRestore();
		}
	});

	it("restores unfinished work as interrupted without making a model request", async () => {
		const manager = SessionManager.inMemory();
		manager.appendCustomEntry(HOST_STATE, { stage: "working", execution: "running" });
		const { host, root } = await setup(manager);
		expect(host.inspect(root.session.sessionId).execution).toBe("interrupted");
		expect((await host.wait(root.session.sessionId)).status).toBe("interrupted");
		expect(root.faux.state.callCount).toBe(0);
	});

	it("restores persisted child model and thinking instead of re-applying role config", async () => {
		const storage = await createHarness({
			models: [
				{ id: "faux-a", reasoning: true },
				{ id: "faux-b", reasoning: true },
			],
		});
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const parent = await createHarness({
			sessionManager: manager,
			models: [
				{ id: "faux-a", reasoning: true },
				{ id: "faux-b", reasoning: true },
			],
		});
		harnesses.push(parent);
		parent.session.setThinkingLevel("low");
		const agentDir = join(storage.tempDir, "agent");
		const childResources = {
			noExtensions: true,
			noSkills: true,
			noPromptTemplates: true,
			noThemes: true,
			noContextFiles: true,
		};
		const first = await createSessionHost({
			session: parent.session,
			agentDir,
			childResources,
		});
		hosts.push(first.host);
		const created = await first.host.create({
			parentId: parent.session.sessionId,
			model: "faux/faux-a",
			thinkingLevel: "low",
		});
		const child = first.host.session(created.id);
		expect(child.model?.id).toBe("faux-a");
		expect(child.thinkingLevel).toBe("low");
		await first.host.dispose();
		hosts.splice(hosts.indexOf(first.host), 1);

		mkdirSync(agentDir, { recursive: true });
		writeFileSync(
			join(agentDir, "settings.json"),
			JSON.stringify({ roles: { scout: { model: "faux/faux-b", thinkingLevel: "high" } } }),
		);
		const reopenedParent = await createHarness({
			sessionManager: SessionManager.open(manager.getSessionFile()!),
			models: [
				{ id: "faux-a", reasoning: true },
				{ id: "faux-b", reasoning: true },
			],
		});
		harnesses.push(reopenedParent);
		const second = await createSessionHost({
			session: reopenedParent.session,
			agentDir,
			childResources,
		});
		hosts.push(second.host);
		await second.host.restore(reopenedParent.session.sessionId);
		const restored = second.host.session(created.id);
		expect(restored.model?.id).toBe("faux-a");
		expect(restored.thinkingLevel).toBe("low");
	});

	it("deletes a child with its own children: gone from the listing and never reopened", async () => {
		const initial = await createHarness();
		harnesses.push(initial);
		const manager = SessionManager.create(initial.tempDir, join(initial.tempDir, "sessions"));
		const { host, root } = await setup(manager);
		const rootId = root.session.sessionId;
		const kept = await host.create({ parentId: rootId });
		const doomed = await host.create({ parentId: rootId });
		const grandchild = await host.create({ parentId: doomed.id });
		const tool = createSubagentTool(host, rootId);
		const deleted = await tool.execute(
			"delete",
			{ action: "delete", sessionId: doomed.id },
			undefined,
			undefined,
			undefined as never,
		);
		expect(deleted.details).toEqual({ sessionId: doomed.id, deleted: true });
		expect(host.list(rootId).map((info) => info.id)).toEqual([kept.id]);
		expect(() => host.inspect(grandchild.id)).toThrow("Unknown child session");
		await host.dispose();
		const restored = await setup(SessionManager.open(manager.getSessionFile()!));
		await restored.host.restore(restored.root.session.sessionId);
		expect(restored.host.list(restored.root.session.sessionId).map((info) => info.id)).toEqual([kept.id]);
	});

	it("returns from create and send at once and reports completion as a new message", async () => {
		const { host, root, children } = await setup();
		const rootId = root.session.sessionId;
		const tool = createSubagentTool(host, rootId);
		root.setResponses([fauxAssistantMessage("report received")]);
		const { promise: gate, resolve: release } = Promise.withResolvers<void>();
		await tool.execute("create", { action: "create" }, undefined, undefined, undefined as never);
		const sessionId = host.list(rootId)[0]!.id;
		children[0].setResponses([
			async () => {
				await gate;
				return fauxAssistantMessage("background answer");
			},
		]);
		const sent = await tool.execute(
			"send",
			{ action: "send", sessionId, message: "investigate" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(sent.details).toMatchObject({ id: sessionId, execution: "running" });
		const reported = new Promise<void>((resolve) => {
			const unsubscribe = root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		release();
		await reported;
		expect(root.session.messages.map(getMessageText).join("\n")).toContain("background answer");
	});

	it("queues a peer message for the recipient's next turn and ignores a repeated messageId", async () => {
		const { host, root, children } = await setup();
		const rootId = root.session.sessionId;
		const sender = await host.create({ parentId: rootId, name: "scout-a" });
		const recipient = await host.create({ parentId: rootId, name: "scout-b" });
		const other = await setup();
		const stranger = await other.host.create({ parentId: other.root.session.sessionId });
		const tool = createHostAgentMessageTool(host, sender.id);
		const first = await tool.execute(
			"m1",
			{ to: "scout-b", text: "entry is src/parser.ts:80", messageId: "m-1" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(first.details).toEqual({ to: recipient.id, messageId: "m-1" });
		const repeated = await tool.execute(
			"m2",
			{ to: recipient.id, text: "entry is src/parser.ts:80", messageId: "m-1" },
			undefined,
			undefined,
			undefined as never,
		);
		expect(repeated.details).toEqual({ to: recipient.id, messageId: "m-1", duplicate: true });
		// Queued, not injected: nothing ran and the message is not in the recipient's context yet.
		expect(children[1].faux.state.callCount).toBe(0);
		expect(children[1].session.messages).toEqual([]);
		children[1].setResponses([fauxAssistantMessage("checked line 80")]);
		await host.send(recipient.id, "continue your review");
		await host.wait(recipient.id);
		const texts = children[1].session.messages.map(getMessageText);
		expect(texts.filter((text) => text.includes("entry is src/parser.ts:80"))).toHaveLength(1);
		await expect(host.message(sender.id, stranger.id, "hello")).rejects.toThrow("Unknown child session");
	});

	it("redelivers a queued peer message after a restart, exactly once, and never swallows its resend", async () => {
		const initial = await createHarness();
		harnesses.push(initial);
		const manager = SessionManager.create(initial.tempDir, join(initial.tempDir, "sessions"));
		const { host, root, children } = await setup(manager);
		const rootId = root.session.sessionId;
		const sender = await host.create({ parentId: rootId, name: "scout-a" });
		const recipient = await host.create({ parentId: rootId, name: "scout-b" });
		children[1].setResponses([fauxAssistantMessage("first pass")]);
		await host.send(recipient.id, "start reviewing");
		await host.wait(recipient.id);
		expect(await host.message(sender.id, recipient.id, "entry is src/lexer.ts:12", { messageId: "m-9" })).toEqual({
			messageId: "m-9",
		});
		// The process stops before the recipient's next turn: the in-memory queue is gone.
		await host.dispose();

		const restored = await setup(SessionManager.open(manager.getSessionFile()!));
		await restored.host.restore(restored.root.session.sessionId);
		const reopened = restored.children.find((child) => child.session.sessionId === recipient.id)!;
		// Reopening queued it again, so a resend now is the duplicate it is.
		expect(
			await restored.host.message(sender.id, recipient.id, "entry is src/lexer.ts:12", { messageId: "m-9" }),
		).toEqual({ messageId: "m-9", duplicate: true });
		reopened.setResponses([fauxAssistantMessage("checked line 12")]);
		await restored.host.send(recipient.id, "continue");
		await restored.host.wait(recipient.id);
		const texts = reopened.session.messages.map(getMessageText);
		expect(texts.filter((text) => text.includes("entry is src/lexer.ts:12"))).toHaveLength(1);
		// Delivered now, a later resend stays a duplicate.
		expect(
			await restored.host.message(sender.id, recipient.id, "entry is src/lexer.ts:12", { messageId: "m-9" }),
		).toEqual({ messageId: "m-9", duplicate: true });
	});
});
