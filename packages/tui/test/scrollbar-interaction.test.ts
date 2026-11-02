import assert from "node:assert";
import { describe, it } from "node:test";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import type { TuiMouseEvent } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

function lines(count: number): string {
	return Array.from({ length: count }, (_, index) => `line ${index + 1}`).join("\n");
}

function mouseEvent(
	type: TuiMouseEvent["type"],
	x: number,
	y: number,
	extra: Partial<TuiMouseEvent> = {},
): TuiMouseEvent {
	return {
		type,
		button: "left",
		x,
		y,
		screenX: x,
		screenY: y,
		width: 10,
		height: 10,
		shift: false,
		alt: false,
		ctrl: false,
		...extra,
	};
}

describe("scrollbar interaction", () => {
	it("drags the thumb and scrolls by the expected amount", async () => {
		const terminal = new VirtualTerminal(10, 10);
		const tui = new TuiAltScreen(terminal);
		const scrollView = new ScrollView(new Text(lines(50), 0, 0), { scrollbar: "always" });
		tui.setLayoutRoot(scrollView);
		tui.start();
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 0);

		// The thumb covers rows 1-2, so a press there grabs it without jumping.
		terminal.sendInput("\x1b[<0;10;1M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 0);

		// Eight thumb offsets map onto 40 scroll positions: offset 3 is 15.
		terminal.sendInput("\x1b[<32;10;4M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 15);

		terminal.sendInput("\x1b[<0;10;4m");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 15);
		tui.stop();
	});

	it("ends the gesture on release so later drags are ignored", async () => {
		const terminal = new VirtualTerminal(10, 10);
		const tui = new TuiAltScreen(terminal);
		const scrollView = new ScrollView(new Text(lines(50), 0, 0), { scrollbar: "always" });
		tui.setLayoutRoot(scrollView);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;10;1M");
		terminal.sendInput("\x1b[<32;10;4M");
		terminal.sendInput("\x1b[<0;10;4m");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 15);

		terminal.sendInput("\x1b[<32;10;10M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 15);
		tui.stop();
	});

	it("jumps to the pressed track position", async () => {
		const terminal = new VirtualTerminal(10, 10);
		const tui = new TuiAltScreen(terminal);
		const scrollView = new ScrollView(new Text(lines(50), 0, 0), { scrollbar: "always" });
		tui.setLayoutRoot(scrollView);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;10;6M");
		await terminal.waitForRender();
		assert.strictEqual(scrollView.scrollTop, 20);
		tui.stop();
	});

	it("does not start a text selection for a scrollbar drag", async () => {
		const terminal = new VirtualTerminal(10, 10);
		const copied: string[] = [];
		const tui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const scrollView = new ScrollView(new Text(lines(50), 0, 0), { scrollbar: "always" });
		tui.setLayoutRoot(scrollView);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;10;6M");
		terminal.sendInput("\x1b[<32;10;9M");
		terminal.sendInput("\x1b[<0;10;9m");
		await terminal.waitForRender();

		assert.strictEqual(scrollView.scrollTop, 35);
		assert.strictEqual(tui.hasActiveSelection(), false);
		assert.deepStrictEqual(copied, []);
		tui.stop();
	});

	it("reveals an auto scrollbar only while the pointer is on the track", async () => {
		const view = new ScrollView(new Text(lines(40), 0, 0), { scrollbar: "auto", scrollbarHideDelayMs: 0 });
		view.updateLayout(40, 10, () => {});
		view.setLayoutRect({ x: 0, y: 0, width: 10, height: 10 });
		assert.strictEqual(view.isScrollbarVisible, false);

		view.setPointerCell({ x: 9, y: 2 });
		assert.strictEqual(view.isScrollbarVisible, true);
		assert.strictEqual(view.isScrollbarActive, true);

		view.setPointerCell({ x: 8, y: 2 });
		assert.strictEqual(view.isScrollbarActive, false);

		view.setPointerCell({ x: 9, y: 2 });
		view.setPointerCell(undefined);
		assert.strictEqual(view.isScrollbarActive, false);
	});

	it("keeps the scrollbar active for the duration of a drag", () => {
		const view = new ScrollView(new Text(lines(40), 0, 0), { scrollbar: "always" });
		view.updateLayout(40, 10, () => {});
		view.setLayoutRect({ x: 0, y: 0, width: 10, height: 10 });

		assert.strictEqual(view.handleMouse(mouseEvent("press", 9, 5))?.capture, true);
		assert.strictEqual(view.isScrollbarActive, true);

		// The pointer leaves the track mid-drag: the drag keeps the thumb active and scrolls on.
		view.setPointerCell({ x: 2, y: 5 });
		assert.strictEqual(view.isScrollbarActive, true);
		assert.strictEqual(view.handleMouse(mouseEvent("drag", 2, 9))?.handled, true);
		assert.strictEqual(view.scrollTop, 30);

		assert.strictEqual(view.handleMouse(mouseEvent("release", 2, 9))?.handled, true);
		view.setPointerCell({ x: 2, y: 9 });
		assert.strictEqual(view.isScrollbarActive, false);
	});

	it("does not drag the scrollbar for a press outside its column", () => {
		const view = new ScrollView(new Text(lines(40), 0, 0), { scrollbar: "always" });
		view.updateLayout(40, 10, () => {});
		view.setLayoutRect({ x: 0, y: 0, width: 10, height: 10 });

		// The press belongs to the view's own text selection, not to the scrollbar.
		assert.strictEqual(view.handleMouse(mouseEvent("press", 4, 5))?.selectionCapture, true);
		assert.strictEqual(view.isScrollbarActive, false);
		assert.strictEqual(view.scrollTop, 0);
	});

	it("ignores scrollbar presses before the view has a layout rectangle", () => {
		const view = new ScrollView(new Text(lines(40), 0, 0), { scrollbar: "always" });
		view.updateLayout(40, 10, () => {});

		assert.strictEqual(view.handleMouse(mouseEvent("press", 9, 5)), undefined);
		assert.strictEqual(view.scrollTop, 0);
	});
});
