import assert from "node:assert/strict";
import { test } from "node:test";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import type { TextSelectionState } from "../src/text-selection.ts";
import type { Component, VirtualDocument } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

class VirtualLines implements Component, VirtualDocument {
	readonly lines = ["alpha α界", "beta second", "gamma", "delta", "epsilon"];
	readonly requests: Array<[number, number]> = [];
	render(): string[] {
		throw new Error("virtual document must not be fully rendered");
	}
	invalidate(): void {}
	measureLines(): number {
		return this.lines.length;
	}
	renderLines(_width: number, start: number, end: number): string[] {
		this.requests.push([start, end]);
		return this.lines.slice(start, end);
	}
}

test("the implicit document selects and copies through its own scroll view", async () => {
	const terminal = new VirtualTerminal(30, 4);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copyOnSelect: false,
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	ui.addChild(new Text("alpha α界\nbeta second\ngamma\ndelta", 0, 0));
	ui.start();
	try {
		await terminal.waitForRender();
		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		const state = ui as unknown as { implicitScrollView: ScrollView; selection?: TextSelectionState };
		assert.equal(state.implicitScrollView.getSelectedText(), "alpha α界\nbeta");
		assert.equal(state.selection, undefined, "the renderer keeps no selection of its own");
		assert.equal(ui.hasActiveSelection(), true);
		assert.equal(await ui.copyActiveSelectionToClipboard(), true);
		assert.deepEqual(copied, ["alpha α界\nbeta"]);
	} finally {
		ui.stop({ preserveScreen: true });
	}
});

test("extends the selection for a pressed motion reported as move", () => {
	const view = new ScrollView(new Text("alpha\nbeta", 0, 0));
	view.updateLayout(2, 2, () => {});
	view.setLayoutRect({ x: 0, y: 0, width: 20, height: 2 });
	const mouse = (type: "press" | "move" | "release", x: number, y: number) => ({
		type,
		button: "left" as const,
		x,
		y,
		screenX: x,
		screenY: y,
		width: 20,
		height: 2,
		shift: false,
		alt: false,
		ctrl: false,
	});
	view.handleMouse(mouse("press", 0, 0));
	view.handleMouse(mouse("move", 2, 1));
	assert.equal(view.getSelectedText(), "alpha\nbet");
	view.handleMouse(mouse("release", 2, 1));
});

test("a component-owned virtual selection copies exact rows without renderer state", async () => {
	const terminal = new VirtualTerminal(30, 4);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	const document = new VirtualLines();
	const view = new ScrollView(document, {});
	ui.setLayoutRoot(view);
	ui.start();
	try {
		await terminal.waitForRender();
		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		assert.equal(view.getSelectedText(), "alpha α界\nbeta");
		assert.deepEqual(copied, ["alpha α界\nbeta"]);
		assert.equal((ui as unknown as { selection?: TextSelectionState }).selection, undefined);
		assert.equal(ui.hasActiveSelection(), true);
		assert.ok(document.requests.some(([start, end]) => start === 1 && end === 2));
	} finally {
		ui.stop({ preserveScreen: true });
	}
});
