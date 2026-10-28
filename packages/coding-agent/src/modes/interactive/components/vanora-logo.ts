import { foregroundAnsi, rgbColor } from "@vanora/tui";
import { theme } from "../theme/theme.ts";

/** Brand colors move from magenta through blue to cyan, independent of the active theme. */
export function vanoraLogoColorAt(amount: number): readonly [number, number, number] {
	const position = Math.max(0, Math.min(1, amount));
	const from = position < 0.5 ? [225, 32, 245] : [77, 77, 255];
	const to = position < 0.5 ? [77, 77, 255] : [0, 220, 230];
	const blended = position < 0.5 ? position * 2 : (position - 0.5) * 2;
	return [
		Math.round(from[0]! + (to[0]! - from[0]!) * blended),
		Math.round(from[1]! + (to[1]! - from[1]!) * blended),
		Math.round(from[2]! + (to[2]! - from[2]!) * blended),
	];
}

/**
 * The header mark: a pointed V in block characters, 5 cells wide and 3 lines tall. One cell is one square pixel, so the
 * mark covers 5 by 3 pixels and ends in a single cell.
 */
export const VANORA_MARK = [
	[true, false, false, false, true],
	[false, true, false, true, false],
	[false, false, true, false, false],
] as const;

export const VANORA_MARK_WIDTH = VANORA_MARK[0].length;
export const VANORA_MARK_HEIGHT = VANORA_MARK.length;

/** Renders the mark, coloring its top row magenta and its bottom row cyan. */
export function vanoraMarkLines(color = !process.env.NO_COLOR): string[] {
	const mode = theme.getColorMode();
	return VANORA_MARK.map((cells, row) => {
		const text = cells
			.map((lit) => (lit ? "█" : " "))
			.join("")
			.trimEnd();
		if (!color) return text;
		const [r, g, b] = vanoraLogoColorAt(row / (VANORA_MARK_HEIGHT - 1));
		return `${foregroundAnsi(rgbColor(r, g, b), mode)}${text}\x1b[0m`;
	});
}

export function vanoraWordmark(): string {
	return "Vanora";
}

/** The part of the wordmark after the header mark, which already draws the leading V. */
export function vanoraWordmarkTail(): string {
	return "anora";
}
