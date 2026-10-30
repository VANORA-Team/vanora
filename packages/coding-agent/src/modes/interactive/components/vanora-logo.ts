import { foregroundAnsi, rgbColor } from "@vanora/tui";
import { APP_TITLE } from "../../../config.ts";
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

/** The product name as shown in the interface. The command, package, and config directory stay `vanora`. */
export const VANORA_CODE_NAME = APP_TITLE;

/**
 * Hand-composed capitals. Each glyph includes its own close double-line detail inside seven columns;
 * these are not displaced copies of a whole-letter contour. No raster assets or image protocols are used.
 */
const WORDMARK_GLYPHS: Readonly<Record<string, readonly string[]>> = {
	V: ["█╗   █╗", "█║   █║", "█║   █║", "█║   █║", "╚█╗ █╔╝", " ╚█▄█╝ ", "  ╚█╝  ", "   ╚╝  "],
	A: [" ████╗ ", "█╔═══█╗", "█║   █║", "█║   █║", "██████║", "█╔═══█║", "█║   █║", "╚╝   ╚╝"],
	N: ["█╗   █╗", "██╗  █║", "█╚█╗ █║", "█║╚█╗█║", "█║ ╚██║", "█║  ╚█║", "█║   █║", "╚╝   ╚╝"],
	O: [" ████╗ ", "█╔═══█╗", "█║   █║", "█║   █║", "█║   █║", "█║   █║", "╚████╔╝", " ╚═══╝ "],
	R: ["█████╗ ", "█╔═══█╗", "█║   █║", "█████╔╝", "█╔═█╔╝ ", "█║ ╚█╗ ", "█║  ╚█╗", "╚╝   ╚╝"],
	C: [" █████╗", "█╔════╝", "█║     ", "█║     ", "█║     ", "█║     ", "╚█████╗", " ╚════╝"],
	D: ["█████╗ ", "█╔═══█╗", "█║   █║", "█║   █║", "█║   █║", "█║   █║", "█████╔╝", "╚════╝ "],
	E: ["██████╗", "█╔════╝", "█║     ", "█████╗ ", "█╔═══╝ ", "█║     ", "██████╗", "╚═════╝"],
};

const GLYPH_HEIGHT = 8;
const LETTER_GAP = " ";
const WORD_GAP = "   ";

function wordmarkCells(text: string): string[] {
	const rows = Array<string>(GLYPH_HEIGHT).fill("");
	for (const word of text.toUpperCase().split(" ")) {
		if (rows[0]!.length > 0) {
			for (let row = 0; row < GLYPH_HEIGHT; row++) rows[row] += WORD_GAP;
		}
		for (const [index, letter] of [...word].entries()) {
			const glyph = WORDMARK_GLYPHS[letter];
			if (!glyph) throw new Error(`No wordmark glyph for "${letter}"`);
			for (let row = 0; row < GLYPH_HEIGHT; row++) {
				rows[row] += `${index > 0 ? LETTER_GAP : ""}${glyph[row]!}`;
			}
		}
	}
	return rows;
}

/** Columns occupied by the hand-composed lettering, including its inline line details. */
export function vanoraCodeWordmarkWidth(text = VANORA_CODE_NAME): number {
	return wordmarkCells(text)[0]!.length;
}

export function vanoraCodeWordmarkHeight(): number {
	return GLYPH_HEIGHT;
}

function renderWordmarkLine(text: string, color: boolean): string[] {
	const cells = wordmarkCells(text);
	if (!color) return cells;
	const width = cells[0]!.length;
	const stops =
		theme.appearance === "light"
			? [
					[166, 27, 201],
					[71, 61, 190],
					[0, 126, 151],
				]
			: [
					[225, 32, 245],
					[77, 77, 255],
					[0, 220, 230],
				];
	const colors = Array.from({ length: width }, (_, x) => {
		const amount = x / (width - 1);
		const from = stops[amount < 0.5 ? 0 : 1]!;
		const to = stops[amount < 0.5 ? 1 : 2]!;
		const blend = amount < 0.5 ? amount * 2 : (amount - 0.5) * 2;
		const rgb = from.map((value, index) => Math.round(value + (to[index]! - value) * blend));
		return foregroundAnsi(rgbColor(rgb[0]!, rgb[1]!, rgb[2]!), theme.getColorMode());
	});
	return cells.map((row) =>
		[...row].map((glyph, x) => (glyph !== " " ? `${colors[x]}${glyph}\x1b[0m` : glyph)).join(""),
	);
}

/** Text fallback for terminals too narrow for the lettering. */
function vanoraCodeTextLine(color = !process.env.NO_COLOR): string {
	if (!color) return VANORA_CODE_NAME;
	const [r, g, b] = vanoraLogoColorAt(0.5);
	return `${foregroundAnsi(rgbColor(r, g, b), theme.getColorMode())}${VANORA_CODE_NAME}\x1b[0m`;
}

export interface VanoraCodeWordmarkOptions {
	/** Terminal width available to the lettering. */
	readonly width: number;
	/** Rows available to the lettering after reserving space for the input and version. */
	readonly rows: number;
	readonly color?: boolean;
}

/**
 * The uppercase `VANORA CODE` lettering in the layout that fits: one line, two lines, or plain text.
 * Line breaks never split a word, and a short terminal falls back to text so the input keeps its rows.
 */
export function vanoraCodeWordmarkLines(options: VanoraCodeWordmarkOptions): string[] {
	const color = options.color ?? !process.env.NO_COLOR;
	const oneLine = vanoraCodeWordmarkWidth();
	const wordWidth = Math.max(vanoraCodeWordmarkWidth("Vanora"), vanoraCodeWordmarkWidth("Code"));
	const oneLineRows = vanoraCodeWordmarkHeight();
	const twoLineRows = vanoraCodeWordmarkHeight() * 2 + 1;

	if (options.width >= oneLine && options.rows >= oneLineRows) {
		return renderWordmarkLine(VANORA_CODE_NAME, color);
	}
	if (options.width >= wordWidth && options.rows >= twoLineRows) {
		return [...renderWordmarkLine("Vanora", color), "", ...renderWordmarkLine("Code", color)];
	}
	return [vanoraCodeTextLine(color)];
}
