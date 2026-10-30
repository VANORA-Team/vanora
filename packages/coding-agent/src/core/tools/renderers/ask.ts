/**
 * Presentation for the ask tool.
 *
 * Renderers live apart from the implementation so a process that only displays tool output does not
 * load the execution path or its typebox parameter schema. `ask.ts` spreads these into its
 * definition, so the tool's public shape is unchanged.
 */

import { Text } from "@vanora/tui";
import type { Theme } from "../../../modes/interactive/theme/theme.ts";
import type { ToolDefinition } from "../../extensions/types.ts";
import type { AskDetails } from "../ask.ts";

type AskCallQuestion = { header?: string; question: string };

function formatAskCall(args: { questions?: AskCallQuestion[] } | undefined, theme: Theme): string {
	const questions = Array.isArray(args?.questions) ? args.questions : [];
	const labels = questions
		.map((question) => question.header ?? question.question)
		.filter((label) => label.length > 0)
		.join(", ");
	const count = questions.length;
	let text = theme.fg("toolTitle", theme.bold("ask "));
	text += theme.fg("muted", `${count} question${count === 1 ? "" : "s"}`);
	if (labels) text += theme.fg("dim", ` (${labels})`);
	return text;
}

function formatAskResult(
	result: { content: Array<{ type: string; text?: string }>; details?: AskDetails; isError?: boolean },
	theme: Theme,
): string {
	const text = result.content[0];
	if (result.isError || !result.details) return text?.type === "text" ? (text.text ?? "") : "";
	const details = result.details;
	if (details.cancelled) return theme.fg("warning", "Cancelled");
	return details.answers
		.map((answer) => {
			const value = answer.labels.length > 0 ? answer.labels.join(", ") : "Unanswered";
			return `${theme.fg("success", "✓ ")}${theme.fg("accent", answer.header)}: ${theme.fg("text", value)}`;
		})
		.join("\n");
}

export const askRenderers: Pick<ToolDefinition<any, any>, "renderCall" | "renderResult"> = {
	renderCall(args, theme) {
		return new Text(formatAskCall(args as { questions?: AskCallQuestion[] }, theme), 0, 0);
	},
	renderResult(result, _options, theme) {
		return new Text(
			formatAskResult(
				result as unknown as {
					content: Array<{ type: string; text?: string }>;
					details?: AskDetails;
					isError?: boolean;
				},
				theme,
			),
			0,
			0,
		);
	},
};
