import { type Component, Container, MouseRegion, setKeybindings, Text, TuiAltScreen } from "@vanora/tui";
import type { AssistantMessage } from "vanora/ai";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { createChatViewport } from "../src/modes/interactive/chat-viewport.ts";
import { type AgentTranscriptPlan, AgentTranscriptView } from "../src/modes/interactive/components/agent-transcript.ts";
import { AssistantMessageComponent } from "../src/modes/interactive/components/assistant-message.ts";
import { TranscriptHost } from "../src/modes/interactive/components/transcript-host.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

function plan(): AgentTranscriptPlan {
	return {
		readOnlyLabel: "Read-only",
		backHint: "esc back",
		title: "worker · task",
		body: { kind: "messages", messages: [] },
	};
}

function assistantMessage(text: string): AssistantMessage {
	return {
		role: "assistant",
		content: [{ type: "text", text }],
		api: "openai-responses",
		provider: "openai",
		model: "gpt-4o-mini",
		usage: {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "stop",
		timestamp: Date.now(),
	};
}

/** Focusable stand-in for the input editor, so focus traversal has a second target. */
class EditorStub implements Component {
	focusable = true;
	focusOrder = 0;
	focused = false;
	render(): string[] {
		return ["editor"];
	}
	invalidate(): void {}
	handleInput(): void {}
}

/** Focusable stand-in for the orchestration panel beside the conversation pane. */
class PanelStub implements Component {
	focusable = true;
	focusOrder = 1;
	focused = false;
	render(): string[] {
		return ["panel"];
	}
	invalidate(): void {}
	handleInput(): void {}
}

/** Build the real viewport with the read-only child transcript mounted in its pane. */
function fixture(populate: (target: AgentTranscriptView) => void) {
	initTheme("dark");
	setKeybindings(new KeybindingsManager());
	const terminal = new VirtualTerminal(60, 20);
	const copied: string[] = [];
	const ui = new TuiAltScreen(terminal, undefined, undefined, {
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	const host = new TranscriptHost(new Text("conversation", 0, 0));
	const editor = new EditorStub();
	const panel = new PanelStub();
	let activeView: AgentTranscriptView | undefined;
	const viewport = createChatViewport({
		document: host,
		pendingMessages: new Container(),
		status: new Container(),
		editor,
		footer: new Text("footer", 0, 0),
		sidebar: panel,
		sidebarWidth: 16,
		sidebarTitle: "Panel",
		// The read-only child view hides the input frame, like the host does.
		inputVisible: () => false,
		borderStyle: (text) => text,
		// Mark the focused frame's border so the tests can see the focus tint.
		focusedBorderStyle: (text) => text.replaceAll("─", "=").replaceAll("│", "║"),
		requestRender: () => ui.requestRender(),
		keyboardOwner: () => activeView,
	});
	ui.setLayoutRoot(viewport.root);
	const view = new AgentTranscriptView();
	view.setContent(plan(), populate);
	activeView = view;
	host.show(view);
	ui.setFocus(viewport.transcript);
	return { terminal, ui, viewport, view, host, copied, editor, panel };
}

function rowsFixture(count: number) {
	return fixture((target) => {
		for (let index = 0; index < count; index++) target.addChild(new Text(`child row ${index}`, 0, 0));
	});
}

function messagesFixture() {
	return fixture((target) => {
		target.addChild(new AssistantMessageComponent(assistantMessage("child assistant line one"), false));
		target.addChild(new AssistantMessageComponent(assistantMessage("child assistant line two"), false));
	});
}

function screenRow(terminal: VirtualTerminal, text: string): number {
	const row = terminal.getViewport().findIndex((line) => line.includes(text));
	if (row < 0) throw new Error(`missing ${text} in ${JSON.stringify(terminal.getViewport())}`);
	return row;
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

describe("read-only child transcript", () => {
	beforeEach(() => {
		vi.restoreAllMocks();
	});

	test("drags and copies the exact rows of the child transcript", async () => {
		const { terminal, ui, viewport, copied } = rowsFixture(3);
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "child row 1");
			const x = terminal.getViewport()[row]!.indexOf("child") + 1;
			press(terminal, x, row + 1);
			drag(terminal, x + 8, row + 2);
			// The motion alone extends the selection, before any release.
			expect(viewport.transcript.selection.selectedText).toBe("child row 1\nchild row");
			release(terminal, x + 8, row + 2);
			expect(copied).toEqual(["child row 1\nchild row"]);
		} finally {
			ui.stop();
		}
	});

	test("drags and copies rows inside a scrolled child transcript", async () => {
		const { terminal, ui, viewport, copied } = rowsFixture(60);
		ui.start();
		try {
			await terminal.waitForRender();
			viewport.transcript.scrollTo(20, { disableFollow: true });
			ui.renderNow();
			await terminal.waitForRender();
			const row = screenRow(terminal, "child row 20");
			const x = terminal.getViewport()[row]!.indexOf("child") + 1;
			press(terminal, x, row + 1);
			drag(terminal, x + 8, row + 2);
			release(terminal, x + 8, row + 2);
			expect(viewport.transcript.selection.selectedText).toBe("child row 20\nchild row");
			expect(copied).toEqual(["child row 20\nchild row"]);
		} finally {
			ui.stop();
		}
	});

	test("drags and copies rows of real message components in the child transcript", async () => {
		const { terminal, ui, viewport, copied } = messagesFixture();
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "line one");
			const x = terminal.getViewport()[row]!.indexOf("child") + 1;
			press(terminal, x, row + 1);
			drag(terminal, x + 4, row + 1);
			release(terminal, x + 4, row + 1);
			expect(viewport.transcript.selection.selectedText).toBe("child");
			expect(copied).toEqual(["child"]);
		} finally {
			ui.stop();
		}
	});

	test("focuses the conversation pane on a click and keeps the back key", async () => {
		const { terminal, ui, viewport, view } = rowsFixture(3);
		const back = vi.fn();
		view.onBack = back;
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "child row 1");
			press(terminal, 2, row + 1);
			release(terminal, 2, row + 1);
			await terminal.waitForRender();
			// One focus identity: the pane that shows the read-only document.
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
			expect(viewport.transcript.focused).toBe(true);
			expect(terminal.getViewport()[0]).toContain("====");
			terminal.sendInput("\x1b");
			expect(back).toHaveBeenCalledTimes(1);
		} finally {
			ui.stop();
		}
	});

	test("reaches the child transcript through focus traversal", async () => {
		const { terminal, ui, viewport, panel } = rowsFixture(3);
		ui.start();
		try {
			await terminal.waitForRender();
			ui.setFocus(panel);
			ui.focusNext();
			await terminal.waitForRender();
			// The pane is the traversal target that represents the read-only document.
			expect(ui.getFocusedComponent()).toBe(viewport.transcript);
			expect(viewport.transcript.focused).toBe(true);
			expect(terminal.getViewport()[0]).toContain("====");
			ui.focusPrevious();
			await terminal.waitForRender();
			expect(ui.getFocusedComponent()).toBe(panel);
			expect(viewport.transcript.focused).toBe(false);
			expect(terminal.getViewport()[0]).toContain("────");
		} finally {
			ui.stop();
		}
	});

	test("selects across a control that handles the press itself", async () => {
		const { terminal, ui, viewport, copied } = fixture((target) => {
			for (let index = 0; index < 3; index++) {
				const row = `child row ${index}`;
				target.addChild(
					new MouseRegion(new Text(row, 0, 0), (event) =>
						event.type === "press" ? { handled: true } : undefined,
					),
				);
			}
		});
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "child row 1");
			const x = terminal.getViewport()[row]!.indexOf("child") + 1;
			press(terminal, x, row + 1);
			drag(terminal, x + 8, row + 2);
			release(terminal, x + 8, row + 2);
			expect(viewport.transcript.selection.selectedText).toBe("child row 1\nchild row");
			expect(copied).toEqual(["child row 1\nchild row"]);
		} finally {
			ui.stop();
		}
	});

	test("selects a word and a line on double and triple click", async () => {
		const { terminal, ui, viewport, copied } = fixture((target) => {
			target.addChild(new Text("child alpha beta", 0, 0));
		});
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "child alpha");
			const x = terminal.getViewport()[row]!.indexOf("alpha") + 1;
			for (let index = 0; index < 2; index++) {
				press(terminal, x, row + 1);
				release(terminal, x, row + 1);
			}
			expect(viewport.transcript.selection.selectedText).toBe("alpha");
			expect(copied).toEqual(["alpha"]);
			press(terminal, x, row + 1);
			release(terminal, x, row + 1);
			expect(viewport.transcript.selection.selectedText).toBe("child alpha beta");
			expect(copied).toEqual(["alpha", "child alpha beta"]);
		} finally {
			ui.stop();
		}
	});

	test("keeps the jump-to-latest click when the child transcript is rebuilt", async () => {
		const { terminal, ui, viewport, view } = rowsFixture(60);
		ui.start();
		try {
			await terminal.waitForRender();
			viewport.transcript.scrollToStart();
			ui.renderNow();
			await terminal.waitForRender();
			const row = screenRow(terminal, "Jump to latest");
			const x = terminal.getViewport()[row]!.indexOf("Jump to latest") + 1;
			press(terminal, x, row + 1);
			// The child session streams while the pointer is down: same rows, new content.
			view.setContent(plan(), (target) => {
				for (let index = 0; index < 60; index++) target.addChild(new Text(`streamed row ${index}`, 0, 0));
			});
			ui.renderNow();
			release(terminal, x, row + 1);
			await terminal.waitForRender();
			expect(viewport.transcript.isFollowingEnd).toBe(true);
		} finally {
			ui.stop();
		}
	});

	test("extends the selection for a pressed motion reported as move", async () => {
		const { terminal, ui, viewport, copied } = rowsFixture(3);
		ui.start();
		try {
			await terminal.waitForRender();
			const row = screenRow(terminal, "child row 1");
			const x = terminal.getViewport()[row]!.indexOf("child") + 1;
			press(terminal, x, row + 1);
			// A terminal that reports a pressed motion as a move instead of a drag.
			viewport.transcript.handleMouse({
				type: "move",
				button: "left",
				x: x + 6,
				y: row + 1,
				screenX: x + 7,
				screenY: row + 2,
				width: 60,
				height: 20,
				shift: false,
				alt: false,
				ctrl: false,
			});
			// The motion alone extends the selection, before any release.
			expect(viewport.transcript.selection.selectedText).toBe("child row 1\nchild row");
			release(terminal, x + 8, row + 2);
			expect(copied).toEqual(["child row 1\nchild row"]);
		} finally {
			ui.stop();
		}
	});

	test("clicking the jump-to-latest label scrolls the child transcript to its end", async () => {
		const { terminal, ui, viewport } = rowsFixture(60);
		ui.start();
		try {
			await terminal.waitForRender();
			viewport.transcript.scrollToStart();
			ui.renderNow();
			await terminal.waitForRender();
			expect(viewport.transcript.isShowingJumpToLatest).toBe(true);
			const row = screenRow(terminal, "Jump to latest");
			const x = terminal.getViewport()[row]!.indexOf("Jump to latest") + 1;
			press(terminal, x, row + 1);
			release(terminal, x, row + 1);
			await terminal.waitForRender();
			expect(viewport.transcript.isFollowingEnd).toBe(true);
		} finally {
			ui.stop();
		}
	});
});
