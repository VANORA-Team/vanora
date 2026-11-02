import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { MouseRegion } from "../src/components/mouse-region.ts";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import { VStack } from "../src/components/v-stack.ts";
import type { TuiMouseDispatchResult, TuiMouseEvent } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

/** Scroll view that reports the renderer's gesture cancellations and release timing. */
class ProbeScrollView extends ScrollView {
	cancelled = 0;
	onRelease?: () => void;

	override cancelMouseGesture(): void {
		this.cancelled++;
		super.cancelMouseGesture();
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const result = super.handleMouse(event);
		if (event.type === "release") this.onRelease?.();
		return result;
	}
}

function createTui(copied: string[] = []): { terminal: VirtualTerminal; tui: TuiAltScreen } {
	const terminal = new VirtualTerminal(20, 4);
	const tui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	return { terminal, tui };
}

describe("component selection capture routing", () => {
	it("dispatches only a first stationary click to nested content", async () => {
		const copied: string[] = [];
		const { terminal, tui } = createTui(copied);
		let clicks = 0;
		const nested = new MouseRegion(new Text("alpha beta", 0, 0), (event) => {
			if (event.type !== "click") return undefined;
			clicks++;
			return { handled: true };
		});
		const pane = new ProbeScrollView(nested);
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 1);
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 1);
			assert.deepEqual(copied, ["alpha", "alpha beta"]);
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<32;5;1M");
			terminal.sendInput("\x1b[<32;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 1);
		} finally {
			tui.stop();
		}
	});

	it("cancels capture when an overlay changes, including before it is rendered", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const pane = new ProbeScrollView(
			new MouseRegion(new Text("alpha beta", 0, 0), (event) => {
				if (event.type === "click") clicks++;
				return undefined;
			}),
		);
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			const events: string[] = [];
			const overlay = tui.showOverlay(
				new MouseRegion(new Text("overlay", 0, 0), (event) => {
					events.push(event.type);
					return { handled: true };
				}),
				{ row: 0, col: 0, width: 20 },
			);
			tui.renderNow();
			terminal.sendInput("\x1b[<32;3;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(pane.cancelled, 1);
			assert.equal(clicks, 0);
			assert.deepEqual(events, []);
			overlay.hide();
		} finally {
			tui.stop();
		}
	});

	it("does not turn an invalidated selection release into an ordinary click", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const pane = new ProbeScrollView(
			new MouseRegion(new Text("alpha beta", 0, 0), (event) => {
				if (event.type === "click") clicks++;
				return undefined;
			}),
		);
		pane.onRelease = () => {
			tui.showOverlay(new Text("overlay", 0, 0));
		};
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 0);
			assert.equal(pane.cancelled, 1);
		} finally {
			tui.stop();
		}
	});

	it("does not route a click to a replacement after the owner is unmounted", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const pane = new ProbeScrollView(new Text("alpha beta", 0, 0));
		const replacement = new MouseRegion(new Text("replacement", 0, 0), (event) => {
			if (event.type === "click") clicks++;
			return undefined;
		});
		const root = new VStack([pane]);
		tui.setLayoutRoot(root);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			root.removeChild(pane);
			root.addChild(replacement);
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(pane.cancelled, 1);
			assert.equal(clicks, 0);
		} finally {
			tui.stop();
		}
	});

	it("does not click a replacement child after layout changes", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const content = new VStack([new Text("alpha beta", 0, 0)]);
		const pane = new ProbeScrollView(content);
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			content.clear();
			content.addChild(
				new MouseRegion(new Text("replacement", 0, 0), (event) => {
					if (event.type === "click") clicks++;
					return undefined;
				}),
			);
			tui.renderNow();
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 0);
		} finally {
			tui.stop();
		}
	});

	it("keeps the scrollbar's ordinary capture instead of starting selection", async () => {
		const copied: string[] = [];
		const { terminal, tui } = createTui(copied);
		const pane = new ProbeScrollView(new Text(Array.from({ length: 30 }, (_, i) => `row ${i}`).join("\n"), 0, 0), {
			scrollbar: "always",
		});
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;20;1M");
			terminal.sendInput("\x1b[<32;20;4M");
			terminal.sendInput("\x1b[<0;20;4m");
			assert.ok(pane.scrollTop > 0);
			assert.equal(pane.textSelection?.range, undefined);
			assert.deepEqual(copied, []);
		} finally {
			tui.stop();
		}
	});

	it("opens an OSC 8 link only on the first stationary click", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const urls: string[] = [];
		const tui = new TuiAltScreen(terminal, undefined, undefined, { openUrl: (url) => urls.push(url) });
		const pane = new ProbeScrollView(new Text("\x1b]8;;https://example.com\x07alpha beta\x1b]8;;\x07", 0, 0));
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<32;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.deepEqual(urls, ["https://example.com"]);
		} finally {
			tui.stop();
		}
	});

	// Regression: a streaming document rebuilds between press and release, which bumped the root
	// revision and used to drop the click entirely.
	it("keeps a click when the pane content changes between press and release", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const label = new Text("alpha beta", 0, 0);
		const pane = new ProbeScrollView(
			new MouseRegion(label, (event) => {
				if (event.type === "click") clicks++;
				return undefined;
			}),
		);
		tui.setLayoutRoot(pane);
		tui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			label.setText("alpha gamma");
			tui.renderNow();
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 1);
		} finally {
			tui.stop();
		}
	});

	it("re-hits children of an overlay selection owner", async () => {
		const { terminal, tui } = createTui();
		let clicks = 0;
		const pane = new ProbeScrollView(
			new MouseRegion(new Text("alpha beta", 0, 0), (event) => {
				if (event.type === "click") clicks++;
				return undefined;
			}),
		);
		tui.start();
		try {
			tui.showOverlay(pane, { row: 0, col: 0, width: 20 });
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			assert.equal(clicks, 1);
		} finally {
			tui.stop();
		}
	});
});
