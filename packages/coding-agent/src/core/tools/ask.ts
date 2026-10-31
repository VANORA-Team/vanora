import type { AgentTool } from "@vanora/agent";
import { type Static, Type } from "typebox";
import type { AskQuestion, ExtensionContext, ToolDefinition } from "../extensions/types.ts";
import { askRenderers } from "./renderers/ask.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

const askOptionSchema = Type.Object(
	{
		label: Type.String({ description: "Short display text for the choice (1-5 words)" }),
		description: Type.Optional(Type.String({ description: "Explanation of what the choice means" })),
	},
	{ additionalProperties: false },
);

const askQuestionSchema = Type.Object(
	{
		question: Type.String({ description: "The complete question to ask the user" }),
		header: Type.Optional(
			Type.String({ description: "Very short label for the question tab (at most 30 characters)" }),
		),
		options: Type.Array(askOptionSchema, {
			minItems: 1,
			description: "Choices the user can select. Do not add a free-text option.",
		}),
		multiple: Type.Optional(Type.Boolean({ description: "Allow selecting more than one choice" })),
	},
	{ additionalProperties: false },
);

export const askSchema = Type.Object(
	{
		questions: Type.Array(askQuestionSchema, {
			minItems: 1,
			description: "Questions to ask the user",
		}),
	},
	{ additionalProperties: false },
);

export type AskParameters = Static<typeof askSchema>;

export interface AskAnswer {
	header: string;
	question: string;
	labels: string[];
}

export interface AskDetails {
	questions: AskQuestion[];
	answers: AskAnswer[];
	cancelled: boolean;
}

export const askToolSystemPromptContribution = {
	snippet: "Ask the user a question and return their answer",
	guidelines: [
		"Use ask only when user input changes what you do next.",
		"Give each question concise options with a short label and, when useful, a description.",
		"Put the recommended option first and mark its label with (Recommended).",
		"Set multiple only when more than one choice can apply.",
		"Do not include a free-text option; the UI provides a built-in custom answer input.",
	],
} as const;

function normalizeQuestions(questions: AskQuestion[]): AskQuestion[] {
	return questions.map((question, index) => ({
		...question,
		header: question.header?.trim() || `Q${index + 1}`,
		multiple: question.multiple === true,
	}));
}

function validateQuestions(questions: AskQuestion[]): string | undefined {
	if (questions.length === 0) return "At least one question is required.";
	for (const [index, question] of questions.entries()) {
		if (!question.question.trim()) return `Question ${index + 1} has no text.`;
		if (question.options.length === 0) return `Question ${index + 1} has no options.`;
		for (const [optionIndex, option] of question.options.entries()) {
			if (!option.label.trim()) return `Question ${index + 1}, option ${optionIndex + 1} has no label.`;
		}
	}
	return undefined;
}

function answersFromLabels(questions: AskQuestion[], labels: string[][]): AskAnswer[] {
	return questions.map((question, index) => ({
		header: question.header ?? `Q${index + 1}`,
		question: question.question,
		labels: labels[index] ?? [],
	}));
}

function answerText(questions: AskQuestion[], answers: AskAnswer[]): string {
	const formatted = questions
		.map((question, index) => {
			const labels = answers[index]?.labels ?? [];
			return `"${question.question}"="${labels.length > 0 ? labels.join(", ") : "Unanswered"}"`;
		})
		.join(", ");
	return `User has answered your questions: ${formatted}. You can now continue with the user's answers in mind.`;
}

function cancelledText(): string {
	return "The user dismissed the questions. Do not repeat them unless the user asks.";
}

function unavailableText(mode: string): string {
	return `Question UI is not available in ${mode} mode. Continue with a stated assumption instead of waiting for an answer.`;
}

export function createAskToolDefinition(): ToolDefinition<typeof askSchema, AskDetails> {
	return {
		name: "ask",
		label: "Ask",
		description:
			"Ask the user one or more questions and return their selected answers. Use this instead of free text when a decision, preference, or clarification is needed. Each question lists concrete options; the user selects one, or several when multiple is true, or enters a custom answer through the UI. Do not add an option for free-form text.",
		promptSnippet: askToolSystemPromptContribution.snippet,
		promptGuidelines: [...askToolSystemPromptContribution.guidelines],
		parameters: askSchema,
		executionMode: "sequential",
		async execute(_toolCallId, params, signal, _onUpdate, ctx?: ExtensionContext) {
			const validationError = validateQuestions(params.questions);
			if (validationError) {
				return {
					content: [{ type: "text" as const, text: validationError }],
					details: {
						questions: normalizeQuestions(params.questions),
						answers: [],
						cancelled: true,
					} satisfies AskDetails,
					isError: true,
				};
			}

			const questions = normalizeQuestions(params.questions);
			if (!ctx?.hasUI) {
				return {
					content: [{ type: "text" as const, text: unavailableText(ctx?.mode ?? "non-interactive") }],
					details: { questions, answers: [], cancelled: true } satisfies AskDetails,
					isError: true,
				};
			}

			const labels = await ctx.ui.ask(questions, { signal });
			if (!labels) {
				return {
					content: [{ type: "text" as const, text: cancelledText() }],
					details: { questions, answers: [], cancelled: true } satisfies AskDetails,
				};
			}

			const answers = answersFromLabels(questions, labels);
			return {
				content: [{ type: "text" as const, text: answerText(questions, answers) }],
				details: { questions, answers, cancelled: false } satisfies AskDetails,
			};
		},
		...askRenderers,
	};
}

export function createAskTool(): AgentTool<typeof askSchema, AskDetails> {
	return wrapToolDefinition(createAskToolDefinition());
}
