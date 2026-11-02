import { describe, expect, it } from "vitest";
import { KEYBINDINGS, KeybindingsManager, useWindowsKeybindings } from "../src/core/keybindings.ts";

describe("Windows keybinding defaults", () => {
	it("uses Windows keybindings on native Windows", () => {
		expect(useWindowsKeybindings("win32", {})).toBe(true);
	});

	it("uses Windows keybindings in WSL without relying on Windows Terminal detection", () => {
		expect(useWindowsKeybindings("linux", { WSL_DISTRO_NAME: "Ubuntu" })).toBe(true);
		expect(useWindowsKeybindings("linux", { WSL_INTEROP: "/run/WSL/123_interop" })).toBe(true);
	});

	it("does not use Windows keybindings from WT_SESSION alone", () => {
		expect(useWindowsKeybindings("linux", { WT_SESSION: "session" })).toBe(false);
	});

	it("keeps non-Windows defaults on other platforms", () => {
		expect(useWindowsKeybindings("linux", {})).toBe(false);
		expect(useWindowsKeybindings("darwin", {})).toBe(false);
	});

	it("applies the detected defaults consistently", () => {
		const windowsKeybindings = useWindowsKeybindings();
		const nativeWindows = process.platform === "win32";

		expect(KEYBINDINGS["app.clipboard.pasteImage"].defaultKeys).toBe(windowsKeybindings ? "alt+v" : "ctrl+v");
		expect(KEYBINDINGS["tui.altScreen.search"].defaultKeys).toBe(windowsKeybindings ? "ctrl+f" : "ctrl+shift+f");
		expect(KEYBINDINGS["app.message.followUp"].defaultKeys).toBe(windowsKeybindings ? "ctrl+q" : "alt+enter");
		expect(KEYBINDINGS["app.model.cycleBackward"].defaultKeys).toBe(windowsKeybindings ? "alt+p" : "shift+ctrl+p");
		expect(KEYBINDINGS["tui.editor.undo"].defaultKeys).toBe(
			nativeWindows ? "ctrl+z" : windowsKeybindings ? "alt+z" : "ctrl+-",
		);
		expect(KEYBINDINGS["tui.altScreen.previousPrompt"].defaultKeys).toEqual(
			windowsKeybindings ? "ctrl+up" : ["ctrl+shift+up", "ctrl+up"],
		);
		expect(KEYBINDINGS["tui.altScreen.nextPrompt"].defaultKeys).toEqual(
			windowsKeybindings ? "ctrl+down" : ["ctrl+shift+down", "ctrl+down"],
		);
		expect(KEYBINDINGS["app.message.dequeue"].defaultKeys).toBe(windowsKeybindings ? "alt+q" : "alt+up");
		expect(KEYBINDINGS["app.focus.next"].defaultKeys).toBe("ctrl+alt+right");
		expect(KEYBINDINGS["app.focus.previous"].defaultKeys).toBe("ctrl+alt+left");
		expect(KEYBINDINGS["app.session.toggleSidebar"].defaultKeys).toBe("ctrl+shift+h");
	});

	it("keeps the focus shortcuts clear of the editor and tree defaults", () => {
		const keybindings = new KeybindingsManager();

		expect(keybindings.getKeys("app.focus.next")).toEqual(["ctrl+alt+right"]);
		expect(keybindings.getKeys("app.focus.previous")).toEqual(["ctrl+alt+left"]);

		// Word movement keeps its readline and arrow defaults.
		const wordLeft = keybindings.getKeys("tui.editor.cursorWordLeft");
		expect(wordLeft).toContain("alt+b");
		expect(wordLeft).toContain("alt+left");
		expect(wordLeft).toContain("ctrl+left");
		expect(wordLeft).not.toContain("ctrl+alt+left");
		expect(keybindings.getKeys("tui.editor.cursorWordRight")).toContain("ctrl+right");
		expect(keybindings.getKeys("app.tree.foldOrUp")).toContain("ctrl+left");
		expect(keybindings.getKeys("app.tree.unfoldOrDown")).toContain("ctrl+right");
	});
});
