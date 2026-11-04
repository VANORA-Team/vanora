import type { ThinkingLevel } from "vanora/agent";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentRole, RoleConfig } from "../src/core/settings-schema.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

type RoleHandlerContext = {
	printRolesText: (message: string) => void;
	showError: (message: string) => void;
	showWarning: (message: string) => void;
	editRoleModel: (role: AgentRole) => void;
	settingsManager: {
		getRoleConfig: (role: AgentRole) => RoleConfig | undefined;
		setRoleConfig: (role: AgentRole, patch: { model?: string; thinkingLevel?: ThinkingLevel }) => void;
		clearRoleField: (role: AgentRole, field: "model" | "thinkingLevel") => void;
		clearRoleConfig: (role: AgentRole) => void;
	};
	session: {
		modelRuntime: {
			getAvailableSnapshot: () => Array<{ provider: string; id: string; name: string }>;
			hasConfiguredAuth: (provider: string) => boolean;
		};
	};
};

type InteractiveModePrivate = {
	handleRolesCommand(this: RoleHandlerContext, args: string): Promise<boolean>;
};

const interactiveModePrototype = InteractiveMode.prototype as unknown as InteractiveModePrivate;

const MODELS = [
	{ provider: "anthropic", id: "claude-sonnet", name: "Claude Sonnet" },
	{ provider: "openai", id: "gpt-5", name: "GPT-5" },
];

function createContext(): RoleHandlerContext & {
	roles: Map<AgentRole, RoleConfig>;
	printed: string[];
	errors: string[];
	warnings: string[];
	editRoleModel: ReturnType<typeof vi.fn>;
} {
	const roles = new Map<AgentRole, RoleConfig>();
	const printed: string[] = [];
	const errors: string[] = [];
	const warnings: string[] = [];
	const editRoleModel = vi.fn();
	return {
		roles,
		printed,
		errors,
		warnings,
		editRoleModel,
		printRolesText: (message) => printed.push(message),
		showError: (message) => errors.push(message),
		showWarning: (message) => warnings.push(message),
		settingsManager: {
			getRoleConfig: (role) => roles.get(role),
			setRoleConfig: (role, patch) => {
				roles.set(role, { ...(roles.get(role) ?? {}), ...patch });
			},
			clearRoleField: (role, field) => {
				const current = roles.get(role);
				if (!current) return;
				const next = { ...current };
				delete next[field];
				if (next.model === undefined && next.thinkingLevel === undefined) roles.delete(role);
				else roles.set(role, next);
			},
			clearRoleConfig: (role) => {
				roles.delete(role);
			},
		},
		session: {
			modelRuntime: {
				getAvailableSnapshot: () => MODELS,
				hasConfiguredAuth: (provider) => provider === "anthropic",
			},
		},
	};
}

describe("InteractiveMode /roles handler", () => {
	beforeEach(() => {
		initTheme("dark");
	});

	it("lists every role with its effective model and thinking level", async () => {
		const context = createContext();
		context.roles.set("worker", { model: "anthropic/claude-sonnet", thinkingLevel: "high" });

		await interactiveModePrototype.handleRolesCommand.call(context, "");

		expect(context.printed).toHaveLength(1);
		const lines = context.printed[0].split("\n");
		expect(lines.slice(0, 4)).toEqual([
			"scout: model=inherit, thinkingLevel=inherit",
			"planner: model=inherit, thinkingLevel=inherit",
			"worker: model=anthropic/claude-sonnet, thinkingLevel=high",
			"reviewer: model=inherit, thinkingLevel=inherit",
		]);
		expect(lines[4]).toContain("Usage: /roles");
	});

	it("prints parse errors without writing settings", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "intern model x");

		expect(context.errors).toEqual(["Unknown role: intern"]);
		expect(context.roles.size).toBe(0);
	});

	it("resets only the named role", async () => {
		const context = createContext();
		context.roles.set("scout", { model: "anthropic/claude-sonnet" });
		context.roles.set("worker", { thinkingLevel: "high" });

		await interactiveModePrototype.handleRolesCommand.call(context, "scout reset");

		expect(context.roles.has("scout")).toBe(false);
		expect(context.roles.get("worker")).toEqual({ thinkingLevel: "high" });
	});

	it("sets and clears an explicit thinking level", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "worker thinking high");
		expect(context.roles.get("worker")).toEqual({ thinkingLevel: "high" });

		await interactiveModePrototype.handleRolesCommand.call(context, "worker thinking inherit");
		expect(context.roles.has("worker")).toBe(false);
	});

	it("resolves an explicit model and persists the provider-qualified id", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "planner model gpt-5");

		expect(context.roles.get("planner")).toEqual({ model: "openai/gpt-5" });
		expect(context.warnings).toEqual(['No credentials configured for provider "openai".']);
	});

	it("reports an unknown model without writing anything", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "planner model nope");

		expect(context.errors).toEqual(["Unknown model: nope. Use /roles to pick from the list."]);
		expect(context.roles.size).toBe(0);
	});

	it("opens the interactive editor when only a role is given", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "reviewer");

		expect(context.editRoleModel).toHaveBeenCalledWith("reviewer");
		expect(context.roles.size).toBe(0);
	});
});
