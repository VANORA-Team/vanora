import { describe, expect, test } from "vitest";
import type {
	ExtensionAPI,
	ExtensionCommandContext,
	ExtensionContext,
	ExtensionUIContext,
	RegisteredCommand,
	SessionStartEvent,
} from "../src/core/extensions/types.ts";
import type { SessionEntry } from "../src/core/session-manager.ts";
import { parsePersistedGoalData } from "../src/extensions/goal/goal-state.ts";
import { createGoalExtension } from "../src/extensions/goal/index.ts";

const createTestUi = (notices: string[]): ExtensionUIContext =>
	({
		notify: (message: string) => notices.push(message),
		confirm: async () => true,
		setStatus: () => {},
	}) as unknown as ExtensionUIContext;

describe("goal extension", () => {
	test("persists command state, emits events, and preserves active tools", async () => {
		const entries: SessionEntry[] = [];
		const latestData = (): unknown => {
			const entry = entries.at(-1);
			return entry?.type === "custom" ? entry.data : undefined;
		};
		const tools = new Map<string, unknown>();
		const messages: Array<{ content: string; details: unknown }> = [];
		const activeTools = ["read", "bash"];
		let command: RegisteredCommand | undefined;
		let sessionStart: ((event: SessionStartEvent, ctx: ExtensionContext) => unknown) | undefined;

		const fakePi = {
			registerMessageRenderer: () => {},
			registerTool: (tool: { name: string }) => tools.set(tool.name, tool),
			registerCommand: (name: string, options: Omit<RegisteredCommand, "name" | "sourceInfo">) => {
				command = {
					...options,
					name,
					sourceInfo: { path: "goal-test", source: "goal-test", scope: "temporary", origin: "top-level" },
				};
			},
			on: (event: string, handler: (...args: never[]) => unknown) => {
				if (event === "session_start") {
					sessionStart = handler as unknown as (event: SessionStartEvent, ctx: ExtensionContext) => unknown;
				}
				return () => {};
			},
			getActiveTools: () => [...activeTools],
			setActiveTools: (names: string[]) => {
				activeTools.splice(0, activeTools.length, ...names);
			},
			appendEntry: (customType: string, data?: unknown) => {
				entries.push({
					type: "custom",
					customType,
					data,
					id: String(entries.length),
					parentId: entries.length === 0 ? null : String(entries.length - 1),
					timestamp: new Date().toISOString(),
				} as SessionEntry);
			},
			sendMessage: (message: { content: string; details: unknown }) => {
				messages.push(message);
			},
		} as unknown as ExtensionAPI;

		createGoalExtension()(fakePi);
		const notices: string[] = [];
		const context = {
			ui: createTestUi(notices),
			isIdle: () => false,
			sessionManager: { getBranch: () => entries },
		} as unknown as ExtensionCommandContext;
		expect(command).toBeDefined();
		expect(sessionStart).toBeDefined();

		await sessionStart?.({ type: "session_start", reason: "startup" }, context);
		await command?.handler("set --tokens 2k verify the result", context);
		expect(activeTools).toEqual(["read", "bash", "create_goal", "get_goal", "update_goal"]);
		expect(messages).toHaveLength(1);
		expect(messages[0].content).toContain("verify the result");
		expect(parsePersistedGoalData(latestData())?.goal?.tokenBudget).toBe(2000);

		await command?.handler("pause", context);
		expect(activeTools).toEqual(["read", "bash", "create_goal"]);
		expect(messages.at(-1)?.content).toContain("paused");
		expect(notices).toHaveLength(0);

		await command?.handler("clear", context);
		expect(parsePersistedGoalData(latestData())?.goal).toBeNull();
		expect(messages.at(-1)?.content).toContain("cleared");
	});
});
