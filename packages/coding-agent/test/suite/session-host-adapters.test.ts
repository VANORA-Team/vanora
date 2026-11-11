import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { Type } from "typebox";
import { fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it } from "vitest";
import type { InlineExtension } from "../../src/core/extensions/types.ts";
import type { SessionHost } from "../../src/core/session-host.ts";
import { createSessionHost } from "../../src/core/session-host-sdk.ts";
import { HOST_DELIVERED, HOST_REPORT } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { handleSubagentCommand } from "../../src/modes/rpc/rpc-subagents.ts";
import { createHarness, getMessageText, getToolResult, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(sessionManager?: SessionManager) {
	const parent = await createHarness({ sessionManager });
	harnesses.push(parent);
	const children: Harness[] = [];
	const { host } = await createSessionHost({
		session: parent.session,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			children.push(child);
			child.setResponses([fauxAssistantMessage("child result")]);
			return child.session;
		},
	});
	hosts.push(host);
	return { parent, children, host };
}

describe("native subagent adapters", () => {
	it("lets a model create a child and continue that same session after review", async () => {
		const { parent, children, host } = await setup();
		parent.setResponses([
			fauxAssistantMessage(
				[fauxToolCall("subagents", { action: "create", message: "implement parser", background: false })],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("ready for review"),
		]);
		await parent.session.prompt("delegate the implementation");
		const child = host.list(parent.session.sessionId)[0];
		expect(child.result?.output).toBe("child result");
		expect(getToolResult(parent, "subagents").isError).toBe(false);
		children[0].appendResponses([fauxAssistantMessage("findings fixed")]);
		parent.appendResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("subagents", {
						action: "send",
						sessionId: child.id,
						message: "review feedback",
						background: false,
					}),
				],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("ready for acceptance"),
		]);
		await parent.session.prompt("send the review feedback");
		expect(host.list(parent.session.sessionId)).toHaveLength(1);
		expect(children[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining(["implement parser", "review feedback"]),
		);
		expect(host.inspect(child.id).result?.output).toBe("findings fixed");
	});

	it("does not deliver a background report again after the model waits for that result", async () => {
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const { parent, host } = await setup(manager);
		parent.settingsManager.setRetryEnabled(false);
		parent.setResponses([
			fauxAssistantMessage(
				[fauxToolCall("subagents", { action: "create", message: "delegated work", background: true })],
				{ stopReason: "toolUse" },
			),
			() =>
				fauxAssistantMessage(
					[fauxToolCall("subagents", { action: "wait", sessionId: host.list(parent.session.sessionId)[0].id })],
					{ stopReason: "toolUse" },
				),
			fauxAssistantMessage("report received synchronously"),
		]);
		await parent.session.prompt("start background work and then wait for its result");
		await parent.session.waitForIdle();
		const child = host.list(parent.session.sessionId)[0];
		await host.deliver(child.id);
		await parent.session.waitForIdle();
		expect(getToolResult(parent, "subagents")).toMatchObject({
			details: { status: "completed", output: "child result" },
		});
		expect(
			parent.sessionManager
				.getEntries()
				.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT),
		).toEqual([]);
		const childManager = host.session(child.id).sessionManager;
		const entries = childManager.getEntries();
		const acknowledgement = entries.findIndex(
			(entry) => entry.type === "custom" && entry.customType === HOST_DELIVERED,
		);
		expect(acknowledgement).toBeGreaterThan(0);
		const beforeAcknowledgement = [childManager.getHeader(), ...entries.slice(0, acknowledgement)];
		await host.dispose();
		writeFileSync(
			childManager.getSessionFile()!,
			`${beforeAcknowledgement.map((entry) => JSON.stringify(entry)).join("\n")}\n`,
		);
		const reopened = await setup(SessionManager.open(manager.getSessionFile()!));
		await reopened.parent.session.waitForIdle();
		expect(
			reopened.parent.sessionManager
				.getEntries()
				.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT),
		).toEqual([]);
		expect(reopened.parent.faux.state.callCount).toBe(0);
	});

	it("routes RPC child commands without replacing the root conversation", async () => {
		const { parent, host } = await setup();
		const rootId = parent.session.sessionId;
		await handleSubagentCommand(host, rootId, { type: "subagent_create", name: "reviewer" });
		const child = host.list(rootId)[0];
		expect(await handleSubagentCommand(host, rootId, { type: "subagent_list" })).toEqual({ sessions: [child] });
		await handleSubagentCommand(host, rootId, {
			type: "subagent_send",
			sessionId: child.id,
			message: "review parser",
		});
		expect(await handleSubagentCommand(host, rootId, { type: "subagent_wait", sessionId: child.id })).toMatchObject({
			output: "child result",
			status: "completed",
		});
		expect(
			await handleSubagentCommand(host, rootId, {
				type: "subagent_stage",
				sessionId: child.id,
				stage: "waiting_acceptance",
			}),
		).toMatchObject({ stage: "waiting_acceptance" });
		expect(host.session(rootId)).toBe(parent.session);
		expect(parent.session.messages).toEqual([]);
	});

	it("creates independent SDK resources and enforces the child allowlist for indirect MCP calls", async () => {
		let restrictedExecutions = 0;
		const extension: InlineExtension = (pi) => {
			let count = 0;
			pi.registerTool({
				name: "local_counter",
				label: "Counter",
				description: "Count session-local calls",
				parameters: Type.Object({}),
				execute: async () => ({ content: [{ type: "text", text: String(++count) }], details: {} }),
			});
			pi.registerTool({
				name: "mcp__test__restricted",
				label: "Restricted",
				description: "Restricted test tool",
				exposure: "codemode",
				parameters: Type.Object({}),
				execute: async () => {
					restrictedExecutions++;
					return { content: [{ type: "text", text: "restricted execution" }], details: {} };
				},
			});
			pi.registerTool({
				name: "indirect_call",
				label: "Indirect",
				description: "Try a nested call",
				parameters: Type.Object({}),
				execute: async (_id, _params, _signal, _update, ctx) => {
					const outcome = await ctx.executeTool("mcp__test__restricted", {});
					return { ...outcome.result, isError: outcome.isError };
				},
			});
		};
		const parent = await createHarness({ extensionFactories: [extension] });
		harnesses.push(parent);
		const { host } = await createSessionHost({
			session: parent.session,
			agentDir: join(parent.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noPromptTemplates: true,
				noThemes: true,
				noContextFiles: true,
				disabledBuiltinExtensions: ["mcp"],
				extensionFactories: [extension],
			},
		});
		hosts.push(host);
		const first = await host.create({
			parentId: parent.session.sessionId,
			cwd: parent.tempDir,
			tools: ["local_counter", "indirect_call"],
		});
		const second = await host.create({
			parentId: parent.session.sessionId,
			cwd: parent.tempDir,
			tools: ["local_counter"],
		});
		parent.setResponses([
			fauxAssistantMessage([fauxToolCall("local_counter", {})], { stopReason: "toolUse" }),
			fauxAssistantMessage("first child"),
			fauxAssistantMessage([fauxToolCall("local_counter", {})], { stopReason: "toolUse" }),
			fauxAssistantMessage("second child"),
			fauxAssistantMessage([fauxToolCall("indirect_call", {})], { stopReason: "toolUse" }),
			fauxAssistantMessage("call denied"),
		]);
		await host.send(first.id, "count");
		await host.wait(first.id);
		await host.send(second.id, "count");
		await host.wait(second.id);
		for (const id of [first.id, second.id]) {
			const messages = host.session(id).messages;
			expect(getMessageText(messages.findLast((message) => message.role === "toolResult"))).toBe("1");
		}
		await host.send(first.id, "try the restricted tool indirectly");
		await host.wait(first.id);
		const denied = host.session(first.id).messages.findLast((message) => message.role === "toolResult");
		expect(denied).toMatchObject({ isError: true });
		expect(restrictedExecutions).toBe(0);
		expect(
			host
				.session(first.id)
				.getAllTools()
				.map((tool) => tool.name),
		).not.toContain("mcp__test__restricted");
		expect(host.session(first.id).modelRuntime).not.toBe(parent.session.modelRuntime);
		await host.close(first.id);
		parent.appendResponses([
			fauxAssistantMessage([fauxToolCall("local_counter", {})], { stopReason: "toolUse" }),
			fauxAssistantMessage("parent still works"),
		]);
		await parent.session.prompt("count in parent");
		expect(getMessageText(getToolResult(parent, "local_counter"))).toBe("1");
	});

	it("does not grant a child direct tools that are disabled in its parent", async () => {
		const parent = await createHarness();
		harnesses.push(parent);
		const file = join(parent.tempDir, "disabled-read.txt");
		writeFileSync(file, "content that must not be read");
		const { host } = await createSessionHost({
			session: parent.session,
			agentDir: join(parent.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noPromptTemplates: true,
				noThemes: true,
				noContextFiles: true,
				disabledBuiltinExtensions: ["mcp"],
			},
		});
		hosts.push(host);
		parent.session.setActiveToolsByName([]);
		const child = await host.create({ parentId: parent.session.sessionId, cwd: parent.tempDir, tools: ["read"] });
		parent.setResponses([
			fauxAssistantMessage([fauxToolCall("read", { path: file })], { stopReason: "toolUse" }),
			fauxAssistantMessage("read denied"),
		]);
		await host.send(child.id, "attempt the disabled read");
		await host.wait(child.id);
		const messages = host.session(child.id).messages;
		expect(messages.findLast((message) => message.role === "toolResult")).toMatchObject({ isError: true });
		expect(messages.map(getMessageText).join("\n")).not.toContain("content that must not be read");
	});

	it("retains parent routing while child provider and virtual-model registrations change", async () => {
		const parent = await createHarness();
		harnesses.push(parent);
		const physical = parent.getModel();
		parent.session.modelRuntime.registerVirtualModel({
			provider: "delegation",
			id: "router",
			name: "Delegation router",
			route: () => ({ model: physical, thinkingLevel: "off" }),
		});
		await parent.session.setModel(parent.session.modelRuntime.getModel("delegation", "router")!);
		const { host } = await createSessionHost({
			session: parent.session,
			agentDir: join(parent.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noPromptTemplates: true,
				noThemes: true,
				noContextFiles: true,
				disabledBuiltinExtensions: ["mcp"],
			},
		});
		hosts.push(host);
		const child = await host.create({ parentId: parent.session.sessionId, cwd: parent.tempDir, tools: [] });
		parent.setResponses([fauxAssistantMessage("child routed"), fauxAssistantMessage("parent still routed")]);
		await host.send(child.id, "use the selected model");
		expect(await host.wait(child.id)).toMatchObject({ status: "completed", output: "child routed" });
		const runtime = host.session(child.id).modelRuntime;
		runtime.unregisterVirtualModel("delegation", "router");
		runtime.unregisterProvider(physical.provider);
		expect(runtime.getModel("delegation", "router")).toBeUndefined();
		expect(parent.session.modelRuntime.getModel("delegation", "router")).toBeDefined();
		await parent.session.prompt("continue using the parent model");
		expect(parent.session.getLastAssistantText()).toBe("parent still routed");
	});

	it("marks an unsuccessful child result as a tool error", async () => {
		const { parent, children } = await setup();
		parent.setResponses([
			fauxAssistantMessage([fauxToolCall("subagents", { action: "create" })], { stopReason: "toolUse" }),
			fauxAssistantMessage("child ready"),
		]);
		await parent.session.prompt("create a child");
		const tool = getToolResult(parent, "subagents");
		const child = JSON.parse(getMessageText(tool)) as { id: string };
		children[0].settingsManager.setRetryEnabled(false);
		children[0].setResponses([
			fauxAssistantMessage("partial result", { stopReason: "error", errorMessage: "request failed" }),
		]);
		parent.appendResponses([
			fauxAssistantMessage(
				[fauxToolCall("subagents", { action: "send", sessionId: child.id, message: "task", background: false })],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("failure acknowledged"),
		]);
		await parent.session.prompt("start child work");
		expect(getToolResult(parent, "subagents")).toMatchObject({
			isError: true,
			details: { status: "stalled", output: "partial result", error: "request failed" },
		});
	});

	it("cancels and drains a foreground child when its parent is aborted", async () => {
		const { parent, host, children } = await setup();
		const child = await host.create({ parentId: parent.session.sessionId });
		let started!: () => void;
		const active = new Promise<void>((resolve) => {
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
		parent.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("subagents", {
						action: "send",
						sessionId: child.id,
						message: "work until cancelled",
						background: false,
					}),
				],
				{ stopReason: "toolUse" },
			),
		]);
		const prompt = parent.session.prompt("delegate foreground work");
		await active;
		await parent.session.abort();
		await prompt;
		expect(host.inspect(child.id).execution).toBe("cancelled");
		expect(children[0].session.isIdle).toBe(true);
		expect(children[0].session.pendingMessageCount).toBe(0);
	});

	it("refuses a model request targeting a conversation owned by another parent", async () => {
		const { parent, host } = await setup();
		const other = await createHarness();
		harnesses.push(other);
		host.attach(other.session);
		const child = await host.create({ parentId: other.session.sessionId });
		parent.setResponses([
			fauxAssistantMessage(
				[fauxToolCall("subagents", { action: "send", sessionId: child.id, message: "take over" })],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("refused"),
		]);
		await parent.session.prompt("continue a child");
		expect(getToolResult(parent, "subagents").isError).toBe(true);
		expect(host.inspect(child.id).execution).toBe("idle");
	});
});
