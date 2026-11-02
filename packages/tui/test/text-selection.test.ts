import assert from "node:assert";
import { describe, it } from "node:test";
import {
	beginTextSelection,
	contentSelectionPoint,
	createTextSelection,
	expandTextSelectionLine,
	expandTextSelectionWord,
	extendTextSelectionFocus,
	extractTextSelection,
	getTextSelectionHighlights,
	getTextSelectionLineColumns,
	getTextSelectionRange,
	highlightSelectedText,
	isSameTextSelectionPoint,
	joinSelectedLines,
} from "../src/text-selection.ts";

describe("text selection ranges", () => {
	it("orders a range when the anchor comes after the focus", () => {
		const anchor = { row: 2, col: 5 };
		const focus = { row: 0, col: 1 };
		assert.deepStrictEqual(getTextSelectionRange(anchor, focus), { start: focus, end: anchor });
		assert.deepStrictEqual(getTextSelectionRange(focus, anchor), { start: focus, end: anchor });
	});

	it("treats an anchor and focus on the same cell as empty", () => {
		assert.strictEqual(getTextSelectionRange({ row: 1, col: 2 }, { row: 1, col: 2 }), undefined);
		assert.strictEqual(getTextSelectionRange({ row: 1, col: 2 }, { row: 1, col: 2, boundary: true }), undefined);
	});

	it("compares points by row and column only", () => {
		assert.strictEqual(isSameTextSelectionPoint({ row: 3, col: 4 }, { row: 3, col: 4, boundary: true }), true);
		assert.strictEqual(isSameTextSelectionPoint({ row: 3, col: 4 }, { row: 3, col: 5 }), false);
		assert.strictEqual(isSameTextSelectionPoint({ row: 3, col: 4 }, { row: 4, col: 4 }), false);
	});
});

describe("text selection points", () => {
	it("maps a pointer cell to a content point through the content origin and scroll offset", () => {
		const geometry = {
			originX: 5,
			originY: 2,
			contentWidth: 10,
			contentLineCount: 100,
			scrollTop: 40,
			viewportTop: 2,
			viewportBottom: 11,
		};
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, x: 5, y: 2 }), { row: 40, col: 0 });
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, x: 7, y: 5 }), { row: 43, col: 2 });
	});

	it("clamps pointer cells to the viewport, the content width, and the content height", () => {
		const geometry = {
			originX: 5,
			originY: 2,
			contentWidth: 10,
			contentLineCount: 100,
			scrollTop: 40,
			viewportTop: 2,
			viewportBottom: 11,
		};
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, x: 0, y: 0 }), { row: 40, col: 0 });
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, x: 100, y: 20 }), { row: 49, col: 9 });
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, contentLineCount: 41, x: 5, y: 11 }), {
			row: 40,
			col: 0,
		});
		assert.deepStrictEqual(contentSelectionPoint({ ...geometry, contentLineCount: 0, x: 5, y: 2 }), {
			row: 0,
			col: 0,
		});
	});
});

describe("text selection expansion", () => {
	it("expands a point to the word under it", () => {
		assert.deepStrictEqual(expandTextSelectionWord({ row: 1, col: 7 }, "alpha beta"), {
			start: { row: 1, col: 6 },
			end: { row: 1, col: 10, boundary: true },
		});
	});

	it("keeps path-like segments in one word", () => {
		const line = "src/text-selection.ts rest";
		assert.deepStrictEqual(expandTextSelectionWord({ row: 0, col: 6 }, line), {
			start: { row: 0, col: 0 },
			end: { row: 0, col: 21, boundary: true },
		});
	});

	it("returns undefined for a point outside the line", () => {
		assert.strictEqual(expandTextSelectionWord({ row: 0, col: 40 }, "alpha beta"), undefined);
	});

	it("expands a point to the whole line, ignoring styling", () => {
		assert.deepStrictEqual(expandTextSelectionLine({ row: 2, col: 3 }, "\x1b[31malpha\x1b[0m"), {
			start: { row: 2, col: 0 },
			end: { row: 2, col: 5, boundary: true },
		});
	});

	it("selects the word or line a multi-click expanded to", () => {
		const lineAt = (): string => "alpha beta";
		assert.deepStrictEqual(beginTextSelection({ row: 0, col: 7 }, 1, lineAt), {
			anchor: { row: 0, col: 7 },
			focus: { row: 0, col: 7 },
			granularity: "character",
		});
		const word = beginTextSelection({ row: 0, col: 7 }, 2, lineAt);
		assert.strictEqual(word.granularity, "word");
		assert.deepStrictEqual(word.anchor, { row: 0, col: 6 });
		assert.deepStrictEqual(word.focus, { row: 0, col: 10, boundary: true });
		assert.deepStrictEqual(word.initialRange, { start: word.anchor, end: word.focus });
		const line = beginTextSelection({ row: 0, col: 7 }, 3, lineAt);
		assert.strictEqual(line.granularity, "line");
		assert.deepStrictEqual(line.anchor, { row: 0, col: 0 });
		assert.deepStrictEqual(line.focus, { row: 0, col: 10, boundary: true });
	});

	it("moves the focus for character drags and keeps the shape for word drags", () => {
		const lineAt = (): string => "alpha beta gamma";
		const character = beginTextSelection({ row: 0, col: 2 }, 1, lineAt);
		assert.deepStrictEqual(extendTextSelectionFocus(character, { row: 0, col: 8 }, lineAt), {
			anchor: { row: 0, col: 2 },
			focus: { row: 0, col: 8 },
		});

		const word = beginTextSelection({ row: 0, col: 7 }, 2, lineAt);
		assert.deepStrictEqual(extendTextSelectionFocus(word, { row: 0, col: 13 }, lineAt), {
			anchor: { row: 0, col: 6 },
			focus: { row: 0, col: 16, boundary: true },
		});
		assert.deepStrictEqual(extendTextSelectionFocus(word, { row: 0, col: 1 }, lineAt), {
			anchor: { row: 0, col: 10, boundary: true },
			focus: { row: 0, col: 0 },
		});
	});

	it("keeps an empty state without an anchor", () => {
		const empty = createTextSelection();
		assert.deepStrictEqual(empty, { granularity: "character" });
		assert.deepStrictEqual(
			extendTextSelectionFocus(empty, { row: 0, col: 3 }, () => "alpha"),
			{
				anchor: undefined,
				focus: { row: 0, col: 3 },
			},
		);
	});
});

describe("text selection extraction", () => {
	it("extracts a single-line range", () => {
		const lines = ["alpha", "beta"];
		assert.strictEqual(
			extractTextSelection({ start: { row: 0, col: 1 }, end: { row: 0, col: 3, boundary: true } }, lines),
			"lp",
		);
		assert.strictEqual(extractTextSelection({ start: { row: 0, col: 1 }, end: { row: 0, col: 3 } }, lines), "lph");
	});

	it("joins a multi-line range with line breaks and drops row padding", () => {
		const lines = ["alpha   ", "  beta  "];
		assert.strictEqual(
			extractTextSelection({ start: { row: 0, col: 2 }, end: { row: 1, col: 6, boundary: true } }, lines),
			"pha\n  beta",
		);
	});

	it("returns undefined when the range covers no text", () => {
		assert.strictEqual(
			extractTextSelection({ start: { row: 0, col: 0 }, end: { row: 0, col: 0, boundary: true } }, ["alpha"]),
			undefined,
		);
		assert.strictEqual(
			extractTextSelection({ start: { row: 4, col: 0 }, end: { row: 4, col: 2, boundary: true } }, ["alpha"]),
			undefined,
		);
	});

	it("joins rows without trailing padding", () => {
		assert.strictEqual(joinSelectedLines(["alpha  ", "beta"]), "alpha\nbeta");
		assert.strictEqual(joinSelectedLines(["alpha"]), "alpha");
		// Only a completely empty result counts as no selection; blank rows keep their line breaks.
		assert.strictEqual(joinSelectedLines(["", "   "]), "\n");
		assert.strictEqual(joinSelectedLines([]), undefined);
	});
});

describe("text selection highlights", () => {
	it("produces one range per rendered line of a wrapped selection", () => {
		const lines = ["0123456789", "abcdefghij"];
		const range = { start: { row: 0, col: 7 }, end: { row: 1, col: 4, boundary: true } };
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines), [
			{ row: 0, startCol: 7, endCol: 10 },
			{ row: 1, startCol: 0, endCol: 4 },
		]);
	});

	it("clamps highlights to the visible rows and columns", () => {
		const lines = ["0123456789", "abcdefghij"];
		const range = { start: { row: 0, col: 7 }, end: { row: 1, col: 4, boundary: true } };
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines, { minColumn: 2, maxColumn: 8 }), [
			{ row: 0, startCol: 7, endCol: 8 },
			{ row: 1, startCol: 2, endCol: 4 },
		]);
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines, { minColumn: 2, maxColumn: 7 }), [
			{ row: 1, startCol: 2, endCol: 4 },
		]);
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines, { minRow: 1, maxRow: 1 }), [
			{ row: 1, startCol: 0, endCol: 4 },
		]);
	});

	it("skips rows the selection does not reach", () => {
		const lines = ["alpha", "beta", "gamma"];
		const range = { start: { row: 1, col: 1 }, end: { row: 1, col: 3, boundary: true } };
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines), [{ row: 1, startCol: 1, endCol: 3 }]);
		assert.deepStrictEqual(getTextSelectionHighlights(range, lines, { maxRow: 0 }), []);
	});

	it("reports the cells a selection covers on one line", () => {
		assert.deepStrictEqual(
			getTextSelectionLineColumns("abcdef", 1, { start: { row: 0, col: 0 }, end: { row: 1, col: 2 } }),
			{
				start: 0,
				end: 3,
			},
		);
		assert.deepStrictEqual(
			getTextSelectionLineColumns("abcdef", 1, {
				start: { row: 1, col: 1 },
				end: { row: 1, col: 2, boundary: true },
			}),
			{ start: 1, end: 2 },
		);
	});
});

describe("text selection styling", () => {
	it("wraps selected text in reverse video", () => {
		assert.strictEqual(highlightSelectedText("alpha"), "\x1b[7malpha\x1b[27m");
	});

	it("reapplies reverse video after a reset inside the selection", () => {
		assert.strictEqual(highlightSelectedText("al\x1b[0mpha"), "\x1b[7mal\x1b[0m\x1b[7mpha\x1b[27m");
	});
});
