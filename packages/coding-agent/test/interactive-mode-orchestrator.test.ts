import { describe, expect, it, vi } from "vitest";
import { t } from "../src/core/i18n/index.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";

type OrchestratorHandlerContext = {
	printRolesText: (message: string) => void;
	settingsManager: {
		getEnableOrchestration: () => boolean;
		setEnableOrchestration: (enabled: boolean) => void;
	};
};

type InteractiveModePrivate = {
	handleOrchestratorCommand(this: OrchestratorHandlerContext, args: string): void;
};

const interactiveModePrototype = InteractiveMode.prototype as unknown as InteractiveModePrivate;

const LIVE_STATE_MEMBERS = new Set(["session", "orchestrator", "runtimeHost"]);

function createContext(initialEnabled: boolean): {
	context: OrchestratorHandlerContext;
	printed: string[];
	setEnableOrchestration: ReturnType<typeof vi.fn>;
	isEnabled: () => boolean;
} {
	const printed: string[] = [];
	const setEnableOrchestration = vi.fn();
	let enabled = initialEnabled;
	const settingsManager: OrchestratorHandlerContext["settingsManager"] = {
		getEnableOrchestration: () => enabled,
		setEnableOrchestration: (value) => {
			enabled = value;
			setEnableOrchestration(value);
		},
	};
	const base = {
		settingsManager,
		printRolesText: (message: string) => printed.push(message),
	};
	const context = new Proxy(base, {
		get(target, property, receiver) {
			if (property === "settingsManager" || property === "printRolesText") {
				return Reflect.get(target, property, receiver);
			}
			if (typeof property === "string" && LIVE_STATE_MEMBERS.has(property)) {
				throw new Error(`handler touched live state: ${property}`);
			}
			throw new Error(`handler touched unexpected context member: ${String(property)}`);
		},
	});
	return {
		context,
		printed,
		setEnableOrchestration,
		isEnabled: () => enabled,
	};
}

function expectedSuccess(enabled: boolean): string {
	const state = enabled ? t("orchestrator.toggle.enabled") : t("orchestrator.toggle.disabled");
	return `${state}\n${t("orchestrator.toggle.futureOnly")}`;
}

describe("InteractiveMode /orchestrator handler", () => {
	it("toggles from false to true without an argument", () => {
		const fake = createContext(false);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, "");

		expect(fake.setEnableOrchestration).toHaveBeenCalledTimes(1);
		expect(fake.setEnableOrchestration).toHaveBeenCalledWith(true);
		expect(fake.isEnabled()).toBe(true);
		expect(fake.printed).toEqual([expectedSuccess(true)]);
	});

	it("toggles from true to false without an argument", () => {
		const fake = createContext(true);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, "");

		expect(fake.setEnableOrchestration).toHaveBeenCalledTimes(1);
		expect(fake.setEnableOrchestration).toHaveBeenCalledWith(false);
		expect(fake.isEnabled()).toBe(false);
		expect(fake.printed).toEqual([expectedSuccess(false)]);
	});

	it("enables explicitly with on", () => {
		const fake = createContext(false);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, "on");

		expect(fake.setEnableOrchestration).toHaveBeenCalledTimes(1);
		expect(fake.setEnableOrchestration).toHaveBeenCalledWith(true);
		expect(fake.printed).toEqual([expectedSuccess(true)]);
	});

	it("disables explicitly with off", () => {
		const fake = createContext(true);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, "off");

		expect(fake.setEnableOrchestration).toHaveBeenCalledTimes(1);
		expect(fake.setEnableOrchestration).toHaveBeenCalledWith(false);
		expect(fake.printed).toEqual([expectedSuccess(false)]);
	});

	it.each(["status", "bogus"])("prints usage and writes nothing for %s", (args) => {
		const fake = createContext(true);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, args);

		expect(fake.setEnableOrchestration).toHaveBeenCalledTimes(0);
		expect(fake.isEnabled()).toBe(true);
		expect(fake.printed).toEqual([t("orchestrator.toggle.usage", { command: "/orchestrator" })]);
	});

	it("includes the future-only note in success output", () => {
		const fake = createContext(false);

		interactiveModePrototype.handleOrchestratorCommand.call(fake.context, "on");

		expect(fake.printed[0]).toContain(t("orchestrator.toggle.futureOnly"));
	});
});
