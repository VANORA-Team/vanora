import assert from "node:assert/strict";
import { it } from "node:test";
import { Editor } from "../src/components/editor.ts";
import { Frame } from "../src/components/frame.ts";
import { CURSOR_MARKER } from "../src/tui.ts";
import { TuiAltScreen } from "../src/tui-alt-screen.ts";
import { stripTerminalSequences } from "../src/utils.ts";
import { defaultEditorTheme } from "./test-themes.ts";
import { VirtualTerminal } from "./virtual-terminal.ts";

it("renders an unbordered editor inside a frame without losing its cursor or mouse coordinates", async () => {
	const terminal = new VirtualTerminal(24, 6);
	const ui = new TuiAltScreen(terminal);
	const editor = new Editor(ui, defaultEditorTheme, { bordered: false });
	editor.setText("hello");
	ui.setFocus(editor);
	assert.equal(editor.render(22).length, 1);
	assert.ok(editor.render(22)[0]?.includes(CURSOR_MARKER));
	ui.setLayoutRoot(new Frame(editor));
	ui.start();
	try {
		await terminal.waitForRender();
		terminal.sendInput("\x1b[<0;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		terminal.sendInput("X");
		await terminal.waitForRender();
		assert.equal(editor.getText(), "heXllo");
		assert.equal(ui.getFocusedComponent(), editor);
		const lines = terminal.getViewport();
		assert.ok(lines[0]?.startsWith("┌"));
		assert.ok(lines[5]?.endsWith("┘"));
		assert.ok(lines[1]?.includes("heXllo"));
		editor.setBordered(true);
		assert.equal(editor.render(22).length, 3);
		assert.ok(stripTerminalSequences(editor.render(22)[0] ?? "").startsWith("─"));
	} finally {
		ui.stop();
	}
});
