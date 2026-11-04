/**
 * Pane-agnostic text selection math.
 *
 * Points live in content coordinates: `row` indexes the content lines of the pane the gesture started
 * in, `col` is a terminal cell column. Everything that depends on layout, scrolling, or the terminal
 * stays in the renderer, which passes plain numbers and line arrays in here.
 */

import { FAKE_CURSOR_END } from "./tui.ts";
import {
	extractAnsiCode,
	getGraphemeCellRange,
	getWordSegmenter,
	sliceByColumn,
	stripTerminalSequences,
	visibleWidth,
} from "./utils.ts";

export type TextSelectionGranularity = "character" | "word" | "line";

/** A position in content coordinates. */
export interface TextSelectionPoint {
	/** Zero-based content line index. */
	row: number;
	/** Zero-based terminal cell column. */
	col: number;
	/** Whether this point lies between terminal cells rather than on a cell. */
	boundary?: boolean;
}

/** A selection range ordered from `start` to `end`. */
export interface TextSelectionRange<TPoint extends TextSelectionPoint = TextSelectionPoint> {
	start: TPoint;
	end: TPoint;
}

/** Anchor and focus selection state. `anchor` is where the gesture started, `focus` where it is now. */
export interface TextSelectionState<TPoint extends TextSelectionPoint = TextSelectionPoint> {
	anchor?: TPoint;
	focus?: TPoint;
	granularity: TextSelectionGranularity;
	/** Range a multi-click expanded the anchor to, so a following drag keeps the word or line shape. */
	initialRange?: TextSelectionRange<TPoint>;
}

/** Anchor and focus after a drag moved the pointer. */
export interface TextSelectionUpdate<TPoint extends TextSelectionPoint> {
	anchor: TPoint | undefined;
	focus: TPoint;
}

/** Cells to highlight on one rendered line. */
export interface TextSelectionHighlight {
	/** Zero-based rendered line index. */
	row: number;
	/** First highlighted cell column. */
	startCol: number;
	/** Cell column after the last highlighted cell. */
	endCol: number;
}

/** Clamps for the rendered rows and columns a highlight may touch. */
export interface TextSelectionHighlightOptions {
	minRow?: number;
	maxRow?: number;
	minColumn?: number;
	maxColumn?: number;
	/** Per-line lower column bound for painted decorations that are not selectable. */
	minColumnAt?: (line: string, row: number) => number | undefined;
	/** Per-line upper column bound for painted decorations that are not selectable. */
	maxColumnAt?: (line: string, row: number) => number | undefined;
}

/** Screen geometry needed to turn a pointer cell into a content point. */
export interface ContentSelectionPointOptions {
	/** Pointer cell in screen coordinates. */
	x: number;
	y: number;
	/** Content origin in screen coordinates. */
	originX: number;
	originY: number;
	/** Content width in cells. */
	contentWidth: number;
	/** Number of content lines. */
	contentLineCount: number;
	/** Content line shown at the origin, i.e. the scroll offset. */
	scrollTop: number;
	/** Screen rows the content viewport occupies, inclusive. */
	viewportTop: number;
	viewportBottom: number;
}

const wordSegmenter = getWordSegmenter();
// Regular mode delegates double-click selection to the terminal emulator. Fullscreen owns mouse selection,
// so it uses iTerm2's default "characters considered part of a word" set:
// https://github.com/gnachman/iTerm2/blob/7f4ff739721f95d0b93003d8701c4523a7edf261/sources/Settings/iTermPreferences.m#L743
const TERMINAL_WORD_SELECTION_JOINERS = new Set(["/", "-", "+", "\\", "~", "_", "."]);

function clamp(value: number, min: number, max: number): number {
	return Math.max(min, Math.min(max, value));
}

/** Fresh selection state without an anchor or focus. */
export function createTextSelection<
	TPoint extends TextSelectionPoint = TextSelectionPoint,
>(): TextSelectionState<TPoint> {
	return { granularity: "character" };
}

/** Whether two points address the same cell. Extra point data, e.g. the pane a point belongs to, is ignored. */
export function isSameTextSelectionPoint(a: TextSelectionPoint, b: TextSelectionPoint): boolean {
	return a.row === b.row && a.col === b.col;
}

/** Turn a pointer cell into a content point, clamped to the visible viewport and to the content. */
export function contentSelectionPoint(options: ContentSelectionPointOptions): TextSelectionPoint {
	const pointerRow = clamp(options.y, options.viewportTop, options.viewportBottom);
	return {
		row: clamp(options.scrollTop + pointerRow - options.originY, 0, Math.max(0, options.contentLineCount - 1)),
		col: clamp(options.x - options.originX, 0, Math.max(0, options.contentWidth - 1)),
	};
}

/** Order an anchor/focus pair, or return undefined when it covers no cell. */
export function getTextSelectionRange<TPoint extends TextSelectionPoint>(
	anchor: TPoint,
	focus: TPoint,
): TextSelectionRange<TPoint> | undefined {
	if (isSameTextSelectionPoint(anchor, focus)) return undefined;
	const anchorBeforeFocus = anchor.row < focus.row || (anchor.row === focus.row && anchor.col < focus.col);
	return anchorBeforeFocus ? { start: anchor, end: focus } : { start: focus, end: anchor };
}

/**
 * Expand a point to the word under it. Segments separated by path-like joiners such as `/` or `-`
 * stay one word, matching the terminal's own double-click behavior.
 */
export function expandTextSelectionWord<TPoint extends TextSelectionPoint>(
	point: TPoint,
	line: string,
): TextSelectionRange<TPoint> | undefined {
	const text = stripTerminalSequences(line);
	const segments: Array<{ start: number; end: number; selectable: boolean; joiner: boolean }> = [];
	let start = 0;
	for (const segment of wordSegmenter.segment(text)) {
		const end = start + visibleWidth(segment.segment);
		const joiner = TERMINAL_WORD_SELECTION_JOINERS.has(segment.segment);
		segments.push({ start, end, selectable: segment.isWordLike === true || joiner, joiner });
		start = end;
	}
	const clickedSegmentIndex = segments.findIndex((segment) => point.col >= segment.start && point.col < segment.end);
	if (clickedSegmentIndex < 0) return undefined;

	const canJoin = (
		left: { selectable: boolean; joiner: boolean },
		right: { selectable: boolean; joiner: boolean },
	): boolean => left.selectable && right.selectable && (left.joiner || right.joiner);
	let selectionStart = segments[clickedSegmentIndex].start;
	let selectionEnd = segments[clickedSegmentIndex].end;
	for (let index = clickedSegmentIndex; index > 0 && canJoin(segments[index - 1], segments[index]); index--) {
		selectionStart = segments[index - 1].start;
	}
	for (
		let index = clickedSegmentIndex;
		index < segments.length - 1 && canJoin(segments[index], segments[index + 1]);
		index++
	) {
		selectionEnd = segments[index + 1].end;
	}
	return {
		start: { ...point, col: selectionStart },
		end: { ...point, col: selectionEnd, boundary: true },
	};
}

/** Expand a point to the whole content line. */
export function expandTextSelectionLine<TPoint extends TextSelectionPoint>(
	point: TPoint,
	line: string,
): TextSelectionRange<TPoint> {
	return {
		start: { ...point, col: 0 },
		end: { ...point, col: visibleWidth(line), boundary: true },
	};
}

/**
 * Selection state for a fresh press. A double or triple click selects the word or line under the
 * pointer; otherwise the selection starts as a single character at the pointer.
 */
export function beginTextSelection<TPoint extends TextSelectionPoint>(
	point: TPoint,
	clickCount: number,
	lineAt: (point: TPoint) => string,
): TextSelectionState<TPoint> {
	const range =
		clickCount === 2
			? expandTextSelectionWord(point, lineAt(point))
			: clickCount === 3
				? expandTextSelectionLine(point, lineAt(point))
				: undefined;
	if (!range) return { anchor: point, focus: point, granularity: "character" };
	return {
		anchor: range.start,
		focus: range.end,
		granularity: clickCount === 2 ? "word" : "line",
		initialRange: range,
	};
}

/**
 * Follow a drag. Character selections move the focus to the pointer, while word and line selections
 * keep their shape and extend from the range the click selected.
 */
export function extendTextSelectionFocus<TPoint extends TextSelectionPoint>(
	selection: TextSelectionState<TPoint>,
	point: TPoint,
	lineAt: (point: TPoint) => string,
): TextSelectionUpdate<TPoint> | undefined {
	const initial = selection.initialRange;
	if (selection.granularity === "character" || !initial) return { anchor: selection.anchor, focus: point };
	const range =
		selection.granularity === "word"
			? expandTextSelectionWord(point, lineAt(point))
			: expandTextSelectionLine(point, lineAt(point));
	if (!range) return undefined;
	const targetBeforeInitial =
		range.start.row < initial.start.row ||
		(range.start.row === initial.start.row && range.start.col < initial.start.col);
	return targetBeforeInitial
		? { anchor: initial.end, focus: range.start }
		: { anchor: initial.start, focus: range.end };
}

/** Cell columns a selection covers on one line. */
export function getTextSelectionLineColumns(
	line: string,
	row: number,
	range: TextSelectionRange<TextSelectionPoint>,
	minColumn = 0,
	maxColumn = visibleWidth(line),
): { start: number; end: number } {
	const lineWidth = visibleWidth(line);
	let start = Math.max(0, minColumn);
	let end = Math.min(lineWidth, maxColumn);
	if (row === range.start.row) {
		start = getGraphemeCellRange(line, range.start.col)?.start ?? Math.min(range.start.col, lineWidth);
	}
	if (row === range.end.row) {
		end = range.end.boundary
			? Math.min(range.end.col, lineWidth)
			: (getGraphemeCellRange(line, range.end.col)?.end ?? Math.min(range.end.col + 1, lineWidth));
	}
	return { start: Math.max(minColumn, start), end: Math.min(maxColumn, end) };
}

/**
 * Join extracted rows into clipboard text: row padding is dropped and a wrapped row keeps its line
 * break, so selecting two rendered rows yields two lines. Returns undefined only when nothing is left.
 */
export function joinSelectedLines(lines: readonly string[]): string | undefined {
	const text = lines.map((line) => line.trimEnd()).join("\n");
	return text.length === 0 ? undefined : text;
}

/** Extract the plain text a range covers from content lines. */
export function extractTextSelection(range: TextSelectionRange, lines: readonly string[]): string | undefined {
	const selected: string[] = [];
	for (let row = range.start.row; row <= range.end.row; row++) {
		const line = lines[row] ?? "";
		const columns = getTextSelectionLineColumns(line, row, range);
		selected.push(
			stripTerminalSequences(sliceByColumn(line, columns.start, Math.max(0, columns.end - columns.start), true)),
		);
	}
	return joinSelectedLines(selected);
}

/** Cell ranges to highlight, at most one per rendered line the range covers. */
export function getTextSelectionHighlights(
	range: TextSelectionRange,
	lines: readonly string[],
	options: TextSelectionHighlightOptions = {},
): TextSelectionHighlight[] {
	const firstRow = Math.max(options.minRow ?? 0, range.start.row);
	const lastRow = Math.min(options.maxRow ?? lines.length - 1, lines.length - 1, range.end.row);
	const highlights: TextSelectionHighlight[] = [];
	for (let row = firstRow; row <= lastRow; row++) {
		const line = lines[row] ?? "";
		const columns = getTextSelectionLineColumns(
			line,
			row,
			range,
			options.minColumnAt?.(line, row) ?? options.minColumn,
			options.maxColumnAt?.(line, row) ?? options.maxColumn,
		);
		if (columns.end <= columns.start) continue;
		highlights.push({ row, startCol: columns.start, endCol: columns.end });
	}
	return highlights;
}

/** Wrap text in reverse video, reapplying it after any SGR reset the text contains. */
export function highlightSelectedText(text: string): string {
	let result = "\x1b[7m";
	let index = 0;
	while (index < text.length) {
		const ansi = extractAnsiCode(text, index);
		if (!ansi) {
			result += text[index];
			index += 1;
			continue;
		}
		result += ansi.code;
		if (ansi.code.endsWith("m") || ansi.code === FAKE_CURSOR_END) result += "\x1b[7m";
		index += ansi.length;
	}
	return `${result}\x1b[27m`;
}
