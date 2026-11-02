import assert from "node:assert";
import { describe, it } from "node:test";
import { Text } from "../src/components/text.ts";
import type { Component, TuiMouseEvent, TuiMouseEventResult } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

/** Records the mouse events it receives and answers the press with a fixed result. */
class MouseProbe implements Component {
	readonly events: string[] = [];
	readonly clicks: number[] = [];
	private readonly child: Component;
	private readonly pressResult: TuiMouseEventResult;

	constructor(child: Component, pressResult: TuiMouseEventResult) {
		this.child = child;
		this.pressResult = pressResult;
	}

	render(width: number): string[] {
		return this.child.render(width);
	}

	invalidate(): void {
		this.child.invalidate();
	}

	handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		this.events.push(event.type);
		if (event.type === "click") this.clicks.push(event.clickCount ?? 0);
		// Handled on every event, so a regression that keeps dispatching drag/release to this
		// component would swallow the pane's selection.
		return event.type === "press" ? this.pressResult : { handled: true };
	}
}

function createTui(): { terminal: VirtualTerminal; tui: TuiAltScreen; copied: string[] } {
	const terminal = new VirtualTerminal(20, 4);
	const copied: string[] = [];
	const tui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	return { terminal, tui, copied };
}

function implicitSelection(tui: TuiAltScreen): string | undefined {
	return (
		tui as unknown as { implicitScrollView: { getSelectedText(): string | undefined } }
	).implicitScrollView.getSelectedText();
}

describe("mouse gesture ownership", () => {
	it("lets the pane own a press that only asks for focus", async () => {
		const { terminal, tui, copied } = createTui();
		const probe = new MouseProbe(new Text("alpha\nbeta\ngamma\ndelta", 0, 0), { focus: true });
		tui.addChild(probe);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		assert.deepStrictEqual(probe.events, ["press"]);
		assert.strictEqual(probe.clicks.length, 0);
		assert.strictEqual(tui.getFocusedComponent(), probe);
		assert.deepStrictEqual(copied, ["alpha\nbeta"]);
		assert.strictEqual(implicitSelection(tui), "alpha\nbeta");
		tui.stop();
	});

	it("lets the pane own a press that is only handled", async () => {
		const { terminal, tui, copied } = createTui();
		const probe = new MouseProbe(new Text("alpha\nbeta\ngamma\ndelta", 0, 0), { handled: true });
		tui.addChild(probe);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		assert.deepStrictEqual(probe.events, ["press"]);
		assert.deepStrictEqual(copied, ["alpha\nbeta"]);
		tui.stop();
	});

	// Regression: handing an observed press to the pane used to reset the control's click count.
	it("keeps consecutive click counts for a control whose press the pane only observes", async () => {
		const { terminal, tui, copied } = createTui();
		const probe = new MouseProbe(new Text("alpha beta", 0, 0), { handled: true });
		tui.addChild(probe);
		tui.start();
		try {
			await terminal.waitForRender();
			for (let index = 0; index < 3; index++) {
				terminal.sendInput("\x1b[<0;2;1M");
				terminal.sendInput("\x1b[<0;2;1m");
			}
			// The control keeps counting its own clicks while the pane observes the gesture.
			assert.deepStrictEqual(probe.clicks, [1, 2, 3]);
			assert.deepStrictEqual(probe.events, ["press", "click", "press", "click", "press", "click"]);
			// A handled click drops the word the pane selected beside it, like the old renderer did.
			assert.strictEqual(implicitSelection(tui), undefined);
			assert.deepStrictEqual(copied, []);

			// A drag still belongs to the pane: the control sees no drag and no click.
			terminal.sendInput("\x1b[<0;1;1M");
			terminal.sendInput("\x1b[<32;6;1M");
			terminal.sendInput("\x1b[<0;6;1m");
			assert.strictEqual(implicitSelection(tui), "alpha");
			assert.deepStrictEqual(copied, ["alpha"]);
			assert.deepStrictEqual(probe.events, ["press", "click", "press", "click", "press", "click", "press"]);
		} finally {
			tui.stop();
		}
	});

	it("keeps ordinary capture click behavior for a stationary drag report", async () => {
		const { terminal, tui } = createTui();
		const probe = new MouseProbe(new Text("alpha", 0, 0), { capture: true });
		tui.addChild(probe);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;1;1M");
			terminal.sendInput("\x1b[<32;1;1M");
			terminal.sendInput("\x1b[<0;1;1m");
			assert.deepStrictEqual(probe.events, ["press", "drag", "release", "click"]);
			assert.deepStrictEqual(probe.clicks, [1]);
		} finally {
			tui.stop();
		}
	});

	it("gives a capturing component the press, drag, and release gesture", async () => {
		const { terminal, tui, copied } = createTui();
		const probe = new MouseProbe(new Text("alpha\nbeta\ngamma\ndelta", 0, 0), {
			handled: true,
			capture: true,
			focus: true,
		});
		tui.addChild(probe);
		tui.start();
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		assert.deepStrictEqual(probe.events, ["press", "drag", "release"]);
		assert.strictEqual(tui.getFocusedComponent(), probe);
		assert.strictEqual(tui.hasActiveSelection(), false);
		assert.deepStrictEqual(copied, []);
		tui.stop();
	});
});
