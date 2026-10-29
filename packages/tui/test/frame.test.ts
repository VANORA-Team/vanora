import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { Frame } from "../src/components/frame.ts";
import { Input } from "../src/components/input.ts";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import { VStack } from "../src/components/v-stack.ts";
import { getLayoutBoxesAt, getScrollViewBox, renderLayoutFrame } from "../src/layout.ts";
import { type Component, CURSOR_MARKER, type TuiMouseEvent } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { stripTerminalSequences, visibleWidth } from "../src/utils.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

const render = (component: Component, width: number, height: number) =>
	renderLayoutFrame(component, width, height, () => {});
const visible = (lines: string[]) => lines.map(stripTerminalSequences);

describe("Frame", () => {
	it("stretches all four borders to the allocated rectangle, including empty rows", () => {
		const frame = render(new Frame(new Text("text", 0, 0), { title: "Chat" }), 12, 6);
		assert.deepEqual(visible(frame.lines), [
			"┌ Chat ────┐",
			"│text      │",
			"│          │",
			"│          │",
			"│          │",
			"└──────────┘",
		]);
		assert.deepEqual(frame.root.children[0]?.rect, { x: 1, y: 1, width: 10, height: 4 });
	});

	it("keeps a scroll viewport inside its border and scrolls only the content", () => {
		const scroll = new ScrollView(new Text("one\ntwo\nthree\nfour\nfive", 0, 0), { follow: "end" });
		const frame = new Frame(scroll);
		const first = render(frame, 9, 5);
		assert.equal(first.primaryScrollView, scroll);
		assert.deepEqual(visible(first.lines), ["┌───────┐", "│three  │", "│four   │", "│five   │", "└───────┘"]);
		assert.deepEqual(getScrollViewBox(first, scroll)?.rect, { x: 1, y: 1, width: 7, height: 3 });
		scroll.scrollToStart();
		assert.deepEqual(visible(render(frame, 9, 5).lines), [
			"┌───────┐",
			"│one    │",
			"│two    │",
			"│three  │",
			"└───────┘",
		]);
	});

	it("reserves only the requested edges", () => {
		const frame = render(new Frame(new Text("body", 0, 0), { edges: { top: false, left: false } }), 8, 4);
		assert.deepEqual(visible(frame.lines), ["body   │", "       │", "       │", "───────┘"]);
		assert.deepEqual(frame.root.children[0]?.rect, { x: 0, y: 0, width: 7, height: 3 });
	});

	it("truncates a colored, wide-character title without changing the frame width", () => {
		const frame = new Frame(new Text("", 0, 0), {
			title: "很长的会话标题",
			borderStyle: (text) => `\x1b[35m${text}\x1b[0m`,
		});
		for (const width of [1, 2, 3, 7, 20]) {
			for (const height of [1, 2, 3]) {
				const rendered = render(frame, width, height);
				assert.equal(rendered.lines.length, height);
				assert.ok(rendered.lines.every((line) => visibleWidth(line) <= width));
			}
		}
	});

	it("preserves the child cursor marker when content is taller than the available space", () => {
		const content: Component = {
			render: () => ["first", "second", `${CURSOR_MARKER}cursor`, "last"],
			invalidate: () => {},
		};
		const frame = render(new Frame(content), 10, 4);
		assert.ok(frame.lines[2]?.includes(CURSOR_MARKER));
		assert.equal(stripTerminalSequences(frame.lines[3] ?? ""), "└────────┘");
	});

	it("retains content clipping when the frame itself is inside a scrolling container", () => {
		const inner = new Frame(new ScrollView(new Text("one\ntwo\nthree\nfour", 0, 0), { follow: "end" }));
		const outer = new ScrollView(new VStack([{ component: inner, basis: 5 }, new Text("tail", 0, 0)]));
		render(outer, 9, 4);
		outer.scrollBy(2);
		assert.deepEqual(visible(render(outer, 9, 4).lines), ["│three  │", "│four   │", "└───────┘", "tail     "]);
	});

	it("routes clicks using content-relative coordinates and ignores the border", () => {
		let click: TuiMouseEvent | undefined;
		const content: Component = {
			render: () => ["click"],
			invalidate: () => {},
			handleMouse: (event) => {
				click = event;
				return { handled: true, focus: true };
			},
		};
		const frame = new Frame(content);
		const layout = render(frame, 10, 6);
		assert.equal(getLayoutBoxesAt(layout, 2, 2)[0]?.component, content);
		assert.equal(getLayoutBoxesAt(layout, 0, 2)[0]?.component, frame);
		const event: TuiMouseEvent = {
			type: "click",
			button: "left",
			x: 2,
			y: 2,
			screenX: 2,
			screenY: 2,
			width: 10,
			height: 6,
			shift: false,
			alt: false,
			ctrl: false,
		};
		assert.equal(frame.handleMouse(event)?.target.component, content);
		assert.equal(click?.x, 1);
		assert.equal(click?.y, 1);
		assert.equal(click?.width, 8);
		assert.equal(click?.height, 4);
		assert.equal(frame.handleMouse({ ...event, x: 0 }), undefined);
	});

	it("focuses a framed input through terminal mouse dispatch and positions its cursor correctly", async () => {
		const terminal = new VirtualTerminal(20, 6);
		const ui = new TuiAltScreen(terminal);
		const input = new Input();
		input.setValue("hello");
		ui.setLayoutRoot(new Frame(input));
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;6;2M");
			terminal.sendInput("\x1b[<0;6;2m");
			terminal.sendInput("X");
			await terminal.waitForRender();
			assert.equal(ui.getFocusedComponent(), input);
			assert.equal(input.getValue(), "heXllo");
			assert.ok(terminal.getViewport()[0]?.startsWith("┌"));
			assert.ok(terminal.getViewport()[5]?.endsWith("┘"));
		} finally {
			ui.stop();
		}
	});

	it("includes borders when measuring natural height outside fullscreen layout", () => {
		const frame = new Frame(new Text("first\nsecond", 0, 0));
		assert.deepEqual(visible(frame.render(10)), ["┌────────┐", "│first   │", "│second  │", "└────────┘"]);
	});
});
