import { describe, expect, test } from "vitest";
import type { AskQuestion, ExtensionToolContext, ExtensionUIContext } from "../src/core/extensions/types.ts";
import { createAskToolDefinition } from "../src/core/tools/ask.ts";

function createContext(overrides: Partial<ExtensionToolContext> = {}): ExtensionToolContext {
	return {
		mode: "tui",
		hasUI: true,
		...overrides,
	} as unknown as ExtensionToolContext;
}

function uiWithAsk(handler: (questions: AskQuestion[]) => string[][] | undefined): ExtensionUIContext {
	return { ask: async (questions: AskQuestion[]) => handler(questions) } as unknown as ExtensionUIContext;
}

const questions: AskQuestion[] = [
	{
		question: "Which database should we use?",
		header: "Database",
		options: [
			{ label: "SQLite", description: "Local file, no server" },
			{ label: "Postgres", description: "Shared server" },
		],
	},
];

function execute(
	ctx: ExtensionToolContext,
	params: { questions: AskQuestion[] } = { questions },
	signal?: AbortSignal,
) {
	return createAskToolDefinition().execute("call-1", params, signal, undefined, ctx);
}

describe("ask tool", () => {
	test("declares questions with options and no free-text choice", () => {
		const definition = createAskToolDefinition();
		expect(definition.name).toBe("ask");
		const schema = definition.parameters as unknown as {
			properties: {
				questions: { type: string; minItems: number; items: { properties: { options: { minItems: number } } } };
			};
		};
		expect(schema.properties.questions.type).toBe("array");
		expect(schema.properties.questions.minItems).toBe(1);
		expect(schema.properties.questions.items.properties.options.minItems).toBe(1);
		expect(definition.description).toContain("Do not add an option for free-form text");
	});

	test("returns the selected labels for every question", async () => {
		const asked: AskQuestion[][] = [];
		const ctx = createContext({
			ui: uiWithAsk((received) => {
				asked.push(received);
				return [["Postgres"]];
			}),
		});

		const result = await execute(ctx);

		expect(asked).toHaveLength(1);
		expect(result.details?.cancelled).toBe(false);
		expect(result.details?.answers).toEqual([
			{ header: "Database", question: "Which database should we use?", labels: ["Postgres"] },
		]);
		expect(result.content[0]).toMatchObject({
			type: "text",
			text: expect.stringContaining('"Which database should we use?"="Postgres"'),
		});
	});

	test("returns custom answer text alongside selected labels", async () => {
		const ctx = createContext({ ui: uiWithAsk(() => [["SQLite", "也需要 MySQL"]]) });
		const result = await execute(ctx);
		expect(result.details?.answers[0].labels).toEqual(["SQLite", "也需要 MySQL"]);
		expect(result.content[0]).toMatchObject({ text: expect.stringContaining("SQLite, 也需要 MySQL") });
		expect(result.details?.cancelled).toBe(false);
	});

	test("keeps multiple selections in option order", async () => {
		const ctx = createContext({
			ui: uiWithAsk(() => [["Read", "Write"]]),
		});
		const result = await execute(ctx, {
			questions: [
				{
					question: "Which permissions?",
					options: [{ label: "Read" }, { label: "Write" }],
					multiple: true,
				},
			],
		});
		expect(result.details?.answers[0]).toMatchObject({ header: "Q1", labels: ["Read", "Write"] });
	});

	test("defaults missing headers and normalizes multiple", async () => {
		const asked: AskQuestion[][] = [];
		const ctx = createContext({
			ui: uiWithAsk((received) => {
				asked.push(received);
				return [["Development"], ["SQLite"]];
			}),
		});

		await execute(ctx, {
			questions: [
				{ question: "Which database?", options: [{ label: "SQLite" }, { label: "Postgres" }] },
				{ question: "Which environment?", options: [{ label: "Development" }, { label: "Production" }] },
			],
		});

		expect(asked[0].map((question) => question.header)).toEqual(["Q1", "Q2"]);
		expect(asked[0].map((question) => question.multiple)).toEqual([false, false]);
	});

	test("reports dismissal without an error", async () => {
		const ctx = createContext({ ui: uiWithAsk(() => undefined) });
		const result = await execute(ctx);
		expect(result.details?.cancelled).toBe(true);
		expect(result.details?.answers).toEqual([]);
		expect(result.isError).toBeUndefined();
		expect(result.content[0]).toMatchObject({ text: expect.stringContaining("dismissed") });
	});

	test("rejects invalid questions before asking", async () => {
		let called = false;
		const ctx = createContext({
			ui: uiWithAsk(() => {
				called = true;
				return [];
			}),
		});
		const result = await execute(ctx, { questions: [{ question: "Q?", options: [{ label: " " }] }] });
		expect(called).toBe(false);
		expect(result.isError).toBe(true);
		expect(result.details?.cancelled).toBe(true);
	});

	test("explains that questions are unavailable without UI", async () => {
		let called = false;
		const ctx = createContext({
			hasUI: false,
			mode: "print",
			ui: uiWithAsk(() => {
				called = true;
				return [];
			}),
		});
		const result = await execute(ctx);
		expect(called).toBe(false);
		expect(result.isError).toBe(true);
		expect(result.content[0]).toMatchObject({ text: expect.stringContaining("not available in print mode") });
	});
});
