import {
	type Component,
	Container,
	CURSOR_MARKER,
	getKeybindings,
	MouseRegion,
	setKeybindings,
	stripTerminalSequences,
	Text,
	TuiAltScreen,
	type TuiMouseEvent,
	type VirtualDocument,
	VirtualStack,
	VStack,
	visibleWidth,
} from "vanora/tui";
import { afterEach, describe, expect, test, vi } from "vitest";
import { type LayoutBox, renderLayoutFrame } from "../../tui/src/layout.ts";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { setLocale, t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { createChatViewport, DEFAULT_SIDEBAR_WIDTH } from "../src/modes/interactive/chat-viewport.ts";
import { CustomEditor } from "../src/modes/interactive/components/custom-editor.ts";
import { PromptInput } from "../src/modes/interactive/components/prompt-input.ts";
import { TranscriptHost } from "../src/modes/interactive/components/transcript-host.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { getEditorTheme, initTheme } from "../src/modes/interactive/theme/theme.ts";
import * as clipboard from "../src/utils/clipboard.ts";

function baseViewport(overrides: Partial<Parameters<typeof createChatViewport>[0]> = {}) {
	return createChatViewport({
		document: new Text("message", 0, 0),
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("input", 0, 0),
		footer: new Text("model", 0, 0),
		...overrides,
	});
}

function findBox(box: LayoutBox, component: Component): LayoutBox | undefined {
	if (box.component === component) return box;
	for (const child of box.children) {
		const found = findBox(child, component);
		if (found) return found;
	}
	return undefined;
}

const render = (root: Component, width = 120, height = 24) => renderLayoutFrame(root, width, height, () => {});

function longDocument(lines = 40): Text {
	return new Text(Array.from({ length: lines }, (_, index) => `message-${index}`).join("\n"), 0, 0);
}

function transcriptRows(viewport: ReturnType<typeof baseViewport>): {
	root: LayoutBox;
	firstRow: number;
	lastRow: number;
	width: number;
	transcriptX: number;
} {
	const layout = render(viewport.root);
	const box = findBox(layout.root, viewport.transcript);
	if (!box) throw new Error("transcript box not found");
	return {
		root: layout.root,
		firstRow: box.rect.y,
		lastRow: box.rect.y + box.rect.height - 1,
		width: box.rect.width,
		transcriptX: box.rect.x,
	};
}

function clickEvent(x: number, y: number): TuiMouseEvent {
	return {
		type: "click",
		button: "left",
		x,
		y,
		screenX: x,
		screenY: y,
		width: 80,
		height: 10,
		shift: false,
		alt: false,
		ctrl: false,
	};
}

const previousKeybindings = getKeybindings();
afterEach(() => {
	setKeybindings(previousKeybindings);
});

/** Transcript document that reports its height and renders row ranges, like the live transcript host. */
class VirtualText implements Component, VirtualDocument {
	private text: Text;
	private version = 0;

	constructor(lines: readonly string[]) {
		this.text = new Text(lines.join("\n"), 0, 0);
	}

	/** Content version, bumped on every change like the live transcript host does. */
	get revision(): number {
		return this.version;
	}

	setLines(lines: readonly string[]): void {
		this.text = new Text(lines.join("\n"), 0, 0);
		this.version += 1;
	}

	render(width: number): string[] {
		return this.text.render(width);
	}

	invalidate(): void {
		this.text.invalidate();
	}

	measureLines(width: number): number {
		return this.text.render(width).length;
	}

	renderLines(width: number, start: number, end: number): string[] {
		return this.text.render(width).slice(start, end);
	}
}

/** Every selection belongs to a pane; the renderer keeps none of its own. */
function rendererSelection(ui: TuiAltScreen): unknown {
	return (ui as unknown as { selection?: unknown }).selection;
}

describe("chat viewport selection wiring", () => {
	test("omits message sender bars when copying transcript rows", async () => {
		const terminal = new VirtualTerminal(60, 12);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const viewport = baseViewport({
			document: new VirtualText(["▌ hello", "▌", "▌ Hello. What would you like to work on?"]),
			scrollbar: "hidden",
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			// Start at the first content cell; the sender bar must stay outside the selection.
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;55;4M");
			terminal.sendInput("\x1b[<0;55;4m");
			expect(viewport.transcript.selection.selectedText).toBe("hello\n\nHello. What would you like to work on?");
			expect(copied).toEqual(["hello\n\nHello. What would you like to work on?"]);
		} finally {
			ui.stop();
		}
	});

	test("copies undecorated virtual rows across lines and clamps a drag into the sidebar", async () => {
		const terminal = new VirtualTerminal(60, 12);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const document = new VirtualText(["alpha 中文", "beta emoji 😀", "gamma"]);
		const viewport = baseViewport({
			document,
			sidebar: new Text("sidebar must not be copied", 0, 0),
			sidebarWidth: 20,
			scrollbar: "hidden",
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			viewport.search.open();
			viewport.search.setQuery("alpha");
			ui.renderNow();
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;55;3M");
			terminal.sendInput("\x1b[<0;55;3m");
			expect(viewport.transcript.selection.selectedText).toBe("alpha 中文\nbeta emoji 😀");
			expect(copied).toEqual(["alpha 中文\nbeta emoji 😀"]);
			await terminal.waitForRender();
			expect(ui.getScreenLines().join("\n")).toContain("\x1b[7m");
			expect(rendererSelection(ui)).toBeUndefined();
		} finally {
			ui.stop();
		}
	});

	test("routes a single click through the real virtual transcript host to nested messages", async () => {
		const terminal = new VirtualTerminal(40, 10);
		const ui = new TuiAltScreen(terminal);
		let clicks = 0;
		const messages = new VirtualStack();
		messages.addChild(
			new MouseRegion(new Text("alpha beta", 0, 0), (event) => {
				if (event.type === "click") clicks++;
				return undefined;
			}),
		);
		const viewport = baseViewport({ document: new TranscriptHost(messages), scrollbar: "hidden" });
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<0;2;2m");
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<0;2;2m");
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;5;2M");
			terminal.sendInput("\x1b[<0;5;2m");
			expect(clicks).toBe(1);
		} finally {
			ui.stop();
		}
	});

	test("opens OSC 8 only on the first click and copies word and line on double and triple click", async () => {
		const terminal = new VirtualTerminal(40, 10);
		const urls: string[] = [];
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			openUrl: (url) => urls.push(url),
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const viewport = baseViewport({
			document: new VirtualText(["\x1b]8;;https://example.com\x07alpha beta\x1b]8;;\x07"]),
			scrollbar: "hidden",
			copySelection: (text) => ui.copyTextToClipboard(text),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			for (let i = 0; i < 3; i++) {
				terminal.sendInput("\x1b[<0;2;2M");
				terminal.sendInput("\x1b[<0;2;2m");
			}
			expect(urls).toEqual(["https://example.com"]);
			expect(copied).toEqual(["alpha", "alpha beta"]);
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;5;2M");
			terminal.sendInput("\x1b[<0;5;2m");
			expect(urls).toEqual(["https://example.com"]);
		} finally {
			ui.stop();
		}
	});

	test("honors copyOnSelect for a real virtual transcript gesture", async () => {
		const terminal = new VirtualTerminal(40, 10);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copyOnSelect: false,
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const viewport = baseViewport({
			document: new VirtualText(["alpha", "beta"]),
			scrollbar: "hidden",
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;5;3M");
			terminal.sendInput("\x1b[<0;5;3m");
			expect(viewport.transcript.selection.selectedText).toBe("alpha\nbeta");
			expect(copied).toEqual([]);
		} finally {
			ui.stop();
		}
	});

	test("stops an edge drag immediately when an ancestor is removed", async () => {
		const terminal = new VirtualTerminal(40, 10);
		const ui = new TuiAltScreen(terminal);
		const viewport = baseViewport({
			document: new VirtualText(Array.from({ length: 60 }, (_, i) => `line ${i}`)),
			scrollbar: "hidden",
			jumpToLatestLabel: () => "latest",
		});
		const root = new VStack([{ component: viewport.root, basis: 0, grow: 1 }]);
		ui.setLayoutRoot(root);
		ui.start();
		try {
			await terminal.waitForRender();
			viewport.transcript.scrollToStart();
			ui.renderNow();
			const layout = render(root, 40, 10);
			const box = findBox(layout.root, viewport.transcript)!;
			const y = box.rect.y + box.rect.height;
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput(`\x1b[<32;2;${y}M`);
			await new Promise((resolve) => setTimeout(resolve, 80));
			expect(viewport.transcript.scrollTop).toBeGreaterThan(0);
			root.removeChild(viewport.root);
			const atRemoval = viewport.transcript.scrollTop;
			await new Promise((resolve) => setTimeout(resolve, 130));
			expect(viewport.transcript.scrollTop).toBe(atRemoval);
		} finally {
			ui.stop();
		}
	});
});

describe("input selection wiring", () => {
	test("auto-scrolls an editor edge drag and copies the actual logical rows", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(40, 10);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const editor = new CustomEditor(ui, getEditorTheme(), new KeybindingsManager(), { bordered: false });
		editor.setText(Array.from({ length: 12 }, (_, i) => `line${String(i).padStart(2, "0")}`).join("\n"));
		editor.setTextSelectionServices({
			copy: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => true,
		});
		ui.setLayoutRoot(editor);
		ui.setFocus(editor);
		ui.start();
		try {
			await terminal.waitForRender();
			const before = stripTerminalSequences(ui.getScreenLines()[0] ?? "").trim();
			const anchor = stripTerminalSequences(ui.getScreenLines()[2] ?? "").trim();
			terminal.sendInput("\x1b[<0;1;3M");
			terminal.sendInput("\x1b[<32;1;1M");
			await new Promise((resolve) => setTimeout(resolve, 130));
			ui.renderNow();
			const top = stripTerminalSequences(ui.getScreenLines()[0] ?? "").trim();
			expect(top).not.toBe(before);
			const start = Number(top.slice(4));
			const end = Number(anchor.slice(4));
			const expected = [
				...Array.from({ length: end - start }, (_, i) => `line${String(start + i).padStart(2, "0")}`),
				"l",
			].join("\n");
			terminal.sendInput("\x1b[<0;1;1m");
			expect(editor.getSelectedText()).toBe(expected);
			expect(copied).toEqual([expected]);
			await new Promise((resolve) => setTimeout(resolve, 120));
			ui.renderNow();
			expect(stripTerminalSequences(ui.getScreenLines()[0] ?? "").match(/^line\d+/)?.[0]).toBe(top);
			terminal.sendInput("\x1b[<0;1;1M");
			terminal.sendInput("\x1b[<0;1;1m");
			ui.renderNow();
			const beforeDown = Number(stripTerminalSequences(ui.getScreenLines()[0] ?? "").slice(4, 6));
			terminal.sendInput("\x1b[<0;1;2M");
			terminal.sendInput("\x1b[<32;1;5M");
			await new Promise((resolve) => setTimeout(resolve, 130));
			ui.renderNow();
			const afterDown = Number(stripTerminalSequences(ui.getScreenLines()[0] ?? "").slice(4, 6));
			expect(afterDown).toBeGreaterThan(beforeDown);
			terminal.sendInput("\x1b[<0;1;5m");
		} finally {
			ui.stop();
		}
	});

	test.each(["focus-loss", "focus-change", "unmount"])(
		"stops editor auto-scroll immediately on %s",
		async (reason) => {
			initTheme("dark");
			const terminal = new VirtualTerminal(40, 10);
			const ui = new TuiAltScreen(terminal);
			const editor = new CustomEditor(ui, getEditorTheme(), new KeybindingsManager(), { bordered: false });
			editor.setText(Array.from({ length: 12 }, (_, i) => `line${String(i).padStart(2, "0")}`).join("\n"));
			editor.setTextSelectionServices({ copy: async () => true, copyOnSelect: () => false });
			const root = new VStack([{ component: editor, basis: 0, grow: 1 }]);
			ui.setLayoutRoot(root);
			ui.setFocus(editor);
			ui.start();
			try {
				await terminal.waitForRender();
				terminal.sendInput("\x1b[<0;1;3M");
				terminal.sendInput("\x1b[<32;1;1M");
				await new Promise((resolve) => setTimeout(resolve, 70));
				if (reason === "focus-loss") terminal.sendInput("\x1b[O");
				else if (reason === "focus-change") ui.setFocus(new Text("other", 0, 0));
				else root.removeChild(editor);
				const after = stripTerminalSequences(editor.render(40)[0] ?? "");
				await new Promise((resolve) => setTimeout(resolve, 120));
				expect(stripTerminalSequences(editor.render(40)[0] ?? "")).toBe(after);
			} finally {
				ui.stop();
			}
		},
	);
	test("selects status and footer content without renderer-owned selection", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(50, 14);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const editor = new Text("input", 0, 0);
		const viewport = baseViewport({
			status: new Text("status value", 0, 0),
			footer: new Text("footer value", 0, 0),
			editor,
			requestRender: () => ui.requestRender(),
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
			onFocusEditor: () => ui.setFocus(editor),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			const screen = terminal.getViewport();
			for (const word of ["status", "footer"]) {
				const row = screen.findIndex((line) => line.includes(word));
				const x = screen[row]!.indexOf(word) + 1;
				terminal.sendInput(`\x1b[<0;${x};${row + 1}M`);
				terminal.sendInput(`\x1b[<32;${x + word.length - 1};${row + 1}M`);
				terminal.sendInput(`\x1b[<0;${x + word.length - 1};${row + 1}m`);
				expect(viewport.inputPane.selection.selectedText).toBe(word);
				expect(rendererSelection(ui)).toBeUndefined();
				await terminal.waitForRender();
			}
			expect(copied).toEqual(["status", "footer"]);
			expect(ui.getFocusedComponent()).toBe(editor);
			const inputTop = screen.findIndex((line) => line.includes(" Input "));
			terminal.sendInput(`\x1b[<0;2;${inputTop + 1}M`);
			terminal.sendInput(`\x1b[<0;2;${inputTop + 1}m`);
			expect(ui.getFocusedComponent()).toBe(editor);
			expect(rendererSelection(ui)).toBeUndefined();
			const titleX = screen[inputTop]!.indexOf("Input") + 1;
			terminal.sendInput(`\x1b[<0;${titleX};${inputTop + 1}M`);
			terminal.sendInput(`\x1b[<32;${titleX + 4};${inputTop + 1}M`);
			terminal.sendInput(`\x1b[<0;${titleX + 4};${inputTop + 1}m`);
			expect(viewport.inputPane.selection.selectedText).toBe("Input");
			expect(copied).toEqual(["status", "footer", "Input"]);
			expect(rendererSelection(ui)).toBeUndefined();
			const statusRow = screen.findIndex((line) => line.includes("status value"));
			terminal.sendInput(`\x1b[<0;2;${statusRow + 1}M`);
			terminal.sendInput("\x1b[<32;2;1M");
			terminal.sendInput("\x1b[<0;2;1m");
			expect(viewport.inputPane.selection.selectedText).not.toContain("message");
			expect(rendererSelection(ui)).toBeUndefined();
		} finally {
			ui.stop();
		}
	});

	test("selects a custom editor that handles press without implementing selection", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(50, 14);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		let clicks = 0;
		let value = "custom α界 text";
		const custom = {
			focused: false,
			render: () => [value],
			invalidate: () => {},
			getText: () => value,
			setText: (text: string) => {
				value = text;
			},
			handleInput: (data: string) => {
				value += data;
			},
			handleMouse: (event: TuiMouseEvent) => {
				if (event.type === "click") clicks++;
				return { handled: true, focus: true };
			},
		};
		const container = new Container();
		container.addChild(custom);
		const viewport = baseViewport({
			editor: container,
			requestRender: () => ui.requestRender(),
			copySelection: (text) => ui.copyTextToClipboard(text),
			onFocusEditor: () => ui.setFocus(custom),
			isEditorFocused: () => custom.focused,
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			const screen = terminal.getViewport();
			const row = screen.findIndex((line) => line.includes("custom α界"));
			const x = screen[row]!.indexOf("custom") + 1;
			terminal.sendInput(`\x1b[<0;${x};${row + 1}M`);
			terminal.sendInput(`\x1b[<32;${x + 8};${row + 1}M`);
			terminal.sendInput(`\x1b[<0;${x + 8};${row + 1}m`);
			expect(copied).toEqual(["custom α界"]);
			expect(rendererSelection(ui)).toBeUndefined();
			terminal.sendInput(`\x1b[<0;${x};${row + 1}M`);
			terminal.sendInput(`\x1b[<0;${x};${row + 1}m`);
			expect(clicks).toBe(1);
			expect(ui.getFocusedComponent()).toBe(custom);
			terminal.sendInput("!");
			expect(custom.getText()).toBe("custom α界 text!");
		} finally {
			ui.stop();
		}
	});
	test("Ctrl+X copies only the focused editor selection and otherwise falls back", async () => {
		initTheme("dark");
		const keys = new KeybindingsManager();
		setKeybindings(keys);
		const terminal = new VirtualTerminal(50, 14);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copyOnSelect: false,
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const editor = new CustomEditor(ui, getEditorTheme(), keys, { bordered: false, paddingX: 1 });
		editor.setText("editor value");
		editor.setTextSelectionServices({
			copy: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		const container = new Container();
		container.addChild(editor);
		const prompt = new PromptInput(
			container,
			() => editor.getText(),
			() => undefined,
		);
		const viewport = baseViewport({
			document: new Text("old transcript", 0, 0),
			status: new Text("status value", 0, 0),
			editor: prompt,
			requestRender: () => ui.requestRender(),
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
			onFocusEditor: () => ui.setFocus(editor),
			isEditorFocused: () => editor.focused,
			onClearEditorSelection: () => editor.clearTextSelection(),
		});
		editor.setTextSelectionServices({
			copy: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
			onStart: () => viewport.inputPane.selection.clear(),
		});
		const fallbackCopy = vi.spyOn(clipboard, "copyToClipboard").mockResolvedValue();
		const context = {
			renderer: ui,
			ui,
			editor,
			inputPane: viewport.inputPane,
			transcriptScrollView: viewport.transcript,
			session: { getLastAssistantText: () => "last assistant" },
			showError: () => {},
			showStatus: () => {},
		};
		const copy = (
			InteractiveMode.prototype as unknown as {
				handleCopyCommand(this: typeof context, options: { preferSelection: boolean }): Promise<void>;
			}
		).handleCopyCommand;
		editor.onAction("app.message.copy", () => {
			void copy.call(context, { preferSelection: true });
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[<0;2;2M");
			terminal.sendInput("\x1b[<32;4;2M");
			terminal.sendInput("\x1b[<0;4;2m");
			expect(viewport.transcript.selection.selectedText).toBe("old");
			const box = findBox(render(viewport.root, 50, 14).root, prompt)!;
			const x = box.rect.x + 2;
			const y = box.rect.y + 1;
			terminal.sendInput(`\x1b[<0;${x};${y}M`);
			terminal.sendInput(`\x1b[<32;${x + 5};${y}M`);
			terminal.sendInput(`\x1b[<0;${x + 5};${y}m`);
			expect(editor.getSelectedText()).toBe("editor");
			expect(copied).toEqual([]);
			terminal.sendInput("\x18");
			await Promise.resolve();
			expect(copied).toEqual(["editor"]);
			const statusRow = terminal.getViewport().findIndex((line) => line.includes("status value"));
			terminal.sendInput(`\x1b[<0;2;${statusRow + 1}M`);
			terminal.sendInput(`\x1b[<32;7;${statusRow + 1}M`);
			terminal.sendInput(`\x1b[<0;7;${statusRow + 1}m`);
			terminal.sendInput("\x18");
			await Promise.resolve();
			expect(copied).toEqual(["editor", "status"]);
			terminal.sendInput(`\x1b[<0;${x};${y}M`);
			terminal.sendInput(`\x1b[<0;${x};${y}m`);
			terminal.sendInput("\x18");
			await Promise.resolve();
			expect(copied).toEqual(["editor", "status"]);
			expect(fallbackCopy).toHaveBeenCalledWith("last assistant");
		} finally {
			fallbackCopy.mockRestore();
			ui.stop();
		}
	});
	test("selects the visible logical rows after the editor scrolls", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(50, 16);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const editor = new CustomEditor(ui, getEditorTheme(), new KeybindingsManager(), { bordered: false, paddingX: 1 });
		editor.setText(Array.from({ length: 12 }, (_, i) => `line${String(i).padStart(2, "0")}`).join("\n"));
		editor.setTextSelectionServices({
			copy: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => true,
		});
		const container = new Container();
		container.addChild(editor);
		const prompt = new PromptInput(
			container,
			() => editor.getText(),
			() => undefined,
		);
		const viewport = baseViewport({
			editor: prompt,
			onFocusEditor: () => ui.setFocus(editor),
			isEditorFocused: () => editor.focused,
		});
		ui.setLayoutRoot(viewport.root);
		ui.setFocus(editor);
		ui.start();
		try {
			await terminal.waitForRender();
			const screen = terminal.getViewport();
			const first = screen.findIndex((line) => /line\d\d/.test(line));
			const initial = screen[first]?.match(/line\d\d/)?.[0];
			const next = screen[first + 1]?.match(/line\d\d/)?.[0];
			expect(initial).toBeDefined();
			expect(next).toBeDefined();
			const x = screen[first]!.indexOf(initial!) + 1;
			terminal.sendInput(`\x1b[<0;${x};${first + 1}M`);
			terminal.sendInput(`\x1b[<32;${x + 2};${first + 2}M`);
			terminal.sendInput(`\x1b[<0;${x + 2};${first + 2}m`);
			expect(editor.getSelectedText()).toBe(`${initial}\nlin`);
			expect(copied).toEqual([`${initial}\nlin`]);
		} finally {
			ui.stop();
		}
	});

	test("selects padded Unicode editor text across wrapped and logical rows", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(24, 16);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const editor = new CustomEditor(ui, getEditorTheme(), new KeybindingsManager(), { bordered: false, paddingX: 2 });
		editor.setText("α界 12345678901234567890  \nnext line");
		editor.setTextSelectionServices({
			copy: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		const container = new Container();
		container.addChild(editor);
		const prompt = new PromptInput(
			container,
			() => editor.getText(),
			() => undefined,
		);
		const viewport = baseViewport({
			editor: prompt,
			onFocusEditor: () => ui.setFocus(editor),
			isEditorFocused: () => editor.focused,
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			const box = findBox(render(viewport.root, 24, 16).root, prompt)!;
			const x = box.rect.x + 2 + 1;
			const y = box.rect.y + 1;
			terminal.sendInput(`\x1b[<0;${x};${y}M`);
			terminal.sendInput(`\x1b[<32;${x + 3};${y + 3}M`);
			terminal.sendInput(`\x1b[<0;${x + 3};${y + 3}m`);
			expect(editor.getSelectedText()).toBe("α界 12345678901234567890  \nnext");
			expect(copied).toEqual(["α界 12345678901234567890  \nnext"]);
			expect(viewport.transcript.selection.selectedText).toBeUndefined();
			terminal.sendInput(`\x1b[<0;${x + 1};${y}M`);
			terminal.sendInput(`\x1b[<0;${x + 1};${y}m`);
			expect(editor.getCursor()).toEqual({ line: 0, col: 1 });
			terminal.sendInput("z");
			expect(editor.getText().startsWith("αz界")).toBe(true);
		} finally {
			ui.stop();
		}
	});
});

describe("chat viewport streaming search", () => {
	test("re-indexes an open search when the transcript grows", () => {
		const document = new VirtualText(["needle one", "middle"]);
		const viewport = baseViewport({ document });
		render(viewport.root);
		viewport.search.open();
		viewport.search.component.handleInput("needle");
		expect(render(viewport.root) && viewport.search.component.render(48).join("\n")).toContain("1/1");

		document.setLines(["needle one", "middle", "needle two"]);
		const layout = render(viewport.root);
		expect(viewport.search.component.render(48).join("\n")).toContain("1/2");
		expect(stripTerminalSequences(layout.lines.join("\n"))).toContain("needle two");
	});

	test("re-indexes an open search when rows change without changing the height", () => {
		const document = new VirtualText(["needle one", "middle"]);
		const viewport = baseViewport({ document });
		render(viewport.root);
		viewport.search.open();
		viewport.search.component.handleInput("needle");
		render(viewport.root);
		expect(viewport.search.component.render(48).join("\n")).toContain("1/1");

		// Same line count: only the document's content version signals the change.
		document.setLines(["needle one", "needle two"]);
		render(viewport.root);
		expect(viewport.search.component.render(48).join("\n")).toContain("1/2");
	});
});

describe("chat viewport pane declarations", () => {
	test("declares the input and conversation panes focusable in traversal order", () => {
		const viewport = baseViewport();
		expect(viewport.inputPane.focusable).toBe(true);
		expect(viewport.inputPane.focusOrder).toBe(0);
		expect(viewport.transcript.focusable).toBe(true);
		expect(viewport.transcript.focusOrder).toBe(2);
	});

	test("cancels the running turn from the conversation pane on Escape", () => {
		setKeybindings(new KeybindingsManager());
		let cancelled = 0;
		const viewport = baseViewport({
			onCancelTurn: () => {
				cancelled += 1;
			},
		});
		viewport.transcript.handleInput("\x1b");
		expect(cancelled).toBe(1);
		viewport.transcript.handleInput("x");
		expect(cancelled).toBe(1);
	});

	test("copies from the conversation pane while a read-only document owns its keys", () => {
		setKeybindings(new KeybindingsManager());
		const ownerKeys: string[] = [];
		const owner: Component = {
			render: () => [],
			invalidate: () => {},
			handleInput: (data: string) => {
				ownerKeys.push(data);
			},
		};
		let copied = 0;
		const viewport = baseViewport({
			onCopy: () => {
				copied += 1;
			},
			keyboardOwner: () => owner,
		});
		viewport.transcript.handleInput("\x18");
		// Ctrl+X is a pane key, so the read-only document must not swallow it.
		expect(copied).toBe(1);
		expect(ownerKeys).toEqual([]);
		// Everything else, including the back key, still reaches the document.
		viewport.transcript.handleInput("\x1b");
		expect(ownerKeys).toEqual(["\x1b"]);
		expect(copied).toBe(1);
	});
});

describe("chat viewport search", () => {
	// Regression test for the live app: the renderer only searched layout-provided scrollContentLines,
	// which a virtual document never provides, so the transcript search found nothing.
	test("finds and paints matches over a virtual transcript document", () => {
		const document = new VirtualText(["needle one", "middle", "needle two", "end"]);
		const viewport = baseViewport({ document });
		render(viewport.root);

		viewport.search.open();
		viewport.search.component.handleInput("needle");
		const layout = render(viewport.root);

		expect(viewport.search.component.render(48).join("\n")).toContain("1/2");
		// The selected match uses the current-match style, the other one the match style.
		expect(layout.lines.join("\n")).toContain("\x1b[1;7mneedle\x1b[22;27m");
		expect(layout.lines.join("\n")).toContain("\x1b[4mneedle\x1b[24m");
	});

	test("reveals the selected match by scrolling the transcript", () => {
		const document = new VirtualText(
			Array.from({ length: 40 }, (_, index) => (index === 30 ? "line 31 needle" : `line ${index + 1}`)),
		);
		const viewport = baseViewport({ document, jumpToLatestLabel: () => " ↓ Jump to latest " });
		render(viewport.root);
		viewport.transcript.scrollToStart();
		render(viewport.root);
		expect(viewport.transcript.scrollTop).toBe(0);

		viewport.search.open();
		viewport.search.component.handleInput("needle");
		const layout = render(viewport.root);

		expect(viewport.transcript.scrollTop).toBeGreaterThan(0);
		expect(layout.lines.join("\n")).toContain("needle");
		expect(viewport.search.component.render(48).join("\n")).toContain("1/1");
	});

	test("paints configured styles for the selected and other matches", () => {
		const document = new VirtualText(["needle first", "middle", "needle second", "end"]);
		const viewport = baseViewport({
			document,
			searchStyles: {
				match: (text) => `\x1b[41m${text}\x1b[49m`,
				currentMatch: (text) => `\x1b[42m${text}\x1b[49m`,
				navigationButton: (text) => text,
			},
		});
		render(viewport.root);
		viewport.search.open();
		viewport.search.setQuery("needle");

		const text = render(viewport.root).lines.join("\n");
		expect(text).toContain("\x1b[42mneedle\x1b[49m");
		expect(text).toContain("\x1b[41mneedle\x1b[49m");
	});

	test("stops painting highlights once the search closes", () => {
		const document = new VirtualText(["needle one", "middle"]);
		const viewport = baseViewport({ document });
		render(viewport.root);
		viewport.search.open();
		viewport.search.setQuery("needle");
		expect(render(viewport.root).lines.join("\n")).toContain("\x1b[1;7mneedle\x1b[22;27m");

		viewport.search.close();
		expect(render(viewport.root).lines.join("\n")).not.toContain("\x1b[1;7mneedle\x1b[22;27m");
	});
});

describe("chat viewport jump-to-latest label", () => {
	test("paints the label on the last visible transcript row while scrolled up", () => {
		const viewport = baseViewport({ document: longDocument(), jumpToLatestLabel: () => " ↓ Jump to latest " });
		const atEnd = render(viewport.root);
		expect(atEnd.lines.join("\n")).not.toContain("Jump to latest");

		render(viewport.root);
		viewport.transcript.scrollToStart();
		const scrolled = render(viewport.root);
		const rows = transcriptRows(viewport);
		const row = stripTerminalSequences(scrolled.lines[rows.lastRow] ?? "");
		expect(row).toContain("↓ Jump to latest");
		// Centered inside the transcript's content width, one column in for the frame border.
		const contentWidth = viewport.transcript.getContentWidth(rows.width);
		const labelColumn = Math.floor((contentWidth - visibleWidth(" ↓ Jump to latest ")) / 2) + 1;
		expect(row.indexOf("↓")).toBe(rows.transcriptX + labelColumn);
		// The label sits on the transcript's last visible row; the frame border follows it.
		expect(scrolled.lines[rows.lastRow + 1]).toContain("└");
	});

	test("hides the label once the transcript follows its end again", () => {
		const viewport = baseViewport({ document: longDocument(), jumpToLatestLabel: () => " ↓ Jump to latest " });
		render(viewport.root);
		viewport.transcript.scrollToStart();
		expect(render(viewport.root).lines.join("\n")).toContain("↓ Jump to latest");

		viewport.transcript.scrollToEnd();
		expect(render(viewport.root).lines.join("\n")).not.toContain("↓ Jump to latest");
	});

	test("jumps to the end when the label is clicked", () => {
		const viewport = baseViewport({ document: longDocument(), jumpToLatestLabel: () => " ↓ Jump to latest " });
		render(viewport.root);
		viewport.transcript.scrollToStart();
		render(viewport.root);
		expect(viewport.transcript.isFollowingEnd).toBe(false);

		const span = viewport.transcript.jumpToLatestSpan(viewport.transcript.getContentWidth(78));
		expect(span).toBeDefined();
		const lastRow = viewport.transcript.viewportHeight - 1;
		const result = viewport.transcript.handleMouse(clickEvent(span!.column + 1, lastRow));
		expect(result?.handled).toBe(true);
		expect(viewport.transcript.isFollowingEnd).toBe(true);
	});

	test("ignores clicks next to the label", () => {
		const viewport = baseViewport({ document: longDocument(), jumpToLatestLabel: () => " ↓ Jump to latest " });
		render(viewport.root);
		viewport.transcript.scrollToStart();
		render(viewport.root);

		const lastRow = viewport.transcript.viewportHeight - 1;
		const result = viewport.transcript.handleMouse(clickEvent(1, lastRow));
		expect(result?.focus).toBe(true);
		expect(viewport.transcript.isFollowingEnd).toBe(false);
	});

	// Regression test for #9136: auto scrollbar visibility must not move the label.
	test("keeps the label centered as the auto scrollbar hides and reappears", () => {
		const viewport = baseViewport({
			document: longDocument(),
			scrollbar: "auto",
			jumpToLatestLabel: () => " ↓ Jump to latest ",
		});
		render(viewport.root);
		viewport.transcript.scrollToStart();
		const rows = transcriptRows(viewport);
		const hiddenColumn = stripTerminalSequences(render(viewport.root).lines[rows.lastRow] ?? "").indexOf("↓");

		viewport.transcript.setScrollbarActive(true);
		expect(viewport.transcript.isScrollbarVisible).toBe(true);
		const visibleColumn = stripTerminalSequences(render(viewport.root).lines[rows.lastRow] ?? "").indexOf("↓");

		expect(hiddenColumn).toBe(visibleColumn);
	});

	// Regression coverage for #9136: centering must not paint over the scrollbar.
	test("keeps a wide label off the visible scrollbar column", () => {
		const viewport = baseViewport({
			document: longDocument(),
			scrollbar: "auto",
			jumpToLatestLabel: () => "↓".repeat(200),
		});
		render(viewport.root);
		viewport.transcript.scrollToStart();
		viewport.transcript.setScrollbarActive(true);
		render(viewport.root);

		const contentWidth = viewport.transcript.getContentWidth(78);
		const span = viewport.transcript.jumpToLatestSpan(contentWidth);
		expect(span).toBeDefined();
		expect(span!.column + span!.width).toBeLessThanOrEqual(contentWidth - 1);
	});

	test("shows the configured jump-to-bottom shortcut in the default label", () => {
		initTheme("dark");
		setKeybindings(new KeybindingsManager({ "tui.altScreen.bottom": "ctrl+j" }));
		const viewport = baseViewport({ document: longDocument() });
		render(viewport.root);
		viewport.transcript.scrollToStart();

		const rows = transcriptRows(viewport);
		const layout = render(viewport.root);
		expect(layout.lines[rows.lastRow]).toContain("↓ Jump to latest message · Ctrl+J");
	});
});

describe("chat viewport", () => {
	test("defaults the transcript scrollbar to auto and accepts overrides", () => {
		expect(baseViewport().transcript.scrollbar).toBe("auto");
		expect(baseViewport({ scrollbar: "hidden" }).transcript.scrollbar).toBe("hidden");
	});

	test("does not add a default sidebar title", () => {
		const viewport = baseViewport({ sidebar: new Text("side", 0, 0) });
		expect(render(viewport.root).lines.join("\n")).not.toContain("Sessions");
	});

	test("titles the conversation and input frames from the i18n catalog", () => {
		const english = render(baseViewport().root).lines;
		expect(english[0]).toContain(` ${t("tui.frame.chat")} `);
		expect(english.some((line) => line.includes(` ${t("tui.frame.input")} `))).toBe(true);

		setLocale("zh");
		try {
			const chinese = render(baseViewport().root).lines;
			expect(chinese[0]).toContain(` ${t("tui.frame.chat")} `);
			expect(chinese.some((line) => line.includes(` ${t("tui.frame.input")} `))).toBe(true);
			const text = chinese.join("\n");
			expect(text).not.toContain("Chat");
			expect(text).not.toContain("Input");
		} finally {
			setLocale("en");
		}
	});

	test("gives the right column a wide, readable width", () => {
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ sidebar });
		const layout = render(viewport.root);
		const sidebarBox = findBox(layout.root, sidebar);
		// The frame keeps the configured width; its two border cells are the difference.
		expect(sidebarBox?.parent?.rect.width).toBe(DEFAULT_SIDEBAR_WIDTH - 2);
		expect(sidebarBox?.clip.width).toBe(DEFAULT_SIDEBAR_WIDTH - 2);
		expect(DEFAULT_SIDEBAR_WIDTH).toBeGreaterThan(30);

		const narrowColumn = baseViewport({ sidebar, sidebarWidth: 32 });
		expect(findBox(render(narrowColumn.root).root, sidebar)?.parent?.rect.width).toBe(30);
	});

	test("keeps the caller's sidebar title for the right frame", () => {
		const viewport = baseViewport({
			sidebar: new Text("side", 0, 0),
			sidebarTitle: t("orchestrator.panel.sidebarTitle"),
		});
		expect(render(viewport.root).lines[0]).toContain(t("orchestrator.panel.sidebarTitle"));
	});

	test("keeps warnings off the landing page and shows warnings and errors after submission", () => {
		let empty = true;
		const document = new Text("Warning: No models available.\nError: No API key found for the selected model.", 0, 0);
		const viewport = baseViewport({
			document,
			emptyState: new Text("Logo and input", 0, 0),
			isEmpty: () => empty,
			sidebar: new Text("sessions", 0, 0),
		});
		const home = render(viewport.root).lines.join("\n");
		expect(home).toContain("Logo and input");
		expect(home).not.toContain("Warning:");
		expect(home).not.toContain("Error:");
		expect(home).not.toContain("sessions");

		empty = false;
		const workspace = render(viewport.root);
		expect(workspace.lines.join("\n")).not.toContain("Logo and input");
		expect(workspace.lines.join("\n")).toContain("Warning:");
		expect(workspace.lines.join("\n")).toContain("Error:");
		// The pane wraps the document to paint its jump-to-latest label, so the box that carries the
		// document's rows is the transcript's content component.
		const messages = findBox(workspace.root, viewport.transcript.children[0]!);
		expect(messages?.clip.x).toBe(1);
		// 120 columns minus the right column and the gap, minus this pane's two border cells.
		expect(messages?.clip.width).toBe(120 - DEFAULT_SIDEBAR_WIDTH - 1 - 2);
	});

	test("places the input below the conversation on the left and keeps the session frame full-height", () => {
		const editor = new Text(`${CURSOR_MARKER}input`, 0, 0);
		const footer = new Text("model", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, footer, sidebar });
		const layout = render(viewport.root);
		const transcriptBox = findBox(layout.root, viewport.transcript);
		const inputBox = findBox(layout.root, editor);
		const footerBox = findBox(layout.root, footer);
		const sidebarBox = findBox(layout.root, sidebar);
		expect(transcriptBox?.rect.x).toBe(1);
		expect(inputBox?.rect.x).toBe(1);
		expect(inputBox?.rect.width).toBe(transcriptBox?.rect.width);
		expect((inputBox?.rect.y ?? 0) > (transcriptBox?.rect.y ?? 0)).toBe(true);
		expect((inputBox?.rect.y ?? 0) >= (transcriptBox?.rect.y ?? 0) + (transcriptBox?.rect.height ?? 0)).toBe(true);
		expect(sidebarBox?.clip.y).toBe(1);
		expect(sidebarBox?.parent?.rect.height).toBe(22);
		expect((inputBox?.rect.x ?? 0) + (inputBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
		expect((footerBox?.rect.x ?? 0) + (footerBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
		const sidebarFrame = sidebarBox?.parent?.parent;
		expect(sidebarFrame?.rect.y).toBe(0);
		expect(sidebarFrame?.rect.height).toBe(24);
		expect(layout.lines[23]).toContain("┘");
		expect(layout.lines.some((line) => line.includes(CURSOR_MARKER))).toBe(true);
	});

	test("lets the input expand only within the left column while the session frame keeps its height", () => {
		const editor = new Text("one\ntwo\nthree\nfour\nfive", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, sidebar });
		const layout = render(viewport.root);
		const inputBox = findBox(layout.root, editor);
		const sidebarBox = findBox(layout.root, sidebar);
		expect(inputBox?.rect.height).toBe(5);
		expect(sidebarBox?.parent?.rect.height).toBe(22);
		expect((inputBox?.rect.x ?? 0) + (inputBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
	});

	test("hides the whole input frame while the read-only view owns the pane", () => {
		let inputVisible = true;
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ sidebar, inputVisible: () => inputVisible });
		const shown = render(viewport.root);
		const inputTitle = ` ${t("tui.frame.input")} `;
		const corners = (lines: readonly string[]) => lines.join("\n").split("┌").length - 1;
		expect(shown.lines.some((line) => line.includes(inputTitle))).toBe(true);
		expect(shown.lines.join("\n")).toContain("input");
		// The conversation and the session panes own the only top borders when the input is shown.
		expect(corners(shown.lines)).toBe(3);

		inputVisible = false;
		const hidden = render(viewport.root);
		const text = hidden.lines.join("\n");
		// No frame title, no border row, and none of the dock content (editor, status, footer).
		expect(text).not.toContain(inputTitle);
		expect(text).not.toContain("input");
		expect(corners(hidden.lines)).toBe(2);
		// The conversation takes the freed rows instead of leaving an empty box behind.
		const conversationShown = findBox(shown.root, viewport.transcript)?.parent;
		const conversationHidden = findBox(hidden.root, viewport.transcript)?.parent;
		expect(conversationShown?.rect.height).toBeLessThan(24);
		expect(conversationHidden?.rect.height).toBe(24);
		expect((conversationHidden?.rect.height ?? 0) > (conversationShown?.rect.height ?? 0)).toBe(true);

		inputVisible = true;
		expect(render(viewport.root).lines.join("\n")).toContain(inputTitle);
	});

	test("gives both left panes the full width when the sidebar is hidden and restores it after resizing", () => {
		let width = 120;
		const editor = new Text("input", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, sidebar, sidebarVisible: () => width >= 110 });
		expect(findBox(render(viewport.root, width).root, sidebar)).toBeDefined();
		width = 80;
		const narrow = render(viewport.root, width);
		expect(findBox(narrow.root, sidebar)).toBeUndefined();
		expect(findBox(narrow.root, viewport.transcript)?.rect.width).toBe(78);
		expect(findBox(narrow.root, editor)?.rect.width).toBe(78);
		width = 120;
		expect(findBox(render(viewport.root, width).root, sidebar)?.parent?.rect.height).toBe(22);
	});

	test("keeps the conversation border fixed while old messages scroll above the input", () => {
		const document = new Text(Array.from({ length: 40 }, (_, index) => `message-${index}`).join("\n"), 0, 0);
		const viewport = baseViewport({ document, sidebar: new Text("sessions", 0, 0) });
		const first = render(viewport.root);
		expect(first.lines.join("\n")).toContain("message-39");
		expect(first.lines.join("\n")).not.toContain("message-0");
		viewport.transcript.scrollToStart();
		const scrolled = render(viewport.root);
		expect(scrolled.lines.join("\n")).toContain("message-0");
		expect(scrolled.lines.join("\n")).not.toContain("message-39");
		expect(first.lines[0]).toBe(scrolled.lines[0]);
		expect(first.lines[23]).toBe(scrolled.lines[23]);
	});
});
