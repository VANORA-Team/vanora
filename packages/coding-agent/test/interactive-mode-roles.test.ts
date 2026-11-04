import type { ThinkingLevel } from "vanora/agent";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../src/core/agent-roles.ts";
import type { RoleConfig } from "../src/core/settings-schema.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

type FlowScreen = {
	handleInput(data: string): void;
	render(width: number): string[];
};

type RoleHandlerContext = {
	printRolesText: (message: string) => void;
	showError: (message: string) => void;
	showWarning: (message: string) => void;
	editRoleModel: (role: AgentRole) => void;
	showRolesFlow: () => void;
	showRolesFlowModel: (role: AgentRole) => void;
	showRolesFlowThinking: (role: AgentRole) => void;
	showSelector: (
		create: (done: () => void) => { component: FlowScreen; focus: FlowScreen; dispose?: () => void },
	) => void;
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
		getAvailableThinkingLevels: () => ThinkingLevel[];
		setModel: (model: unknown) => Promise<void>;
		setThinkingLevel: (level: ThinkingLevel) => void;
	};
};

type InteractiveModePrivate = {
	handleRolesCommand(this: RoleHandlerContext, args: string): Promise<boolean>;
	showRolesFlow(this: RoleHandlerContext): void;
	showRolesFlowModel(this: RoleHandlerContext, role: AgentRole): void;
	showRolesFlowThinking(this: RoleHandlerContext, role: AgentRole): void;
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
	screens: FlowScreen[];
	editRoleModel: ReturnType<typeof vi.fn>;
	showRolesFlow: ReturnType<typeof vi.fn>;
} {
	const roles = new Map<AgentRole, RoleConfig>();
	const printed: string[] = [];
	const errors: string[] = [];
	const warnings: string[] = [];
	const screens: FlowScreen[] = [];
	const editRoleModel = vi.fn();
	const showRolesFlow = vi.fn();
	return {
		roles,
		printed,
		errors,
		warnings,
		screens,
		editRoleModel,
		showRolesFlow,
		showRolesFlowModel: () => {},
		showRolesFlowThinking: () => {},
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
		showSelector: (create) => {
			const created = create(() => {});
			screens.push(created.component);
		},
		session: {
			modelRuntime: {
				getAvailableSnapshot: () => MODELS,
				hasConfiguredAuth: (provider) => provider === "anthropic",
			},
			getAvailableThinkingLevels: () => ["off", "low", "medium", "high"],
			setModel: vi.fn(async () => {}),
			setThinkingLevel: vi.fn(),
		},
	};
}

describe("InteractiveMode /roles handler", () => {
	beforeEach(() => {
		initTheme("dark");
	});

	it("opens the interactive role picker when no argument is given", async () => {
		const context = createContext();

		await interactiveModePrototype.handleRolesCommand.call(context, "");

		expect(context.showRolesFlow).toHaveBeenCalledTimes(1);
		expect(context.printed).toEqual([]);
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

describe("InteractiveMode /roles no-argument flow", () => {
	beforeEach(() => {
		initTheme("dark");
	});

	const pressDown = "\x1b[B";
	const pressEnter = "\r";
	const pressEsc = "\x1b";

	function screenText(screen: FlowScreen): string {
		return screen.render(100).join("\n");
	}

	async function openFlow(context: ReturnType<typeof createContext>): Promise<FlowScreen> {
		// Exercise the real flow implementation instead of the handler-level spy.
		context.showRolesFlow = vi.fn(() => interactiveModePrototype.showRolesFlow.call(context));
		context.showRolesFlowModel = (role) => interactiveModePrototype.showRolesFlowModel.call(context, role);
		context.showRolesFlowThinking = (role) => interactiveModePrototype.showRolesFlowThinking.call(context, role);
		await interactiveModePrototype.handleRolesCommand.call(context, "");
		expect(context.screens).toHaveLength(1);
		const rolePicker = context.screens[0];
		expect(screenText(rolePicker)).toContain("Configure role");
		return rolePicker;
	}

	it("selecting a role advances to the model screen", async () => {
		const context = createContext();
		const rolePicker = await openFlow(context);

		rolePicker.handleInput(pressEnter);

		expect(context.screens).toHaveLength(2);
		expect(screenText(context.screens[1])).toContain("Select model for role");
		expect(context.screens[1]).not.toBe(rolePicker);
	});

	it("persists the chosen model and thinking level for the selected role", async () => {
		const context = createContext();
		const setRoleConfig = vi.spyOn(context.settingsManager, "setRoleConfig");
		const rolePicker = await openFlow(context);

		// Role picker defaults to the first role, scout.
		rolePicker.handleInput(pressEnter);
		const modelScreen = context.screens[1];
		expect(screenText(modelScreen)).toContain("Select model for role");

		// Skip the inherit row to pick openai/gpt-5 (inherit, anthropic, openai).
		modelScreen.handleInput(pressDown);
		modelScreen.handleInput(pressDown);
		modelScreen.handleInput(pressEnter);

		expect(setRoleConfig).toHaveBeenCalledWith("scout", { model: "openai/gpt-5" });
		expect(context.roles.get("scout")).toEqual({ model: "openai/gpt-5" });

		const thinkingScreen = context.screens[2];
		expect(screenText(thinkingScreen)).toContain("Select thinking level for role");

		// Skip the inherit row to pick low (inherit, off, low).
		thinkingScreen.handleInput(pressDown);
		thinkingScreen.handleInput(pressDown);
		thinkingScreen.handleInput(pressEnter);

		expect(setRoleConfig).toHaveBeenCalledWith("scout", { model: "openai/gpt-5", thinkingLevel: "low" });
		expect(context.roles.get("scout")).toEqual({ model: "openai/gpt-5", thinkingLevel: "low" });
		expect(context.session.setModel).not.toHaveBeenCalled();
		expect(context.session.setThinkingLevel).not.toHaveBeenCalled();
	});

	it("clears the model field when inherit is chosen on the model screen", async () => {
		const context = createContext();
		context.roles.set("scout", { model: "anthropic/claude-sonnet", thinkingLevel: "high" });
		const clearRoleField = vi.spyOn(context.settingsManager, "clearRoleField");
		const rolePicker = await openFlow(context);

		rolePicker.handleInput(pressEnter);
		const modelScreen = context.screens[1];
		expect(screenText(modelScreen)).toContain("Select model for role");

		// The configured model is preselected; move up once to reach the inherit row.
		modelScreen.handleInput("\x1b[A");
		modelScreen.handleInput(pressEnter);

		expect(clearRoleField).toHaveBeenCalledWith("scout", "model");
		expect(context.roles.get("scout")).toEqual({ thinkingLevel: "high" });
		expect(context.screens).toHaveLength(3);
		expect(screenText(context.screens[2])).toContain("Select thinking level for role");
	});

	it("clears the thinking field when inherit is chosen on the thinking screen", async () => {
		const context = createContext();
		context.roles.set("scout", { model: "anthropic/claude-sonnet", thinkingLevel: "high" });
		const clearRoleField = vi.spyOn(context.settingsManager, "clearRoleField");
		const rolePicker = await openFlow(context);

		rolePicker.handleInput(pressEnter);
		const modelScreen = context.screens[1];
		// Move up from the configured model to the inherit row so only thinking remains.
		modelScreen.handleInput("\x1b[A");
		modelScreen.handleInput(pressEnter);

		expect(clearRoleField).toHaveBeenCalledWith("scout", "model");
		const thinkingScreen = context.screens[2];
		expect(screenText(thinkingScreen)).toContain("Select thinking level for role");

		// The configured level is preselected at the end of the list; move up to the inherit row.
		for (let index = 0; index < 4; index += 1) thinkingScreen.handleInput("\x1b[A");
		thinkingScreen.handleInput(pressEnter);

		expect(clearRoleField).toHaveBeenCalledWith("scout", "thinkingLevel");
		expect(context.roles.has("scout")).toBe(false);
		expect(context.session.setModel).not.toHaveBeenCalled();
		expect(context.session.setThinkingLevel).not.toHaveBeenCalled();
	});

	it("returns to the role picker when Esc is pressed on the model screen", async () => {
		const context = createContext();
		const rolePicker = await openFlow(context);

		rolePicker.handleInput(pressEnter);
		const modelScreen = context.screens[1];
		expect(screenText(modelScreen)).toContain("Select model for role");

		modelScreen.handleInput(pressEsc);

		expect(context.screens).toHaveLength(3);
		const reopenedPicker = context.screens[2];
		expect(reopenedPicker).not.toBe(rolePicker);
		expect(screenText(reopenedPicker)).toContain("Configure role");
		expect(context.roles.size).toBe(0);
	});
});
