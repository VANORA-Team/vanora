import assert from "node:assert/strict";
import { test } from "node:test";
import { ProcessTerminal, TuiMainScreen } from "../src/index.ts";

function createTui(): { tui: TuiMainScreen; triggerResize: () => void } {
	let onResize: (() => void) | undefined;
	const terminal = Object.create(ProcessTerminal.prototype) as ProcessTerminal;
	Object.defineProperty(terminal, "columns", { get: () => 80, configurable: true });
	Object.defineProperty(terminal, "rows", { get: () => 24, configurable: true });
	terminal.start = (onInput, handler) => {
		onResize = handler;
		void onInput;
	};
	terminal.stop = () => {};
	terminal.write = () => {};
	terminal.hideCursor = () => {};
	terminal.showCursor = () => {};
	const tui = new TuiMainScreen(terminal);
	return { tui, triggerResize: () => onResize?.() };
}

test("onResize listeners run on terminal resize and can be removed", () => {
	const { tui, triggerResize } = createTui();
	let calls = 0;
	const unsubscribe = tui.onResize(() => {
		calls++;
	});

	tui.start();
	triggerResize();
	assert.equal(calls, 1);

	triggerResize();
	assert.equal(calls, 2);

	unsubscribe();
	triggerResize();
	assert.equal(calls, 2);
});
