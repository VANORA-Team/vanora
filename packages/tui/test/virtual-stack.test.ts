import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { Frame } from "../src/components/frame.ts";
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
