import { Container, type ScrollView, setKeybindings, sliceByColumn, Text, TuiAltScreen } from "@vanora/tui";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { createChatViewport } from "../src/modes/interactive/chat-viewport.ts";
import { OrchestratorPanelComponent } from "../src/modes/interactive/components/orchestrator-panel.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";
import * as clipboard from "../src/utils/clipboard.ts";

function fixture(copyOnSelect = true, count = 1) {
	initTheme("dark");
	setKeybindings(new KeybindingsManager());
	const terminal = new VirtualTerminal(90, 14);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copyOnSelect,
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	const panel = new OrchestratorPanelComponent();
	panel.onUpdate = () => ui.requestRender();
	panel.setTextSelectionServices({
		copy: (text) => ui.copyTextToClipboard(text),
		copyOnSelect: () => ui.getCopyOnSelect(),
	});
	panel.setAgents(
		Array.from({ length: count }, (_, index) => ({
			taskId: `task-${index}`,
			role: "worker",
			task: `fix α界 ${index}`,
			status: "running" as const,
			todos: [],
		})),
	);
	const viewport = createChatViewport({
		document: new Text("conversation secret", 0, 0),
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("editor", 0, 0),
		footer: new Text("footer", 0, 0),
		sidebar: panel,
		sidebarWidth: 40,
		sidebarScrollable: false,
		sidebarTitle: "Panel",
		requestRender: () => ui.requestRender(),
		copySelection: (text) => ui.copyTextToClipboard(text),
		copyOnSelect: () => ui.getCopyOnSelect(),
	});
	ui.setLayoutRoot(viewport.root);
	return { terminal, ui, panel, viewport, copied };
}

/** Every selection belongs to a pane; the renderer keeps none of its own. */
function rendererSelection(ui: TuiAltScreen): unknown {
	return (ui as unknown as { selection?: unknown }).selection;
}

function cell(terminal: VirtualTerminal, text: string) {
	const lines = terminal.getViewport();
	const row = lines.findIndex((line) => line.includes(text));
	if (row < 0) throw new Error(`missing ${text}`);
	return { x: lines[row]!.indexOf(text) + 1, y: row + 1 };
}

function press(terminal: VirtualTerminal, x: number, y: number): void {
	terminal.sendInput(`\x1b[<0;${x};${y}M`);
}
function drag(terminal: VirtualTerminal, x: number, y: number): void {
	terminal.sendInput(`\x1b[<32;${x};${y}M`);
}
function release(terminal: VirtualTerminal, x: number, y: number): void {
	terminal.sendInput(`\x1b[<0;${x};${y}m`);
}

describe("sidebar component selection", () => {
	beforeEach(() => {
		vi.restoreAllMocks();
	});

	test("copies the exact selected Unicode text and confines drags to the sidebar", async () => {
		const { terminal, ui, panel, viewport, copied } = fixture();
		const open = vi.fn();
		panel.onOpenAgent = open;
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "α界");
			press(terminal, x, y);
			drag(terminal, x + 2, y);
			release(terminal, x + 2, y);
			expect(panel.textSelection.selectedText).toBe("α界");
			expect(copied).toEqual(["α界"]);
			expect(open).not.toHaveBeenCalled();
			expect(viewport.transcript.selection.selectedText).toBeUndefined();
			expect(rendererSelection(ui)).toBeUndefined();
			press(terminal, x, y);
			drag(terminal, 1, y);
			release(terminal, 1, y);
			expect(panel.textSelection.selectedText).not.toContain("conversation secret");
			expect(rendererSelection(ui)).toBeUndefined();
			const borderX = terminal.columns - 40 + 1;
			press(terminal, borderX, 1);
			drag(terminal, borderX, 3);
			release(terminal, borderX, 3);
			expect(rendererSelection(ui)).toBeUndefined();
			expect(ui.getFocusedComponent()).toBe(panel);
		} finally {
			ui.stop();
		}
	});

	test("a generic scrollable sidebar owns its own selection and copies its source", async () => {
		const terminal = new VirtualTerminal(90, 14);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const viewport = createChatViewport({
			document: new Text("conversation secret", 0, 0),
			pendingMessages: new Container(),
			status: new Container(),
			editor: new Text("editor", 0, 0),
			footer: new Text("footer", 0, 0),
			sidebar: new Text("generic α界\nsecond row\nthird row", 0, 0),
			sidebarWidth: 40,
			requestRender: () => ui.requestRender(),
			copySelection: (text) => ui.copyTextToClipboard(text),
			copyOnSelect: () => ui.getCopyOnSelect(),
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "generic");
			press(terminal, x, y);
			drag(terminal, x + 5, y + 1);
			release(terminal, x + 5, y + 1);
			expect(copied).toEqual(["generic α界\nsecond"]);
			expect(viewport.transcript.selection.selectedText).toBeUndefined();
			expect(rendererSelection(ui)).toBeUndefined();
			expect(ui.hasActiveSelection()).toBe(true);
			expect(await ui.copyActiveSelectionToClipboard()).toBe(true);
			expect(copied).toEqual(["generic α界\nsecond", "generic α界\nsecond"]);
		} finally {
			ui.stop();
		}
	});

	test("keeps generic sidebar copying when the host supplies no pane clipboard service", async () => {
		const terminal = new VirtualTerminal(90, 14);
		const copied: string[] = [];
		const ui = new TuiAltScreen(terminal, undefined, undefined, {
			copySelection: async (text) => {
				copied.push(text);
				return true;
			},
		});
		const viewport = createChatViewport({
			document: new Text("conversation", 0, 0),
			pendingMessages: new Container(),
			status: new Container(),
			editor: new Text("editor", 0, 0),
			footer: new Text("footer", 0, 0),
			sidebar: new Text("generic row", 0, 0),
			sidebarWidth: 40,
		});
		ui.setLayoutRoot(viewport.root);
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "generic");
			press(terminal, x, y);
			drag(terminal, x + 6, y);
			release(terminal, x + 6, y);
			expect(copied).toEqual(["generic"]);
		} finally {
			ui.stop();
		}
	});

	test("selects continuously between the tree and fixed metrics in both directions", async () => {
		const { terminal, ui, panel, copied } = fixture(true, 30);
		ui.start();
		try {
			await terminal.waitForRender();
			const screen = terminal.getViewport();
			const metrics = cell(terminal, "TTFT");
			const treeRow = metrics.y - 1;
			const treeLine = screen[treeRow - 1]!;
			const x = treeLine.indexOf("worker") + 1;
			expect(x).toBeGreaterThan(0);
			const left = terminal.columns - 40 + 1;
			const expected = `${sliceByColumn(treeLine, x - 1, terminal.columns - x, true).trimEnd()}\n${sliceByColumn(screen[metrics.y - 1]!, left, x + 2 - left, true).trimEnd()}`;
			press(terminal, x, treeRow);
			drag(terminal, x + 2, metrics.y);
			release(terminal, x + 2, metrics.y);
			expect(panel.textSelection.selectedText).toBe(expected);
			expect(copied).toEqual([expected]);
			press(terminal, x + 2, metrics.y);
			drag(terminal, x, treeRow);
			release(terminal, x, treeRow);
			expect(panel.textSelection.selectedText).toBe(expected);
			expect(copied).toEqual([expected, expected]);
		} finally {
			ui.stop();
		}
	});

	test("copies the fixed metrics footer without selecting another pane", async () => {
		const { terminal, ui, panel, copied } = fixture();
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "TTFT");
			press(terminal, x, y);
			drag(terminal, x + 3, y);
			release(terminal, x + 3, y);
			expect(panel.textSelection.selectedText).toBe("TTFT");
			expect(copied).toEqual(["TTFT"]);
			expect(rendererSelection(ui)).toBeUndefined();
		} finally {
			ui.stop();
		}
	});

	test("copies multiple source rows exactly rather than the adjacent conversation", async () => {
		const { terminal, ui, panel, copied } = fixture(true, 3);
		ui.start();
		try {
			await terminal.waitForRender();
			const lines = terminal.getViewport();
			const { x, y } = cell(terminal, "worker");
			const innerLeft = terminal.columns - 40 + 1;
			const expected = `${sliceByColumn(lines[y - 1]!, x - 1, terminal.columns - x, true).trimEnd()}\n${sliceByColumn(lines[y]!, innerLeft, x + 2 - innerLeft, true).trimEnd()}`;
			press(terminal, x, y);
			drag(terminal, x + 2, y + 1);
			release(terminal, x + 2, y + 1);
			expect(panel.textSelection.selectedText).toBe(expected);
			expect(copied).toEqual([expected]);
			expect(expected).not.toContain("conversation secret");
		} finally {
			ui.stop();
		}
	});

	test("edge dragging scrolls the sidebar and stops after release or unmount", async () => {
		const { terminal, ui, panel } = fixture(true, 30);
		const rows = (panel as unknown as { rowsView: ScrollView }).rowsView;
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "worker");
			press(terminal, x, y);
			drag(terminal, x, 12);
			await new Promise((resolve) => setTimeout(resolve, 130));
			expect(rows.scrollTop).toBeGreaterThan(0);
			release(terminal, x, 12);
			const afterRelease = rows.scrollTop;
			await new Promise((resolve) => setTimeout(resolve, 100));
			expect(rows.scrollTop).toBe(afterRelease);
			press(terminal, x, y);
			drag(terminal, x, 12);
			await new Promise((resolve) => setTimeout(resolve, 70));
			ui.setLayoutRoot(undefined);
			const afterUnmount = rows.scrollTop;
			await new Promise((resolve) => setTimeout(resolve, 100));
			expect(rows.scrollTop).toBe(afterUnmount);
		} finally {
			ui.stop();
		}
	});

	test("opens on one click but double and triple click only select and copy", async () => {
		const { terminal, ui, panel, copied } = fixture();
		const open = vi.fn();
		panel.onOpenAgent = open;
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "worker");
			for (let i = 0; i < 3; i++) {
				press(terminal, x, y);
				release(terminal, x, y);
			}
			expect(open).toHaveBeenCalledTimes(1);
			expect(open).toHaveBeenCalledWith("task-0");
			expect(copied[0]).toBe("worker");
			expect(copied[1]).toContain("worker · fix α界 0");
		} finally {
			ui.stop();
		}
	});

	test("Ctrl+X copies only the focused sidebar selection or falls back", async () => {
		const { terminal, ui, panel, viewport, copied } = fixture(false);
		const fallback = vi.spyOn(clipboard, "copyToClipboard").mockResolvedValue();
		const context = {
			renderer: ui,
			ui,
			inputPane: viewport.inputPane,
			transcriptScrollView: viewport.transcript,
			orchestratorPanel: panel,
			session: { getLastAssistantText: () => "last reply" },
			showError: () => {},
			showStatus: () => {},
		};
		const method = (
			InteractiveMode.prototype as unknown as {
				handleCopyCommand(this: typeof context, options: { preferSelection: boolean }): Promise<void>;
			}
		).handleCopyCommand;
		panel.onCopy = () => {
			void method.call(context, { preferSelection: true });
		};
		ui.start();
		try {
			await terminal.waitForRender();
			press(terminal, 2, 2);
			drag(terminal, 5, 2);
			release(terminal, 5, 2);
			expect(viewport.transcript.selection.selectedText).toBe("conv");
			const { x, y } = cell(terminal, "worker");
			press(terminal, x, y);
			drag(terminal, x + 5, y);
			release(terminal, x + 5, y);
			expect(panel.textSelection.selectedText).toBe("worker");
			expect(copied).toEqual([]);
			terminal.sendInput("\x18");
			await Promise.resolve();
			expect(copied).toEqual(["worker"]);
			press(terminal, x, y);
			release(terminal, x, y);
			terminal.sendInput("\x18");
			await Promise.resolve();
			expect(fallback).toHaveBeenCalledWith("last reply");
			expect(copied).toEqual(["worker"]);
		} finally {
			fallback.mockRestore();
			ui.stop();
		}
	});

	test("keeps wheel and scrollbar gestures on the rows scroller", async () => {
		const { terminal, ui, panel, viewport } = fixture(true, 30);
		const rows = (panel as unknown as { rowsView: ScrollView }).rowsView;
		rows.setScrollbar("always");
		ui.start();
		try {
			await terminal.waitForRender();
			const { x, y } = cell(terminal, "worker");
			terminal.sendInput(`\x1b[<65;${x};${y}M`);
			expect(rows.scrollTop).toBeGreaterThan(0);
			expect(viewport.transcript.scrollTop).toBe(0);
			const before = rows.scrollTop;
			const trackX = terminal.columns - 1;
			press(terminal, trackX, 3);
			drag(terminal, trackX, 8);
			release(terminal, trackX, 8);
			expect(rows.scrollTop).toBeGreaterThan(before);
			expect(panel.textSelection.selectedText).toBeUndefined();
		} finally {
			ui.stop();
		}
	});
});
