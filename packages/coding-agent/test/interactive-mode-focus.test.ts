import {
	type Component,
	Container,
	type ScrollView,
	setKeybindings,
	Text,
	TuiAltScreen,
	type TuiMouseEvent,
} from "@vanora/tui";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { renderConfigSchemas } from "../scripts/generate-schemas.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { createChatViewport, FocusableTranscriptScrollView } from "../src/modes/interactive/chat-viewport.ts";
import { AgentTranscriptView } from "../src/modes/interactive/components/agent-transcript.ts";
import { CompactionSummaryMessageComponent } from "../src/modes/interactive/components/compaction-summary-message.ts";
import { OrchestratorPanelComponent } from "../src/modes/interactive/components/orchestrator-panel.ts";
import { cycleFocusArea, escapeFocusArea, type InteractiveFocusArea } from "../src/modes/interactive/focus.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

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

describe("focus area cycling", () => {
	test("cycles input -> panel -> conversation -> input", () => {
		const availability = { panel: true, conversation: true };
		expect(cycleFocusArea("input", 1, availability)).toBe("panel");
		expect(cycleFocusArea("panel", 1, availability)).toBe("conversation");
		expect(cycleFocusArea("conversation", 1, availability)).toBe("input");
	});

	test("cycles backwards through the same order", () => {
		const availability = { panel: true, conversation: true };
		expect(cycleFocusArea("input", -1, availability)).toBe("conversation");
		expect(cycleFocusArea("conversation", -1, availability)).toBe("panel");
		expect(cycleFocusArea("panel", -1, availability)).toBe("input");
	});

	test("skips a hidden panel", () => {
		const availability = { panel: false, conversation: true };
		expect(cycleFocusArea("input", 1, availability)).toBe("conversation");
		expect(cycleFocusArea("conversation", 1, availability)).toBe("input");
		expect(cycleFocusArea("input", -1, availability)).toBe("conversation");
		expect(cycleFocusArea("conversation", -1, availability)).toBe("input");
	});

	test("stays in the editor when no other region is available", () => {
		expect(cycleFocusArea("input", 1, { panel: false, conversation: false })).toBe("input");
		expect(cycleFocusArea("panel", 1, { panel: false, conversation: false })).toBe("input");
	});

	test("Escape always targets the editor", () => {
		expect(escapeFocusArea()).toBe("input");
	});
});

describe("focus mouse and key handling", () => {
	beforeEach(() => {
		setKeybindings(new KeybindingsManager());
	});

	test("clicking the conversation focuses its scroll view", () => {
		const transcript = new FocusableTranscriptScrollView(new Text("message", 0, 0));
		expect(transcript.handleMouse(mouseEvent(3, "press"))).toBeUndefined();
		const result = transcript.handleMouse(mouseEvent(3, "click"));
		expect(result?.handled).toBe(true);
		expect(result?.focus).toBe(true);
		expect(transcript.handleMouse(mouseEvent(3, "wheel"))).toBeUndefined();
	});

	test("clicking the panel focuses it even when no agent row is hit", () => {
		const panel = new OrchestratorPanelComponent();
		const result = panel.handleMouse(mouseEvent(2));
		expect(result?.handled).toBe(true);
		expect(result?.focus).toBe(true);
	});

	test("clicking the read-only transcript focuses it", () => {
		const view = new AgentTranscriptView();
		expect(view.handleMouse(mouseEvent(0, "press"))).toBeUndefined();
		const result = view.handleMouse(mouseEvent(0, "click"));
		expect(result?.handled).toBe(true);
		expect(result?.focus).toBe(true);
	});

	test("cycles focus and returns to the editor on Escape using configured keys", () => {
		const context = createInteractiveModeContext();
		context.keybindings = new KeybindingsManager({
			"app.focus.next": "n",
			"app.focus.previous": "p",
			"app.interrupt": "q",
		});

		expect(context.ui.getFocusedComponent()).toBe(context.editor);
		context.handleFocusInput.call(context, "n");
		expect(context.ui.getFocusedComponent()).toBe(context.orchestratorPanel);
		context.handleFocusInput.call(context, "n");
		expect(context.ui.getFocusedComponent()).toBe(context.transcriptScrollView);
		context.handleFocusInput.call(context, "n");
		expect(context.ui.getFocusedComponent()).toBe(context.editor);
		context.handleFocusInput.call(context, "p");
		expect(context.ui.getFocusedComponent()).toBe(context.transcriptScrollView);

		context.handleFocusInput.call(context, "q");
		expect(context.ui.getFocusedComponent()).toBe(context.editor);
	});

	test("skips the panel when it is hidden", () => {
		const context = createInteractiveModeContext();
		context.sidebarEnabled = false;
		context.keybindings = new KeybindingsManager({ "app.focus.next": "n" });

		context.handleFocusInput.call(context, "n");

		expect(context.ui.getFocusedComponent()).toBe(context.transcriptScrollView);
	});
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
	const transcript = new FocusableTranscriptScrollView(new Text("alpha\nbeta\ngamma\ndelta", 0, 0));
	ui.setLayoutRoot(transcript);
	ui.start();
	try {
		await terminal.waitForRender();

		terminal.sendInput("\x1b[<0;1;1M");
		terminal.sendInput("\x1b[<32;4;2M");
		terminal.sendInput("\x1b[<0;4;2m");
		await terminal.waitForRender();

		expect(ui.hasActiveSelection()).toBe(true);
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

test("highlights the border of the focused pane", () => {
	let area: InteractiveFocusArea = "conversation";
	const viewport = createChatViewport({
		document: new Text("message", 0, 0),
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("input", 0, 0),
		footer: new Text("model", 0, 0),
		sidebar: new Text("side", 0, 0),
		sidebarTitle: "Panel",
		borderStyle: (text) => `\x1b[90m${text}\x1b[39m`,
		focusedBorderStyle: (text) => `\x1b[36m${text}\x1b[39m`,
		isConversationFocused: () => area === "conversation",
		isInputFocused: () => area === "input",
		isSidebarFocused: () => area === "panel",
	});
	const render = () => renderLayoutFrame(viewport.root, 120, 24, () => {}).lines;

	let lines = render();
	expect(lines[0]).toContain("\x1b[36m");
	expect(lines[0]).toContain("Chat");

	area = "input";
	lines = render();
	const inputBorder = lines.find((line) => line.includes("Input"));
	expect(inputBorder).toContain("\x1b[36m");
	expect(lines[0]).not.toContain("\x1b[36m");

	area = "panel";
	lines = render();
	expect(lines[0]).toContain("\x1b[36m");
	expect(lines[0]).toContain("Panel");
});

test("new focus bindings are part of the generated keybindings schema", () => {
	const schema = JSON.parse(renderConfigSchemas().get("schemas/keybindings.schema.json") ?? "");
	expect(schema.properties["app.focus.next"]).toBeDefined();
	expect(schema.properties["app.focus.previous"]).toBeDefined();
	expect(schema.properties["app.focus.next"].$ref).toBe("#/$defs/KeybindingValue");
	expect(schema.properties["app.focus.previous"].$ref).toBe("#/$defs/KeybindingValue");
});

interface FocusUi {
	mode: "fullscreen";
	terminal: { columns: number };
	setFocus(component: Component): void;
	getFocusedComponent(): Component | null;
	requestRender(): void;
	hasOverlay(): boolean;
}

type FocusContext = {
	keybindings: KeybindingsManager;
	ui: FocusUi;
	editor: Component;
	editorContainer: Container;
	orchestratorPanel: OrchestratorPanelComponent | undefined;
	transcriptScrollView: ScrollView | undefined;
	agentView: undefined;
	conversationStarted: boolean;
	sidebarEnabled: boolean;
	sidebarMinTerminalWidth: number;
	extensionDialogs: Array<{ component: Component }>;
	activeSelectorToken: object | undefined;
	isWorkspaceVisible(): boolean;
	isConversationFocusAvailable(): boolean;
	isPanelFocusAvailable(): boolean;
	focusAvailability(): { panel: boolean; conversation: boolean };
	componentIsWithin(root: Component | undefined, target: Component | null): boolean;
	resolveFocusArea(component: Component | null): InteractiveFocusArea | undefined;
	isFocusArea(area: InteractiveFocusArea): boolean;
	focusArea(area: InteractiveFocusArea): void;
	handleFocusInput(data: string): { consume?: boolean; data?: string } | undefined;
	isSidebarVisible(): boolean;
	closeAgentView(): void;
};

const prototype = InteractiveMode.prototype as unknown as FocusContext;

function createInteractiveModeContext(): FocusContext {
	const editor = new Text("editor", 0, 0);
	const editorContainer = new Container();
	editorContainer.addChild(editor);
	let focused: Component | null = editor;
	const ui: FocusUi = {
		mode: "fullscreen",
		terminal: { columns: 120 },
		setFocus: (component) => {
			focused = component;
		},
		getFocusedComponent: () => focused,
		requestRender: vi.fn(),
		hasOverlay: () => false,
	};
	return {
		keybindings: new KeybindingsManager(),
		ui,
		editor,
		editorContainer,
		orchestratorPanel: new OrchestratorPanelComponent(),
		transcriptScrollView: new FocusableTranscriptScrollView(new Text("message", 0, 0)),
		agentView: undefined,
		conversationStarted: true,
		sidebarEnabled: true,
		sidebarMinTerminalWidth: 100,
		extensionDialogs: [],
		activeSelectorToken: undefined,
		isWorkspaceVisible: prototype.isWorkspaceVisible,
		isConversationFocusAvailable: prototype.isConversationFocusAvailable,
		isPanelFocusAvailable: prototype.isPanelFocusAvailable,
		focusAvailability: prototype.focusAvailability,
		componentIsWithin: prototype.componentIsWithin,
		resolveFocusArea: prototype.resolveFocusArea,
		isFocusArea: prototype.isFocusArea,
		focusArea: prototype.focusArea,
		handleFocusInput: prototype.handleFocusInput,
		isSidebarVisible: prototype.isSidebarVisible,
		closeAgentView: vi.fn(),
	};
}
