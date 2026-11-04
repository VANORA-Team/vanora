import type { Model } from "vanora/ai";
import { afterEach, describe, expect, it, vi } from "vitest";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { createHarness, type Harness } from "./suite/harness.ts";

type ModelContext = {
	session: Harness["session"];
	footer: { invalidate: () => void };
	updateEditorBorderColor: () => void;
	showStatus: (message: string) => void;
	showError: (message: string) => void;
	showWarning: (message: string) => void;
	maybeWarnAboutAnthropicSubscriptionAuth: (model?: Model<string>) => Promise<void>;
	findExactModelMatch: (searchTerm: string) => Promise<Model<string> | undefined>;
};

const cycleModel = Reflect.get(InteractiveMode.prototype, "cycleModel") as (
	this: ModelContext,
	direction: "forward" | "backward",
) => Promise<void>;

const handleModelCommand = Reflect.get(InteractiveMode.prototype, "handleModelCommand") as (
	this: ModelContext,
	searchTerm?: string,
) => Promise<void>;

describe("interactive model selection persistence", () => {
	let harness: Harness | undefined;

	afterEach(() => {
		harness?.cleanup();
		harness = undefined;
	});

	function createContext(): ModelContext {
		if (!harness) throw new Error("Harness has not been created");
		const context = {
			session: harness.session,
			footer: { invalidate: vi.fn() },
			updateEditorBorderColor: vi.fn(),
			showStatus: vi.fn(),
			showError: vi.fn(),
			showWarning: vi.fn(),
			maybeWarnAboutAnthropicSubscriptionAuth: vi.fn(async () => {}),
			findExactModelMatch: (searchTerm: string) => {
				const model = harness?.models.find((candidate) => candidate.id === searchTerm);
				return Promise.resolve(model);
			},
		};
		return context;
	}

	it("persists a model selected with the cycle shortcut", async () => {
		harness = await createHarness({
			models: [
				{ id: "faux-1", name: "One", reasoning: true },
				{ id: "faux-2", name: "Two", reasoning: true },
			],
		});

		await cycleModel.call(createContext(), "forward");

		expect(harness.settingsManager.getDefaultProvider()).toBe(harness.models[1].provider);
		expect(harness.settingsManager.getDefaultModel()).toBe("faux-2");
	});

	it("persists a model selected by the exact /model command", async () => {
		harness = await createHarness({
			models: [
				{ id: "faux-1", name: "One", reasoning: true },
				{ id: "faux-2", name: "Two", reasoning: true },
			],
		});
		const context = createContext();

		await handleModelCommand.call(context, "faux-2");

		expect(harness.settingsManager.getDefaultProvider()).toBe(harness.models[1].provider);
		expect(harness.settingsManager.getDefaultModel()).toBe("faux-2");
		expect(context.showStatus).toHaveBeenCalledWith(`Default model: ${harness.models[1].provider}/faux-2`);
	});
});
