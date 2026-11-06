import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { Frame } from "../src/components/frame.ts";
import { HStack } from "../src/components/h-stack.ts";
import { ScrollView } from "../src/components/scroll-view.ts";
import { VirtualStack } from "../src/components/virtual-stack.ts";
import { renderLayoutFrame } from "../src/layout.ts";
import { type Component, markComponentChanged } from "../src/tui.ts";

class Lines implements Component {
	revision = 0;
	renderCount = 0;
	readonly lines: string[];

	constructor(lines: string[]) {
		this.lines = lines;
	}

	render(): string[] {
		this.renderCount++;
		return this.lines;
	}

	invalidate(): void {
		markComponentChanged(this);
	}
}

describe("VirtualStack", () => {
	it("reports the full height and renders any line range", () => {
		const stack = new VirtualStack();
		stack.addChild(new Lines(["a", "b"]));
		stack.addChild(new Lines(["c"]));
		stack.addChild(new Lines(["d", "e", "f"]));

		assert.equal(stack.measureLines(20), 6);
		assert.deepEqual(stack.renderLines(20, 1, 5), ["b", "c", "d", "e"]);
		assert.deepEqual(stack.render(20), ["a", "b", "c", "d", "e", "f"]);
	});

	it("re-renders only children whose revision changed", () => {
		const stack = new VirtualStack();
		const first = new Lines(["first"]);
		const second = new Lines(["second"]);
		stack.addChild(first);
		stack.addChild(second);

		stack.measureLines(20);
		stack.measureLines(20);
		assert.equal(first.renderCount, 1);
		assert.equal(second.renderCount, 1);

		second.invalidate();
		stack.measureLines(20);
		assert.equal(first.renderCount, 1);
		assert.equal(second.renderCount, 2);
	});
});

describe("virtual scroll painting", () => {
	it("asks for the visible rows instead of the whole document", () => {
		const document = new VirtualStack();
		const rows = Array.from({ length: 500 }, (_, index) => `row ${index}`);
		const child = new Lines(rows);
		document.addChild(child);

		const scroll = new ScrollView(document, { follow: "end" });
		const frame = new Frame(scroll);
		const render = () => renderLayoutFrame(frame, 30, 10, () => {});

		const first = render();
		assert.equal(child.renderCount, 1);
		assert.ok(first.lines.some((line) => line.includes("row 499")));

		// The document is unchanged, so a second frame renders no rows and re-renders nothing.
		const second = render();
		assert.equal(child.renderCount, 1);
		assert.deepEqual(second.lines, first.lines);

		scroll.scrollBy(-5);
		render();
		assert.equal(child.renderCount, 1);
	});

	it("keeps painting correct content after scrolling", () => {
		const document = new VirtualStack();
		document.addChild(new Lines(Array.from({ length: 40 }, (_, index) => `row ${index}`)));
		const scroll = new ScrollView(document);
		const frame = new Frame(scroll);
		const render = () => renderLayoutFrame(frame, 20, 6, () => {});

		scroll.scrollToStart();
		const top = render().lines;
		assert.ok(top[1]?.includes("row 0"));

		scroll.scrollBy(30);
		const scrolled = render().lines;
		assert.ok(scrolled[1]?.includes("row 30"));
		assert.ok(scrolled[4]?.includes("row 33"));
	});
});

/** A stack that defers its leading rows as soon as it has `minMeasuredLines` rows. */
function progressiveRows(count: number, minMeasuredLines: number): { stack: VirtualStack; rows: Lines[] } {
	const stack = new VirtualStack({ minMeasuredLines, measureBudgetMs: 0 });
	const rows = Array.from({ length: count }, (_, index) => new Lines([`row ${index}`]));
	for (const row of rows) stack.addChild(row);
	return { stack, rows };
}

function paintedRows(lines: readonly string[]): number[] {
	return lines.flatMap((line) => {
		const match = /row (\d+)/.exec(line);
		return match ? [Number(match[1])] : [];
	});
}

describe("VirtualStack progressive measurement", () => {
	it("measures a freshly filled stack from the bottom and finishes over later measures", () => {
		const { stack, rows } = progressiveRows(6, 2);

		assert.equal(stack.measureLines(20), 2);
		assert.deepEqual(stack.renderLines(20, 0, 2), ["row 4", "row 5"]);
		assert.equal(rows[0]!.renderCount, 0);
		assert.deepEqual(stack.takeMeasureProgress(), { insertedAbove: 0, pending: true });

		assert.equal(stack.measureLines(20), 3);
		assert.deepEqual(stack.takeMeasureProgress(), { insertedAbove: 1, pending: true });
		assert.deepEqual(stack.renderLines(20, 0, 3), ["row 3", "row 4", "row 5"]);

		while (stack.takeMeasureProgress().pending) stack.measureLines(20);
		assert.equal(stack.measureLines(20), 6);
		assert.deepEqual(
			stack.renderLines(20, 0, 6),
			rows.map((_, index) => `row ${index}`),
		);
		assert.ok(rows.every((row) => row.renderCount === 1));
	});

	it("does not measure further while painting the rows it reported", () => {
		const { stack, rows } = progressiveRows(6, 2);
		stack.measureLines(20);

		assert.deepEqual(stack.renderLines(20, 0, 10), ["row 4", "row 5"]);
		assert.equal(rows[3]!.renderCount, 0);
	});

	it("renders everything for a full render and reports the rows it added above", () => {
		const { stack } = progressiveRows(6, 2);
		stack.measureLines(20);
		stack.takeMeasureProgress();

		assert.deepEqual(stack.render(20), ["row 0", "row 1", "row 2", "row 3", "row 4", "row 5"]);
		assert.deepEqual(stack.takeMeasureProgress(), { insertedAbove: 4, pending: false });
	});

	it("keeps the rows in view while the rows above them are measured", () => {
		const { stack } = progressiveRows(10, 3);
		const scroll = new ScrollView(stack);
		const frame = new Frame(scroll);
		let requested = 0;
		const render = () => renderLayoutFrame(frame, 20, 5, () => requested++).lines;

		assert.deepEqual(paintedRows(render()), [7, 8, 9]);
		assert.equal(requested, 1);
		while (requested > 0) {
			requested = 0;
			assert.deepEqual(paintedRows(render()), [7, 8, 9]);
		}
		assert.equal(stack.measureLines(20), 10);

		scroll.scrollToStart();
		assert.deepEqual(paintedRows(render()), [0, 1, 2]);
	});

	it("stays at the end while the rows above are measured", () => {
		const { stack } = progressiveRows(10, 3);
		const scroll = new ScrollView(stack, { follow: "end" });
		const frame = new Frame(scroll);
		let requested = 0;
		const render = () => renderLayoutFrame(frame, 20, 5, () => requested++).lines;

		do {
			requested = 0;
			assert.deepEqual(paintedRows(render()), [7, 8, 9]);
		} while (requested > 0);
		assert.equal(stack.measureLines(20), 10);
	});

	it("measures a document inside a stretched row on demand", () => {
		const { stack, rows } = progressiveRows(10, 3);
		const root = new HStack([{ component: new Frame(new ScrollView(stack, { follow: "end" })), grow: 1, basis: 0 }]);

		const painted = renderLayoutFrame(root, 20, 5, () => {}).lines;

		assert.deepEqual(paintedRows(painted), [7, 8, 9]);
		assert.equal(rows[0]!.renderCount, 0);
	});
});
