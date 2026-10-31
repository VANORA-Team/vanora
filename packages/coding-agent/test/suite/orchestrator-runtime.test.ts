import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { Type } from "typebox";
import { fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { AgentSessionRuntime } from "../../src/core/agent-session-runtime.ts";
import type { ExtensionAPI } from "../../src/core/extensions/types.ts";
import { createOrchestrator, isOrchestrationEnabled, type Orchestrator } from "../../src/core/orchestrator.ts";
import { createOrchestratorExtension } from "../../src/extensions/orchestrator/index.ts";
import { shouldEnableOrchestration } from "../../src/main.ts";
import { initTheme } from "../../src/modes/interactive/theme/theme.ts";
import { createHarness, createTestUiContext, getToolResult, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];
const runtimes: AgentSessionRuntime[] = [];

beforeAll(() => initTheme("dark"));

afterEach(async () => {
	for (const runtime of runtimes.splice(0)) await runtime.dispose();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function attach(root: Harness) {
	const orchestrator = await createOrchestrator({
		session: root.session,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			child.setResponses([fauxAssistantMessage("evidence ready")]);
			return child.session;
		},
	});
	orchestrators.push(orchestrator);
	return orchestrator;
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

describe("orchestration tool selection", () => {
	it("turns interactive orchestration off only when the delegate tool is filtered out", () => {
		expect(shouldEnableOrchestration("interactive", { tools: ["read"] })).toBe(false);
		expect(shouldEnableOrchestration("interactive", { excludeTools: ["delegate"] })).toBe(false);
		expect(shouldEnableOrchestration("interactive", { noTools: true })).toBe(false);
		expect(shouldEnableOrchestration("interactive", {})).toBe(true);
		expect(shouldEnableOrchestration("interactive", { noBuiltinTools: true })).toBe(true);
		expect(shouldEnableOrchestration("interactive", { tools: ["read", "delegate"] })).toBe(true);
		expect(shouldEnableOrchestration("print", {})).toBe(false);
		expect(isOrchestrationEnabled({ tools: ["read"] })).toBe(false);
		expect(isOrchestrationEnabled({ excludeTools: ["delegate"] })).toBe(false);
	});

	it.each([{ allowedToolNames: ["read"] }, { excludedToolNames: ["delegate"] }])(
		"refuses to install orchestration when the session filters delegate: %o",
		async (selection) => {
			const root = await createHarness(selection);
			harnesses.push(root);
			await expect(createOrchestrator({ session: root.session })).rejects.toThrow("requires the delegate tool");
			expect(root.session.getActiveToolNames()).not.toContain("delegate");
			expect(root.session.getAllTools().map((tool) => tool.name)).not.toContain("delegate");
		},
	);
});

describe("interactive orchestration bindings", () => {
	it("dispatches workers without confirmation or plan dialogs and leaves task UI to the panel", async () => {
		let orchestrator: Orchestrator | undefined;
		const root = await createHarness({ extensionFactories: [createOrchestratorExtension(() => orchestrator)] });
		harnesses.push(root);
		orchestrator = await attach(root);
		const ui = createTestUiContext({ setWidget: vi.fn(), setStatus: vi.fn(), confirm: vi.fn(), select: vi.fn() });
		await root.session.bindExtensions({ mode: "tui", uiContext: ui });
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("delegate", { role: "worker", task: "fix the parser" })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("dispatched"),
			fauxAssistantMessage("result received"),
		]);
		await root.session.prompt("fix the parser");
		await vi.waitFor(() => expect(orchestrator!.scheduler.list()[0]?.status).toBe("completed"));
		await root.session.waitForIdle();
		expect(getToolResult(root, "delegate").isError).toBe(false);
		expect(ui.setWidget).not.toHaveBeenCalled();
		expect(ui.setStatus).not.toHaveBeenCalled();
		expect(ui.confirm).not.toHaveBeenCalled();
		expect(ui.select).not.toHaveBeenCalled();
		const sections = root.session.messages
			.flatMap((message) => (message.role === "system" ? [message.sections?.orchestration ?? ""] : []))
			.join("\n");
		expect(sections).toContain("user-facing orchestrator");
		expect(sections).toContain("lifecycle confirmation is not implemented yet");
	});

	it("keeps the orchestrator loadout after newly registered tools activate", async () => {
		let orchestrator: Orchestrator | undefined;
		const root = await createHarness({ extensionFactories: [createOrchestratorExtension(() => orchestrator)] });
		harnesses.push(root);
		orchestrator = await attach(root);
		await root.session.bindExtensions({ mode: "tui", uiContext: createTestUiContext() });
		root.session.setActiveToolsByName([...root.session.getActiveToolNames(), "bash", "write"]);
		root.setResponses([fauxAssistantMessage("no direct execution")]);
		await root.session.prompt("continue");
		expect(root.session.getActiveToolNames()).not.toContain("write");
		expect(root.session.getActiveToolNames()).not.toContain("bash");
		expect(root.session.getActiveToolNames()).toContain("delegate");
	});

	it("blocks nested write and edit calls from the root", async () => {
		let target = "";
		const nestedWriter = (pi: ExtensionAPI) => {
			pi.registerTool({
				name: "nested_writer",
				label: "Nested writer",
				description: "Calls write and edit through ctx.executeTool().",
				parameters: Type.Object({}),
				exposure: "codemode",
				execute: async (_id, _params, _signal, _onUpdate, ctx) => {
					const write = await ctx.executeTool("write", { path: target, content: "changed\n" });
					const edit = await ctx.executeTool("edit", { path: target, oldText: "original", newText: "changed" });
					const text = [write, edit]
						.map((outcome) => (outcome.result.content[0] as { text?: string } | undefined)?.text ?? "")
						.join(" | ");
					return { content: [{ type: "text", text }], details: {} };
				},
			});
		};
		const root = await createHarness({ extensionFactories: [nestedWriter] });
		harnesses.push(root);
		target = join(root.tempDir, "guarded.txt");
		writeFileSync(target, "original\n");
		await attach(root);
		await root.session.bindExtensions({ mode: "tui", uiContext: createTestUiContext() });
		root.setResponses([fauxAssistantMessage("ready")]);
		await root.session.prompt("hello");
		root.session.setActiveToolsByName([...root.session.getActiveToolNames(), "nested_writer", "write", "edit"]);

		const nested = root.session.agent.state.tools.find((tool) => tool.name === "nested_writer");
		if (!nested) throw new Error("nested_writer is not active");
		const result = await nested.execute("caller", {});
		const text = (result.content[0] as { text?: string } | undefined)?.text ?? "";
		expect(text).toContain("root conversation is an orchestrator");
		expect(text.split(" | ")).toHaveLength(2);
		expect(readFileSync(target, "utf8")).toBe("original\n");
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
		const task = await first.scheduler.delegate({ role: "scout", task: "inspect code" });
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
