import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { TextSelectionController } from "../src/text-selection-controller.ts";

function fixture(copyOnSelect = true) {
	const lines = ["first α界", "second line", "third line", "fourth line"];
	const copied: string[] = [];
	let top = 0;
	const selection = new TextSelectionController({
		pointAt: ({ x, y }) => ({ row: top + Math.max(0, Math.min(1, y)), col: Math.max(0, x) }),
		lineAt: (row) => lines[row] ?? "",
		requestRender: () => {},
		copy: async (text) => {
			copied.push(text);
			return true;
		},
		copyOnSelect: () => copyOnSelect,
		autoScrollDirection: ({ y }) => (y >= 1 ? 1 : 0),
		scrollBy: (direction) => {
			const next = Math.max(0, Math.min(lines.length - 2, top + direction));
			if (next === top) return false;
			top = next;
			return true;
		},
	});
	return { selection, copied, getTop: () => top };
}

describe("component text selection controller", () => {
	it("extracts and copies the exact multi-line selection", () => {
		const { selection, copied } = fixture();
		selection.press({ x: 6, y: 0 });
		selection.drag({ x: 5, y: 1 });
		const result = selection.release({ x: 5, y: 1 });
		assert.deepEqual(copied, []);
		selection.copyOnRelease(result);
		assert.equal(selection.selectedText, "α界\nsecond");
		assert.deepEqual(copied, ["α界\nsecond"]);
		const source = ["second line", "third line"];
		assert.deepEqual(selection.highlightLines(source, 1), ["\x1b[7msecond\x1b[27m line", "third line"]);
		assert.deepEqual(source, ["second line", "third line"]);
	});

	it("uses document-specific extraction without trimming meaningful whitespace", () => {
		const copied: string[] = [];
		const lines = ["first  ", "second"];
		const selection = new TextSelectionController({
			pointAt: ({ x, y }) => ({ row: y, col: x }),
			lineAt: (row) => lines[row] ?? "",
			extract: (range) =>
				`${lines[range.start.row]!.slice(range.start.col)}\n${lines[range.end.row]!.slice(0, range.end.col + 1)}`,
			requestRender: () => {},
			copy: async (text) => {
				copied.push(text);
				return true;
			},
		});
		selection.press({ x: 0, y: 0 });
		selection.drag({ x: 2, y: 1 });
		const result = selection.release({ x: 2, y: 1 });
		selection.copyOnRelease(result);
		assert.equal(selection.selectedText, "first  \nsec");
		assert.deepEqual(copied, ["first  \nsec"]);
	});

	it("closes a background style after highlighting a clipped line", () => {
		const line = "\x1b[42mhello     \x1b[49m";
		const selection = new TextSelectionController({
			pointAt: ({ x, y }) => ({ row: y, col: x }),
			lineAt: () => line,
			requestRender: () => {},
		});
		selection.press({ x: 0, y: 0 });
		selection.drag({ x: 5, y: 0 });
		selection.release({ x: 5, y: 0 });

		assert.ok(selection.highlightLines([line], 0)[0]?.endsWith("\x1b[49m"));
	});

	it("supports word and line clicks without automatically copying when disabled", () => {
		const { selection, copied } = fixture(false);
		const p = { x: 2, y: 0 };
		selection.press(p, 100);
		selection.release(p);
		selection.press(p, 200);
		selection.copyOnRelease(selection.release(p));
		assert.equal(selection.selectedText, "first");
		selection.press(p, 300);
		selection.copyOnRelease(selection.release(p));
		assert.equal(selection.selectedText, "first α界");
		assert.deepEqual(copied, []);
	});

	it("distinguishes a single click, multi-click, and a drag back to the start", () => {
		const { selection } = fixture(false);
		const point = { x: 2, y: 0 };
		selection.press(point, 100);
		assert.deepEqual(selection.release(point), { kind: "click", clickCount: 1, stationary: true });
		selection.press(point, 200);
		assert.deepEqual(selection.release(point), { kind: "selection", clickCount: 2, stationary: true, text: "first" });
		selection.press(point, 300);
		assert.deepEqual(selection.release(point), {
			kind: "selection",
			clickCount: 3,
			stationary: true,
			text: "first α界",
		});
		selection.press(point, 1000);
		selection.drag({ x: 4, y: 0 });
		selection.drag(point);
		assert.deepEqual(selection.release(point), { kind: "selection", clickCount: 1, stationary: false });
	});

	it("keeps independently owned selections isolated and clears gesture state", () => {
		const first = fixture(false);
		const second = fixture(false);
		first.selection.press({ x: 0, y: 0 });
		first.selection.drag({ x: 4, y: 0 });
		first.selection.release({ x: 4, y: 0 });
		second.selection.press({ x: 0, y: 1 });
		second.selection.drag({ x: 5, y: 1 });
		second.selection.release({ x: 5, y: 1 });
		assert.equal(first.selection.selectedText, "first");
		assert.equal(second.selection.selectedText, "second");
		first.selection.clear();
		assert.equal(first.selection.selectedText, undefined);
		assert.equal(second.selection.selectedText, "second");
	});

	it("stops an in-progress drag when the component loses ownership", async () => {
		const { selection, getTop } = fixture(false);
		selection.press({ x: 0, y: 0 });
		selection.drag({ x: 4, y: 1 });
		await new Promise((resolve) => setTimeout(resolve, 60));
		selection.cancelGesture();
		const top = getTop();
		await new Promise((resolve) => setTimeout(resolve, 80));
		assert.equal(getTop(), top);
		assert.deepEqual(selection.release({ x: 4, y: 1 }), { kind: "none", clickCount: 1, stationary: false });
	});

	it("auto-scrolls while dragging at the edge and stops on release", async () => {
		const { selection, getTop } = fixture(false);
		selection.press({ x: 0, y: 0 });
		selection.drag({ x: 4, y: 1 });
		await new Promise((resolve) => setTimeout(resolve, 130));
		assert.ok(getTop() > 0);
		selection.release({ x: 4, y: 1 });
		assert.ok(selection.selectedText?.startsWith("first α界\nsecond line\n"));
		const top = getTop();
		await new Promise((resolve) => setTimeout(resolve, 80));
		assert.equal(getTop(), top);
	});

	it("keeps selecting the same text after rows are inserted above it", () => {
		const lines = ["first line", "second line", "third line"];
		const selection = new TextSelectionController({
			pointAt: ({ x, y }) => ({ row: y, col: x }),
			lineAt: (row) => lines[row] ?? "",
			requestRender: () => {},
		});
		selection.press({ x: 2, y: 1 });
		selection.drag({ x: 4, y: 2 });
		selection.release({ x: 4, y: 2 });
		const before = selection.selectedText;
		assert.equal(before, "cond line\nthird");

		lines.unshift("new zero", "new one");
		selection.shiftRows(2);

		assert.equal(selection.selectedText, before);
		assert.deepEqual(selection.range, { start: { row: 3, col: 2 }, end: { row: 4, col: 4 } });
	});
});
