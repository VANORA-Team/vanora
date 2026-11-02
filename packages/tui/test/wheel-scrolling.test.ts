import assert from "node:assert";
import { describe, it } from "node:test";
import { HStack } from "../src/components/h-stack.ts";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import { VStack } from "../src/components/v-stack.ts";
import type { Component, TuiMouseEvent } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

class FocusStub implements Component {
	focused = false;
	focusable = true;

	render(): string[] {
		return ["focus"];
	}

	invalidate(): void {}

	handleInput(): void {}
}

function lines(prefix: string, count: number): string {
	return Array.from({ length: count }, (_, index) => `${prefix}${index + 1}`).join("\n");
}

function wheelEvent(delta: number): TuiMouseEvent {
	return {
		type: "wheel",
		button: "none",
		x: 0,
		y: 0,
		screenX: 0,
		screenY: 0,
		width: 10,
		height: 10,
		shift: false,
		alt: false,
		ctrl: false,
		wheelDelta: delta,
	};
}

describe("wheel scrolling", () => {
	it("scrolls only the scroll view under the pointer", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const scrollView = new ScrollView(new Text(lines("a", 7), 0, 0));
		tui.setLayoutRoot(
			new HStack([
				{ component: scrollView, basis: 10, shrink: 0 },
				{ component: new Text(lines("b", 4), 0, 0), basis: 10, shrink: 0 },
			]),
		);
		tui.start();
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 0);

		terminal.sendInput("\x1b[<65;5;1M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 1);
		assert.deepStrictEqual(
			terminal.getViewport().map((line) => line.trimEnd()),
			["a2        b1", "a3        b2", "a4        b3", "a5        b4"],
		);
		tui.stop();
	});

	it("does nothing over an area without a scroll view", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const scrollView = new ScrollView(new Text(lines("a", 7), 0, 0));
		tui.setLayoutRoot(
			new HStack([
				{ component: scrollView, basis: 10, shrink: 0 },
				{ component: new Text(lines("b", 4), 0, 0), basis: 10, shrink: 0 },
			]),
		);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<65;15;1M");
		await terminal.sendInput("\x1b[<64;15;1M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 0);
		tui.stop();
	});

	it("scrolls while a different component holds keyboard focus", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const focusStub = new FocusStub();
		const scrollView = new ScrollView(new Text(lines("a", 7), 0, 0));
		tui.setLayoutRoot(
			new VStack([
				{ component: scrollView, basis: 0, grow: 1, minSize: 1 },
				{ component: focusStub, basis: 1 },
			]),
		);
		tui.start();
		await terminal.waitForRender();
		tui.setFocus(focusStub);
		assert.strictEqual(tui.getFocusedComponent(), focusStub);

		terminal.sendInput("\x1b[<65;1;1M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 1);
		assert.strictEqual(tui.getFocusedComponent(), focusStub);
		tui.stop();
	});

	it("scrolls a scroll view behind an overlay that does not handle the wheel", async () => {
		const terminal = new VirtualTerminal(20, 6);
		const tui = new TuiAltScreen(terminal);
		tui.addChild(new Text(lines("line ", 12), 0, 0));
		tui.start();
		await terminal.waitForRender();
		const topBefore = tui.viewportTop;

		terminal.sendInput("\x1b[<64;3;1M");
		await terminal.waitForRender();
		assert.ok(tui.viewportTop < topBefore);
		tui.stop();
	});

	it("returns the unused wheel delta and consumes it when overscroll is contained", () => {
		const chaining = new ScrollView(new Text(lines("a", 6), 0, 0));
		chaining.updateLayout(6, 2, () => {});
		assert.strictEqual(chaining.handleMouse(wheelEvent(3))?.wheelDelta, undefined);
		assert.strictEqual(chaining.scrollTop, 3);

		// At the end only the unused part of the delta is left for an enclosing scroll view.
		const unconsumed = chaining.handleMouse(wheelEvent(3));
		assert.strictEqual(unconsumed?.handled, true);
		assert.strictEqual(unconsumed?.wheelDelta, 2);
		assert.strictEqual(chaining.scrollTop, 4);

		const contained = new ScrollView(new Text(lines("a", 6), 0, 0), { overscroll: "contain" });
		contained.updateLayout(6, 2, () => {});
		const consumed = contained.handleMouse(wheelEvent(-3));
		assert.strictEqual(consumed?.handled, true);
		assert.strictEqual(consumed?.wheelDelta, undefined);
		assert.strictEqual(contained.scrollTop, 0);
	});

	it("ignores wheel events without a delta", () => {
		const view = new ScrollView(new Text(lines("a", 6), 0, 0));
		view.updateLayout(6, 2, () => {});
		assert.strictEqual(view.handleMouse(wheelEvent(0)), undefined);
		assert.strictEqual(view.scrollTop, 0);
	});
});
