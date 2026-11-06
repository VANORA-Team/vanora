import { isImageLine } from "./terminal-image.ts";
import {
	beginTextSelection,
	createTextSelection,
	expandTextSelectionWord,
	extendTextSelectionFocus,
	extractTextSelection,
	getTextSelectionHighlights,
	getTextSelectionRange,
	highlightSelectedText,
	isSameTextSelectionPoint,
	type TextSelectionHighlightOptions,
	type TextSelectionPoint,
	type TextSelectionRange,
	type TextSelectionState,
} from "./text-selection.ts";
import type { TextSelectionServices } from "./tui.ts";
import { sliceByColumn, visibleWidth } from "./utils.ts";

/** Pointer coordinates in the component's own viewport. */
export interface SelectionPointer {
	x: number;
	y: number;
}

/** Completed gesture, so the owner can route a single click separately from selection. */
export interface TextSelectionGestureResult {
	/** `none` when no press was in progress; `click` is the first unmoved click only. */
	kind: "none" | "click" | "selection";
	/** Consecutive click count of the press that started the gesture. */
	clickCount: number;
	/** Whether the pointer stayed on the press cell for the whole gesture. */
	stationary: boolean;
	/** Extracted text of the selection the gesture produced. */
	text?: string;
}

/** Services provided by the component that owns the document and its viewport. */
export interface TextSelectionControllerOptions {
	pointAt(pointer: SelectionPointer): TextSelectionPoint | undefined;
	lineAt(row: number): string;
	/** Override extraction when a document preserves whitespace or uses non-rendered line boundaries. */
	extract?(range: TextSelectionRange): string | undefined;
	requestRender(): void;
	copy?(text: string): Promise<boolean | string>;
	copyOnSelect?(): boolean;
	/** Direction in which to scroll for a pointer at the edge of the viewport. */
	autoScrollDirection?(pointer: SelectionPointer): -1 | 0 | 1;
	/** Return true when scrolling actually moved the viewport. */
	scrollBy?(direction: -1 | 1): boolean;
}

/** Selection and mouse gesture state owned by one selectable component. */
export class TextSelectionController {
	private selection: TextSelectionState = createTextSelection();
	private pressPoint?: TextSelectionPoint;
	private pressPointer?: SelectionPointer;
	private clickCount = 1;
	private dragged = false;
	private lastClick?: { timestamp: number; row: number; start: number; end: number; count: number };
	private pointer?: SelectionPointer;
	private timer?: NodeJS.Timeout;
	private fallback?: TextSelectionServices;
	private readonly options: TextSelectionControllerOptions;

	constructor(options: TextSelectionControllerOptions) {
		this.options = options;
	}

	/** Whether a press is in progress, so a pointer motion belongs to this gesture. */
	get gestureActive(): boolean {
		return this.pressPoint !== undefined;
	}

	get range(): TextSelectionRange | undefined {
		const { anchor, focus } = this.selection;
		return anchor && focus ? getTextSelectionRange(anchor, focus) : undefined;
	}

	/** Adopt the renderer's clipboard services when the owner injected none of its own. */
	useFallbackServices(services: TextSelectionServices): void {
		this.fallback = services;
	}

	/** Clipboard handler this selection copies through: the owner's own, else the renderer's. */
	private copyHandler(): ((text: string) => Promise<boolean | string>) | undefined {
		return this.options.copy ?? this.fallback?.copy;
	}

	private copiesOnSelect(): boolean {
		return (this.options.copyOnSelect ?? this.fallback?.copyOnSelect)?.() ?? true;
	}

	get selectedText(): string | undefined {
		const range = this.range;
		if (!range) return undefined;
		if (this.options.extract) return this.options.extract(range);
		const lines: string[] = [];
		for (let row = range.start.row; row <= range.end.row; row++) lines.push(this.options.lineAt(row));
		return extractTextSelection(
			{ start: { ...range.start, row: 0 }, end: { ...range.end, row: range.end.row - range.start.row } },
			lines,
		);
	}

	/** Highlight the intersection with a rendered document slice without changing the source lines. */
	highlightLines(lines: readonly string[], startRow: number, options: TextSelectionHighlightOptions = {}): string[] {
		const range = this.range;
		if (!range) return [...lines];
		const localRange = {
			start: { ...range.start, row: range.start.row - startRow },
			end: { ...range.end, row: range.end.row - startRow },
		};
		const result = [...lines];
		for (const highlight of getTextSelectionHighlights(localRange, lines, options)) {
			const line = result[highlight.row];
			if (line === undefined || isImageLine(line)) continue;
			const before = sliceByColumn(line, 0, highlight.startCol, true);
			const selected = sliceByColumn(line, highlight.startCol, highlight.endCol - highlight.startCol, true);
			const after = sliceByColumn(line, highlight.endCol, Math.max(0, visibleWidth(line) - highlight.endCol), true);
			// A clipped slice can drop a trailing background reset that follows the selected cells.
			// Restore it so a message background cannot bleed into the next pane.
			const backgroundReset = line.includes("\x1b[49m") ? "\x1b[49m" : "";
			result[highlight.row] = `${before}${highlightSelectedText(selected)}${after}${backgroundReset}`;
		}
		return result;
	}

	/** Begin a gesture; return false when the component cannot map this pointer. */
	press(pointer: SelectionPointer, now = Date.now()): boolean {
		const point = this.options.pointAt(pointer);
		if (!point) return false;
		this.stopAutoScroll();
		const word = expandTextSelectionWord(point, this.options.lineAt(point.row));
		const previous = this.lastClick;
		const count =
			word &&
			previous &&
			now - previous.timestamp <= 500 &&
			previous.row === point.row &&
			previous.start === word.start.col &&
			previous.end === word.end.col
				? (previous.count % 3) + 1
				: 1;
		this.lastClick = word
			? { timestamp: now, row: point.row, start: word.start.col, end: word.end.col, count }
			: undefined;
		this.selection = beginTextSelection(point, count, (target) => this.options.lineAt(target.row));
		this.pressPoint = point;
		this.pressPointer = { ...pointer };
		this.clickCount = count;
		this.dragged = false;
		this.options.requestRender();
		return true;
	}

	drag(pointer: SelectionPointer): void {
		if (!this.pressPoint) return;
		this.dragged = true;
		this.lastClick = undefined;
		this.extend(pointer);
		this.pointer = pointer;
		const direction = this.options.autoScrollDirection?.(pointer) ?? 0;
		if (!direction || !this.options.scrollBy) {
			this.stopAutoScroll();
			return;
		}
		if (!this.timer) {
			this.timer = setInterval(() => this.autoScroll(), 50);
			this.timer.unref();
		}
	}

	/** Finish a gesture. Only a first, unmoved click may be routed to child controls or links. */
	release(pointer: SelectionPointer): TextSelectionGestureResult {
		const start = this.pressPoint;
		const pressPointer = this.pressPointer;
		if (!start || !pressPointer) return { kind: "none", clickCount: 1, stationary: false };
		this.stopAutoScroll();
		this.extend(pointer);
		const end = this.options.pointAt(pointer);
		const stationary =
			!this.dragged &&
			pointer.x === pressPointer.x &&
			pointer.y === pressPointer.y &&
			end !== undefined &&
			isSameTextSelectionPoint(start, end);
		const click = stationary && this.clickCount === 1;
		this.pressPoint = undefined;
		this.pressPointer = undefined;
		const text = this.selectedText;
		this.options.requestRender();
		return {
			kind: click ? "click" : "selection",
			clickCount: this.clickCount,
			stationary,
			...(text === undefined ? {} : { text }),
		};
	}

	/** Request automatic copy only after the owner has classified the completed gesture. */
	copyOnRelease(result: TextSelectionGestureResult): void {
		if (result.kind !== "selection" || !result.text) return;
		this.copySelectionIfEnabled();
	}

	/** Copy the completed selection when the owner lets a gesture copy automatically. */
	copySelectionIfEnabled(): void {
		if (!this.copiesOnSelect()) return;
		void this.copySelection();
	}

	/** Copy the completed selection now, whatever copy-on-select says. */
	copySelection(): Promise<boolean | string> {
		const text = this.selectedText;
		const copy = this.copyHandler();
		if (!text || !copy) return Promise.resolve(false);
		return copy(text);
	}

	/** Stop a gesture on focus loss, unmount, or terminal shutdown. Retains a completed selection. */
	cancelGesture(): void {
		this.stopAutoScroll();
		this.pressPoint = undefined;
		this.pressPointer = undefined;
		this.lastClick = undefined;
	}

	clear(): void {
		this.cancelGesture();
		this.selection = createTextSelection();
		this.options.requestRender();
	}

	/** Move the selection with its content when the document gained `rows` rows above it. */
	shiftRows(rows: number): void {
		if (rows === 0) return;
		const shift = (point: TextSelectionPoint): TextSelectionPoint => ({ ...point, row: point.row + rows });
		const { anchor, focus, initialRange } = this.selection;
		if (anchor) this.selection.anchor = shift(anchor);
		if (focus) this.selection.focus = shift(focus);
		if (initialRange)
			this.selection.initialRange = { start: shift(initialRange.start), end: shift(initialRange.end) };
		if (this.pressPoint) this.pressPoint = shift(this.pressPoint);
		if (this.lastClick) this.lastClick.row += rows;
	}

	private extend(pointer: SelectionPointer): void {
		const point = this.options.pointAt(pointer);
		if (!point) return;
		const update = extendTextSelectionFocus(this.selection, point, (target) => this.options.lineAt(target.row));
		if (!update) return;
		this.selection.anchor = update.anchor;
		this.selection.focus = update.focus;
		this.options.requestRender();
	}

	private autoScroll(): void {
		const pointer = this.pointer;
		const direction = pointer && this.options.autoScrollDirection?.(pointer);
		if (!pointer || !direction || !this.options.scrollBy?.(direction)) {
			this.stopAutoScroll();
			return;
		}
		this.extend(pointer);
	}

	private stopAutoScroll(): void {
		if (this.timer) clearInterval(this.timer);
		this.timer = undefined;
		this.pointer = undefined;
	}
}
