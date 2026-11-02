import assert from "node:assert";
import { describe, it } from "node:test";
import { Box } from "../src/components/box.ts";
import { Frame } from "../src/components/frame.ts";
import { ScrollView } from "../src/components/scroll-view.ts";
import { Text } from "../src/components/text.ts";
import { VStack } from "../src/components/v-stack.ts";
import type { Component } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

class FocusTarget implements Component {
	focusable = true;
	focused = false;
	focusOrder: number | undefined;
	readonly name: string;

	constructor(name: string, focusOrder?: number) {
		this.name = name;
		this.focusOrder = focusOrder;
	}

	render(): string[] {
		return [this.name];
	}

	invalidate(): void {}

	handleInput(): void {}
}

function focusedName(tui: TuiAltScreen): string | undefined {
	return (tui.getFocusedComponent() as FocusTarget | null)?.name;
}

describe("focus traversal", () => {
	it("orders by focusOrder, puts missing values last, and breaks ties by tree order", () => {
		const tui = new TuiAltScreen(new VirtualTerminal(20, 4));
		const late = new FocusTarget("late", 20);
		const first = new FocusTarget("first", 10);
		const unordered = new FocusTarget("unordered");
		const third = new FocusTarget("third", 30);
		const second = new FocusTarget("second", 10);
		tui.addChild(late);
		tui.addChild(first);
		tui.addChild(unordered);
		tui.addChild(third);
		tui.addChild(second);

		const visited: Array<string | undefined> = [];
		for (let step = 0; step < 6; step++) {
			tui.focusNext();
			visited.push(focusedName(tui));
		}
		assert.deepStrictEqual(visited, ["first", "second", "late", "third", "unordered", "first"]);

		tui.focusPrevious();
		assert.strictEqual(focusedName(tui), "unordered");
		tui.focusPrevious();
		assert.strictEqual(focusedName(tui), "third");
	});

	it("descends into containers in tree order", () => {
		const tui = new TuiAltScreen(new VirtualTerminal(20, 4));
		const outer = new FocusTarget("outer", 1);
		const nested = new FocusTarget("nested", 2);
		const deep = new FocusTarget("deep", 3);
		const box = new Box(0, 0);
		const inner = new Box(0, 0);
		inner.addChild(nested);
		inner.addChild(deep);
		box.addChild(outer);
		box.addChild(inner);
		tui.addChild(box);

		tui.focusNext();
		assert.strictEqual(focusedName(tui), "outer");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "nested");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "deep");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "outer");
	});

	it("skips non-focusable and currently invisible components", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const top = new FocusTarget("top", 1);
		const hidden = new Box(0, 0);
		hidden.addChild(new FocusTarget("hidden", 2));
		const bottom = new FocusTarget("bottom", 3);
		tui.setLayoutRoot(
			new VStack([
				{ component: top, basis: 1 },
				{ component: hidden, basis: 1, visible: () => false },
				{ component: new Text("plain", 0, 0), basis: 1 },
				{ component: bottom, basis: 1 },
			]),
		);
		tui.start();
		await terminal.waitForRender();

		tui.focusNext();
		assert.strictEqual(focusedName(tui), "top");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "bottom");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "top");
		tui.focusPrevious();
		assert.strictEqual(focusedName(tui), "bottom");
		tui.stop();
	});

	it("reaches focusable children of a laid-out container", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const outer = new FocusTarget("outer", 1);
		const inner = new FocusTarget("inner", 2);
		const box = new Box(0, 0);
		box.addChild(inner);
		tui.setLayoutRoot(
			new VStack([
				{ component: outer, basis: 1 },
				{ component: box, basis: 1 },
			]),
		);
		tui.start();
		await terminal.waitForRender();

		tui.focusNext();
		assert.strictEqual(focusedName(tui), "outer");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "inner");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "outer");
		tui.stop();
	});

	it("skips focusable components scrolled out of a scroll viewport", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const tui = new TuiAltScreen(terminal);
		const head = new FocusTarget("head", 1);
		const tail = new FocusTarget("tail", 2);
		tui.setLayoutRoot(
			new ScrollView(
				new VStack([
					{ component: head, basis: 1 },
					{ component: new Text(Array.from({ length: 12 }, () => "body").join("\n"), 0, 0), basis: 12 },
					{ component: tail, basis: 1 },
				]),
				{ follow: "end" },
			),
		);
		tui.start();
		await terminal.waitForRender();

		tui.focusNext();
		assert.strictEqual(focusedName(tui), "tail");
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "tail");

		tui.scrollToTop();
		await terminal.waitForRender();
		tui.focusNext();
		assert.strictEqual(focusedName(tui), "head");
		tui.stop();
	});

	it("advances past a pane when one of its nested editor components holds focus", () => {
		const tui = new TuiAltScreen(new VirtualTerminal(30, 8));
		const editor = new Text("editor", 0, 0);
		const editorSlot = new Box(0, 0);
		editorSlot.addChild(editor);
		const input = Object.assign(new Frame(new VStack([editorSlot])), { focusable: true, focusOrder: 0 });
		const panel = new FocusTarget("panel", 1);
		const chat = new FocusTarget("chat", 2);
		tui.setLayoutRoot(new VStack([input, panel, chat]));

		tui.setFocus(editor);
		tui.focusNext();
		assert.strictEqual(tui.getFocusedComponent(), panel);
		tui.setFocus(editor);
		tui.focusPrevious();
		assert.strictEqual(tui.getFocusedComponent(), chat);
	});

	it("keeps a single focusable component focused", () => {
		const tui = new TuiAltScreen(new VirtualTerminal(20, 4));
		const only = new FocusTarget("only");
		tui.addChild(new Text("plain", 0, 0));
		tui.addChild(only);

		tui.focusNext();
		assert.strictEqual(tui.getFocusedComponent(), only);
		tui.focusNext();
		assert.strictEqual(tui.getFocusedComponent(), only);
		tui.focusPrevious();
		assert.strictEqual(tui.getFocusedComponent(), only);
	});

	it("does nothing without focusable components", () => {
		const tui = new TuiAltScreen(new VirtualTerminal(20, 4));
		tui.addChild(new Text("plain", 0, 0));

		tui.focusNext();
		assert.strictEqual(tui.getFocusedComponent(), null);
		tui.focusPrevious();
		assert.strictEqual(tui.getFocusedComponent(), null);
	});
});
