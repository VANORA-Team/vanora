import { existsSync, readdirSync, readFileSync } from "node:fs";
import {
	type Component,
	Container,
	getKeybindings,
	isFocusable,
	setKeybindings,
	Text,
	TuiAltScreen,
	type TuiMouseEvent,
	type VirtualDocument,
} from "@vanora/tui";
import { beforeEach, describe, expect, test } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { renderConfigSchemas } from "../scripts/generate-schemas.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { createChatViewport, FocusableTranscriptScrollView } from "../src/modes/interactive/chat-viewport.ts";
import { AgentTranscriptView } from "../src/modes/interactive/components/agent-transcript.ts";
import { CompactionSummaryMessageComponent } from "../src/modes/interactive/components/compaction-summary-message.ts";
import { OrchestratorPanelComponent } from "../src/modes/interactive/components/orchestrator-panel.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

/** Transcript document that measures its height and renders row ranges, like the live conversation pane. */
class VirtualLines implements Component, VirtualDocument {
	private readonly lines: readonly string[];

	constructor(lines: readonly string[]) {
		this.lines = lines;
	}

	render(): string[] {
		return [...this.lines];
	}

	invalidate(): void {}

	measureLines(): number {
		return this.lines.length;
	}

	renderLines(_width: number, start: number, end: number): string[] {
		return this.lines.slice(Math.max(0, start), Math.max(0, end));
	}
}

/** Every TypeScript source file under the given directory, recursively. */
function sourceFiles(directory: URL): URL[] {
	const base = directory.href.endsWith("/") ? directory : new URL(`${directory.href}/`);
	const files: URL[] = [];
	for (const entry of readdirSync(base, { withFileTypes: true })) {
		if (entry.isDirectory()) files.push(...sourceFiles(new URL(`${entry.name}/`, base)));
		else if (entry.name.endsWith(".ts")) files.push(new URL(entry.name, base));
	}
	return files;
}

function mouseEvent(
	y: number,
	type: TuiMouseEvent["type"] = "click",
	button: TuiMouseEvent["button"] = "left",
): TuiMouseEvent {
	return {
		type,
		button,
		x: 0,
		y,
		screenX: 0,
		screenY: y,
		width: 30,
		height: 12,
		shift: false,
		alt: false,
		ctrl: false,
	};
}

describe("focus mouse and key handling", () => {
	beforeEach(() => {
		setKeybindings(new KeybindingsManager());
	});

	test("clicking the conversation focuses its scroll view", async () => {
		const terminal = new VirtualTerminal(20, 4);
		const ui = new TuiAltScreen(terminal);
		const transcript = new FocusableTranscriptScrollView(new VirtualLines(["alpha", "beta"]));
		ui.setLayoutRoot(transcript);
		ui.start();
		try {
			await terminal.waitForRender();
			// A laid-out pane captures a left press for its own selection instead of leaving the gesture
			// to the renderer, and reports itself as the focus identity of the press.
			const press = transcript.handleMouse(mouseEvent(1, "press"));
			expect(press?.handled).toBe(true);
			expect(press?.capture).toBe(true);
			expect(press?.focus).toBe(true);
			expect(transcript.selection.gestureActive).toBe(true);
			const result = transcript.handleMouse(mouseEvent(1, "click"));
			expect(result?.handled).toBe(true);
			expect(result?.focus).toBe(true);
			expect(transcript.handleMouse(mouseEvent(1, "wheel"))).toBeUndefined();
		} finally {
			ui.stop();
		}
	});

	test("clicking the panel focuses it even when no agent row is hit", () => {
		const panel = new OrchestratorPanelComponent();
		const result = panel.handleMouse(mouseEvent(2));
		expect(result?.handled).toBe(true);
		expect(result?.focus).toBe(true);
	});

	test("leaves clicks in the read-only transcript to its pane", () => {
		const view = new AgentTranscriptView();
		expect(view.handleMouse(mouseEvent(0, "press"))).toBeUndefined();
		// Non-consuming: the pane that hosts the child transcript focuses it and handles its own
		// jump-to-latest label, which a consumed click would swallow.
		expect(view.handleMouse(mouseEvent(0, "click"))).toBeUndefined();
	});
});

test("drags to select and copy text over a virtual transcript document", async () => {
	const terminal = new VirtualTerminal(20, 4);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	// The live conversation transcript renders through a virtual document, so the selection must read
	// the pane's own content instead of layout-provided lines.
	const transcript = new FocusableTranscriptScrollView(
		new VirtualLines(["alpha", "beta", "gamma", "delta"]),
		{},
		undefined,
		(text) => ui.copyTextToClipboard(text),
		() => ui.getCopyOnSelect(),
	);
	ui.setLayoutRoot(transcript);
	ui.start();
	try {
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		expect(transcript.selection.selectedText).toBe("alpha\nbeta");
		expect(copied).toEqual(["alpha\nbeta"]);
	} finally {
		ui.stop();
	}
});

test("drags to select text inside the conversation and copies it", async () => {
	const terminal = new VirtualTerminal(20, 4);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	const transcript = new FocusableTranscriptScrollView(
		new Text("alpha\nbeta\ngamma\ndelta", 0, 0),
		{},
		undefined,
		(text) => ui.copyTextToClipboard(text),
		() => ui.getCopyOnSelect(),
	);
	ui.setLayoutRoot(transcript);
	ui.start();
	try {
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		expect(transcript.selection.selectedText).toBe("alpha\nbeta");
		expect(copied).toEqual(["alpha\nbeta"]);

		// A plain click still reaches the transcript and focuses it through the synthesized click.
		terminal.sendInput("\x1b[<0;1;3M");
		terminal.sendInput("\x1b[<0;1;3m");
		await terminal.waitForRender();
		expect(ui.getFocusedComponent()).toBe(transcript);
	} finally {
		ui.stop();
	}
});

test("clicking a nested message toggles it and focuses the conversation", async () => {
	initTheme("dark");
	const terminal = new VirtualTerminal(40, 10);
	const ui = new TuiAltScreen(terminal);
	const message = new CompactionSummaryMessageComponent({
		role: "compactionSummary",
		summary: "compaction details",
		tokensBefore: 1234,
		timestamp: 0,
	});
	const transcript = new FocusableTranscriptScrollView(message);
	ui.setLayoutRoot(transcript);
	ui.start();
	try {
		await terminal.waitForRender();
		const before = terminal.getViewport();
		const row = before.findIndex((line) => line.includes("[compaction]"));
		expect(row).toBeGreaterThanOrEqual(0);
		expect(before.join("\n")).not.toContain("compaction details");

		terminal.sendInput(`\x1b[<0;2;${row + 1}M`);
		terminal.sendInput(`\x1b[<0;2;${row + 1}m`);
		await terminal.waitForRender();

		expect(terminal.getViewport().join("\n")).toContain("compaction details");
		expect(ui.getFocusedComponent()).toBe(transcript);
	} finally {
		ui.stop();
	}
});

test("highlights the border of the focused pane from the pane's own state", () => {
	const viewport = createChatViewport({
		document: new Text("message", 0, 0),
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("input", 0, 0),
		footer: new Text("model", 0, 0),
		sidebar: new OrchestratorPanelComponent(),
		sidebarTitle: "Panel",
		borderStyle: (text) => `\x1b[90m${text}\x1b[39m`,
		focusedBorderStyle: (text) => `\x1b[36m${text}\x1b[39m`,
	});
	const render = () => renderLayoutFrame(viewport.root, 120, 24, () => {}).lines;
	const inputBorder = (lines: readonly string[]) => lines.find((line) => line.includes(" Input ")) ?? "";
	const sidebarBorder = (lines: readonly string[]) => lines.find((line) => line.includes(" Panel ")) ?? "";

	viewport.transcript.focused = true;
	let lines = render();
	expect(lines[0]).toContain("\x1b[36m");
	expect(lines[0]).toContain("Chat");
	expect(inputBorder(lines)).not.toContain("\x1b[36m");

	viewport.transcript.focused = false;
	viewport.inputPane.focused = true;
	lines = render();
	expect(inputBorder(lines)).toContain("\x1b[36m");
	expect(lines[0]).not.toContain("\x1b[36m");
	expect(sidebarBorder(lines)).not.toContain("\x1b[36m");
});

describe("focus traversal with the default shortcuts", () => {
	interface FocusKeyContext {
		keybindings: KeybindingsManager;
		ui: TuiAltScreen;
		chatSearch: undefined;
		extensionDialogs: readonly unknown[];
		activeSelectorToken: object | undefined;
		handleSearchInput(data: string): boolean;
		handleFocusInput(data: string): { consume?: boolean; data?: string } | undefined;
	}

	const focusPrototype = InteractiveMode.prototype as unknown as FocusKeyContext;

	function focusKeyContext(ui: TuiAltScreen): FocusKeyContext {
		return {
			keybindings: new KeybindingsManager(),
			ui,
			chatSearch: undefined,
			extensionDialogs: [],
			activeSelectorToken: undefined,
			handleSearchInput: focusPrototype.handleSearchInput,
			handleFocusInput: focusPrototype.handleFocusInput,
		};
	}

	function focusHarness(options: { sidebarVisible?: () => boolean } = {}) {
		initTheme("dark");
		const terminal = new VirtualTerminal(120, 20);
		const ui = new TuiAltScreen(terminal);
		const editor = new Text("editor", 0, 0);
		const panel = new OrchestratorPanelComponent();
		const viewport = createChatViewport({
			document: new Text(Array.from({ length: 40 }, (_, index) => `line ${index + 1}`).join("\n"), 0, 0),
			pendingMessages: new Container(),
			status: new Container(),
			editor,
			footer: new Text("model", 0, 0),
			sidebar: panel,
			sidebarTitle: "Panel",
			...(options.sidebarVisible === undefined ? {} : { sidebarVisible: options.sidebarVisible }),
			borderStyle: (text) => `\x1b[90m${text}\x1b[39m`,
			focusedBorderStyle: (text) => `\x1b[36m${text}\x1b[39m`,
			onFocusEditor: () => ui.setFocus(editor),
			isEditorFocused: () => isFocusable(editor) && editor.focused,
		});
		ui.setLayoutRoot(viewport.root);
		const context = focusKeyContext(ui);
		ui.addInputListener((data) => (context.handleFocusInput.call(context, data) ? { consume: true } : undefined));
		return { terminal, ui, editor, panel, viewport };
	}

	// xterm encodings for the default focus shortcuts: CSI 1 ; 7 (ctrl + alt) C / D.
	const FOCUS_NEXT = "\x1b[1;7C";
	const FOCUS_PREVIOUS = "\x1b[1;7D";

	/** Which panes' frame edges the TUI painted with the focused style. */
	function paintedTint(ui: TuiAltScreen, title: string): "focused" | "plain" {
		const rows = ui.getScreenLines();
		if (rows.some((line) => line.includes(`\x1b[36m┌ ${title} `))) return "focused";
		if (rows.some((line) => line.includes(`\x1b[90m┌ ${title} `))) return "plain";
		throw new Error(`no ${title} frame edge in the painted frame`);
	}

	test("ctrl+alt+right cycles input -> panel -> conversation -> input", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, panel, viewport } = focusHarness();
		ui.start();
		try {
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBeNull();

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(panel);

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);
		} finally {
			ui.stop();
		}
	});

	test("ctrl+alt+left reverses the cycle", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, panel, viewport } = focusHarness();
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			// From no focus the previous direction starts at the last pane.
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);

			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(panel);

			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);

			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
		} finally {
			ui.stop();
		}
	});

	test("the focused pane tints its own border", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, viewport } = focusHarness();
		ui.start();
		try {
			await terminal.waitForRender();
			// Assert the frame the TUI itself painted: focus traversal must repaint without another event.
			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);
			expect(paintedTint(ui, "Input")).toBe("focused");
			expect(paintedTint(ui, "Chat")).toBe("plain");
			expect(paintedTint(ui, "Panel")).toBe("plain");

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(paintedTint(ui, "Panel")).toBe("focused");
			expect(paintedTint(ui, "Input")).toBe("plain");
			expect(paintedTint(ui, "Chat")).toBe("plain");

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(paintedTint(ui, "Chat")).toBe("focused");
			expect(paintedTint(ui, "Panel")).toBe("plain");
			expect(paintedTint(ui, "Input")).toBe("plain");
		} finally {
			ui.stop();
		}
	});

	test("advances past the pane the focused editor already lives in", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, editor, panel, viewport } = focusHarness();
		ui.setFocus(editor);
		ui.start();
		try {
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(editor);

			// The editor already lives in the input pane, so one press reaches the panel.
			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(panel);
			expect(paintedTint(ui, "Panel")).toBe("focused");
			expect(paintedTint(ui, "Input")).toBe("plain");
			expect(paintedTint(ui, "Chat")).toBe("plain");

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
			expect(paintedTint(ui, "Chat")).toBe("focused");
			expect(paintedTint(ui, "Panel")).toBe("plain");

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);
			expect(paintedTint(ui, "Input")).toBe("focused");
			expect(paintedTint(ui, "Chat")).toBe("plain");
		} finally {
			ui.stop();
		}
	});

	test("reverses from the editor straight to the conversation", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, editor, viewport } = focusHarness();
		ui.setFocus(editor);
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
			expect(paintedTint(ui, "Chat")).toBe("focused");
			expect(paintedTint(ui, "Input")).toBe("plain");
			expect(paintedTint(ui, "Panel")).toBe("plain");
		} finally {
			ui.stop();
		}
	});

	test("enters at the near end when focus is outside every pane", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, viewport } = focusHarness();
		// A focused component that is not mounted in the workspace, e.g. a dialog control.
		const stray = new Text("stray", 0, 0);
		ui.setFocus(stray);
		ui.start();
		try {
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(stray);

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);

			ui.setFocus(stray);
			terminal.sendInput(FOCUS_PREVIOUS);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
		} finally {
			ui.stop();
		}
	});

	test("ctrl+alt+up does not move focus", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, panel, viewport } = focusHarness();
		ui.start();
		try {
			await terminal.waitForRender();
			const verticalForms = ["\x1b[1;7A", "\x1b[1;7B", "\x1b[1;7H", "\x1b[1;7F"];
			const stays = async (): Promise<void> => {
				const before = ui.getFocusedComponent();
				for (const form of verticalForms) {
					terminal.sendInput(form);
					await terminal.waitForRender();
					expect(ui.getFocusedComponent()).toBe(before);
				}
			};

			// From the input pane, the panel, and the conversation: CSI 1 ; 7 A/B/H/F are other
			// functional keys, so focus must not move.
			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);
			await stays();

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(panel);
			await stays();

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
			await stays();
		} finally {
			ui.stop();
		}
	});

	test("skips a hidden panel", async () => {
		setKeybindings(new KeybindingsManager());
		const { terminal, ui, viewport } = focusHarness({ sidebarVisible: () => false });
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.inputPane);

			terminal.sendInput(FOCUS_NEXT);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
		} finally {
			ui.stop();
		}
	});

	test("removed the area-based focus dispatcher", () => {
		expect(existsSync(new URL("../src/modes/interactive/focus.ts", import.meta.url))).toBe(false);
		const sources = sourceFiles(new URL("../src", import.meta.url));
		const offenders = sources.filter((file) => readFileSync(file, "utf-8").includes("focus.ts"));
		expect(offenders).toEqual([]);
	});
});

test("new focus bindings are part of the generated keybindings schema", () => {
	const schema = JSON.parse(renderConfigSchemas().get("schemas/keybindings.schema.json") ?? "");
	expect(schema.properties["app.focus.next"]).toBeDefined();
	expect(schema.properties["app.focus.previous"]).toBeDefined();
	expect(schema.properties["app.focus.next"].$ref).toBe("#/$defs/KeybindingValue");
	expect(schema.properties["app.focus.previous"].$ref).toBe("#/$defs/KeybindingValue");
});

describe("input pane clicks", () => {
	test("does not focus the editor on input-pane clicks while an extension dialog is open", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(80, 14);
		const ui = new TuiAltScreen(terminal);
		const editor = new Text("editor", 0, 0);
		const dialog = new Text("extension dialog", 0, 0);
		const viewport = createChatViewport({
			document: new Text("message", 0, 0),
			pendingMessages: new Text("pending", 0, 0),
			status: new Text("status", 0, 0),
			editor,
			footer: new Text("footer", 0, 0),
			canFocusEditor: () => false,
			onFocusEditor: () => ui.setFocus(editor),
		});
		ui.setLayoutRoot(viewport.root);
		ui.setFocus(dialog);
		ui.start();
		try {
			await terminal.waitForRender();
			const row = terminal.getViewport().findIndex((line) => line.includes("footer"));
			expect(row).toBeGreaterThan(0);
			terminal.sendInput(`\x1b[<0;3;${row + 1}M`);
			terminal.sendInput(`\x1b[<0;3;${row + 1}m`);
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(dialog);
		} finally {
			ui.stop();
		}
	});

	test("focuses the editor for clicks on the footer, border, and status rows", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(80, 14);
		const ui = new TuiAltScreen(terminal);
		const editor = new Text("editor", 0, 0);
		const viewport = createChatViewport({
			document: new Text("message", 0, 0),
			pendingMessages: new Text("pending", 0, 0),
			status: new Text("status", 0, 0),
			editor,
			footer: new Text("footer", 0, 0),
			jumpToLatestLabel: () => " ↓ Jump to latest ",
			onFocusEditor: () => ui.setFocus(editor),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBeNull();

			const clickRow = async (row: number): Promise<void> => {
				terminal.sendInput(`\x1b[<0;3;${row + 1}M`);
				terminal.sendInput(`\x1b[<0;3;${row + 1}m`);
				await terminal.waitForRender();
			};

			// The footer row, the input frame's border, and a status row all focus the editor.
			const rows = terminal.getViewport();
			const footerRow = rows.findIndex((line) => line.includes("footer"));
			expect(footerRow).toBeGreaterThan(0);
			await clickRow(footerRow);
			expect(ui.getFocusedComponent()).toBe(editor);

			ui.setFocus(null);
			const inputBorderRow = rows.findIndex((line) => line.includes(" Input "));
			expect(inputBorderRow).toBeGreaterThan(0);
			await clickRow(inputBorderRow);
			expect(ui.getFocusedComponent()).toBe(editor);

			ui.setFocus(null);
			const statusRow = terminal.getViewport().findIndex((line) => line.includes("status"));
			expect(statusRow).toBeGreaterThan(0);
			await clickRow(statusRow);
			expect(ui.getFocusedComponent()).toBe(editor);
		} finally {
			ui.stop();
		}
	});
});

describe("transcript search wiring", () => {
	interface SearchContext {
		keybindings: KeybindingsManager;
		ui: TuiAltScreen;
		chatSearch: ReturnType<typeof createChatViewport>["search"] | undefined;
		chatSearchOverlay: ReturnType<TuiAltScreen["showOverlay"]> | undefined;
		handleSearchInput(data: string): boolean;
		openTranscriptSearch(): void;
		closeTranscriptSearch(): void;
	}

	const searchPrototype = InteractiveMode.prototype as unknown as SearchContext;

	function searchContext(ui: TuiAltScreen, search: SearchContext["chatSearch"]): SearchContext {
		return {
			keybindings: new KeybindingsManager(),
			ui,
			chatSearch: search,
			chatSearchOverlay: undefined,
			handleSearchInput: searchPrototype.handleSearchInput,
			openTranscriptSearch: searchPrototype.openTranscriptSearch,
			closeTranscriptSearch: searchPrototype.closeTranscriptSearch,
		};
	}

	test("opens on its shortcut, navigates, and restores editor focus on close", async () => {
		initTheme("dark");
		const previousKeybindings = getKeybindings();
		setKeybindings(new KeybindingsManager({ "tui.altScreen.bottom": "ctrl+j" }));
		const terminal = new VirtualTerminal(120, 8);
		const ui = new TuiAltScreen(terminal);
		const editor = new Text("editor", 0, 0);
		const document = new Text("needle one\nmiddle\nneedle two\nend", 0, 0);
		const viewport = createChatViewport({
			document,
			pendingMessages: new Container(),
			status: new Container(),
			editor,
			footer: new Text("model", 0, 0),
			jumpToLatestLabel: () => " ↓ Jump to latest ",
		});
		ui.setLayoutRoot(viewport.root);
		const context = searchContext(ui, viewport.search);
		ui.addInputListener((data) => (context.handleSearchInput.call(context, data) ? { consume: true } : undefined));
		ui.setFocus(editor);
		ui.start();
		try {
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(editor);

			// The configured shortcut opens the pane's box in a top-right overlay and focuses it.
			terminal.sendInput("\x1b[102;6u");
			await terminal.waitForRender();
			expect(viewport.search.isOpen).toBe(true);
			expect(ui.getFocusedComponent()).toBe(viewport.search.component);
			const viewportLines = terminal.getViewport().join("\n");
			expect(viewportLines).toContain("↑ Shift+Enter · ↓ Enter");

			terminal.sendInput("needle");
			await terminal.waitForRender();
			expect(terminal.getViewport().join("\n")).toContain("1/2");
			expect(terminal.getViewport().join("\n")).toContain("needle one");

			// Enter selects the next match, Shift+Enter the previous one.
			terminal.sendInput("\r");
			await terminal.waitForRender();
			expect(terminal.getViewport().join("\n")).toContain("2/2");
			terminal.sendInput("\x1b[103;6u");
			await terminal.waitForRender();
			expect(terminal.getViewport().join("\n")).toContain("1/2");

			// Escape closes the overlay and returns focus to the editor.
			terminal.sendInput("\x1b");
			await terminal.waitForRender();
			expect(viewport.search.isOpen).toBe(false);
			expect(ui.getFocusedComponent()).toBe(editor);
			expect(terminal.getViewport().join("\n")).not.toContain("↑ Shift+Enter · ↓ Enter");
		} finally {
			ui.stop();
			setKeybindings(previousKeybindings);
		}
	});

	test("keeps viewport keys scrolling while the search box is focused", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(80, 6);
		const ui = new TuiAltScreen(terminal);
		const lines = Array.from({ length: 20 }, (_, index) => (index === 10 ? "needle" : `line ${index + 1}`));
		const viewport = createChatViewport({
			document: new Text(lines.join("\n"), 0, 0),
			pendingMessages: new Container(),
			status: new Container(),
			editor: new Text("editor", 0, 0),
			footer: new Text("model", 0, 0),
			jumpToLatestLabel: () => " ↓ Jump to latest ",
		});
		ui.setLayoutRoot(viewport.root);
		const context = searchContext(ui, viewport.search);
		ui.addInputListener((data) => (context.handleSearchInput.call(context, data) ? { consume: true } : undefined));
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[102;6u");
			terminal.sendInput("needle");
			await terminal.waitForRender();
			expect(viewport.search.isOpen).toBe(true);
			const afterOpen = viewport.transcript.scrollTop;

			terminal.sendInput("\x1b[5~");
			await terminal.waitForRender();
			expect(viewport.transcript.scrollTop).toBeLessThan(afterOpen);
			expect(viewport.search.isOpen).toBe(true);
		} finally {
			ui.stop();
		}
	});

	test("toggles closed with the same shortcut", async () => {
		initTheme("dark");
		const terminal = new VirtualTerminal(80, 6);
		const ui = new TuiAltScreen(terminal);
		const document = new Text("needle one\nneedle two", 0, 0);
		const viewport = createChatViewport({
			document,
			pendingMessages: new Container(),
			status: new Container(),
			editor: new Text("editor", 0, 0),
			footer: new Text("model", 0, 0),
			jumpToLatestLabel: () => " ↓ Jump to latest ",
		});
		ui.setLayoutRoot(viewport.root);
		const context = searchContext(ui, viewport.search);
		ui.addInputListener((data) => (context.handleSearchInput.call(context, data) ? { consume: true } : undefined));
		ui.start();
		try {
			await terminal.waitForRender();
			terminal.sendInput("\x1b[102;6u");
			await terminal.waitForRender();
			expect(viewport.search.isOpen).toBe(true);

			terminal.sendInput("\x1b[102;6u");
			await terminal.waitForRender();
			expect(viewport.search.isOpen).toBe(false);
			expect(terminal.getViewport().join("\n")).not.toContain("↑ Shift+Enter · ↓ Enter");
		} finally {
			ui.stop();
		}
	});
});
