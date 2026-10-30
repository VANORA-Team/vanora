import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { UserMessage } from "vanora/ai";
import { Container, type MarkdownTheme, Text } from "vanora/tui";
import { describe, expect, it, vi } from "vitest";
import type { AgentSessionEvent } from "../src/core/agent-session.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { SessionSidebarComponent } from "../src/modes/interactive/components/session-sidebar.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { getMarkdownTheme, initTheme } from "../src/modes/interactive/theme/theme.ts";

type SubmitContext = {
	conversationStarted: boolean;
	chatContainer: Container;
	ui: { mode: "fullscreen" };
	startConversation(this: SubmitContext, text?: string): void;
	getMarkdownThemeWithSettings: () => MarkdownTheme;
	getUserMessageText: (message: UserMessage) => string;
	getMarkdownTransformers: () => [];
	messageTerminalColumns: () => number;
	outputPad: number;
	defaultEditor: { onSubmit?: (text: string) => void };
	editor: {
		addToHistory?: (text: string) => void;
		setText: (text: string) => void;
	};
	session: {
		isCompacting: boolean;
		isStreaming: boolean;
		isBashRunning: boolean;
		prompt: (text: string, options?: unknown) => Promise<void>;
	};
	flushPendingBashComponents: () => void;
	onInputCallback?: (text: string) => void;
	pendingUserInputs: string[];
};

type InputContext = {
	onInputCallback?: (text: string) => void;
	pendingUserInputs: string[];
};

type StartupSubmitContext = {
	editor: { setText: (text: string) => void };
	showStatus: (message: string) => void;
};

type MessageEndContext = {
	isInitialized: boolean;
	footer: { invalidate: () => void };
	programStatus: { handleEvent: (event: AgentSessionEvent) => void };
	sessionManager: SessionManager;
	sessionSidebar: SessionSidebarComponent;
};

type InteractiveModePrivate = {
	handleEvent(this: MessageEndContext, event: AgentSessionEvent): Promise<void>;
	handleStartupSubmit(this: StartupSubmitContext, text: string): void;
	setupEditorSubmitHandler(this: SubmitContext): void;
	startConversation(this: SubmitContext, text?: string): void;
	getUserMessageText(message: UserMessage): string;
	addMessageToChat(this: SubmitContext, message: UserMessage): void;
	getUserInput(this: InputContext): Promise<string>;
};

const interactiveModePrototype = InteractiveMode.prototype as unknown as InteractiveModePrivate;

function createSubmitContext(): SubmitContext {
	initTheme("dark", false);
	return {
		conversationStarted: false,
		chatContainer: new Container(),
		ui: { mode: "fullscreen" },
		startConversation: interactiveModePrototype.startConversation,
		getMarkdownThemeWithSettings: getMarkdownTheme,
		getUserMessageText: interactiveModePrototype.getUserMessageText,
		getMarkdownTransformers: () => [],
		messageTerminalColumns: () => 120,
		outputPad: 1,
		defaultEditor: {},
		editor: {
			addToHistory: vi.fn(),
			setText: vi.fn(),
		},
		session: {
			isCompacting: false,
			isStreaming: false,
			isBashRunning: false,
			prompt: vi.fn(async () => {}),
		},
		flushPendingBashComponents: vi.fn(),
		pendingUserInputs: [],
	};
}

describe("InteractiveMode startup input", () => {
	it("restores a prompt submitted while managed-tool setup is running", () => {
		const context: StartupSubmitContext = {
			editor: { setText: vi.fn() },
			showStatus: vi.fn(),
		};

		interactiveModePrototype.handleStartupSubmit.call(context, "early prompt");

		expect(context.editor.setText).toHaveBeenCalledWith("early prompt");
		expect(context.showStatus).toHaveBeenCalledWith("Startup is still in progress");
	});

	it("queues a normal prompt submitted before the input callback is installed", async () => {
		const context = createSubmitContext();
		interactiveModePrototype.setupEditorSubmitHandler.call(context);

		await context.defaultEditor.onSubmit?.(" early prompt ");

		expect(context.pendingUserInputs).toEqual(["early prompt"]);
		expect(context.flushPendingBashComponents).toHaveBeenCalledTimes(1);
		expect(context.editor.addToHistory).toHaveBeenCalledWith("early prompt");
	});

	it("leaves the landing page as soon as a message is submitted, before the provider accepts it", async () => {
		const context = createSubmitContext();
		const submitted: string[] = [];
		context.chatContainer.addChild(new Text("startup resource listing", 0, 0));
		context.onInputCallback = (text) => {
			expect(context.conversationStarted).toBe(true);
			submitted.push(text);
		};
		interactiveModePrototype.setupEditorSubmitHandler.call(context);
		await context.defaultEditor.onSubmit?.("hello");
		expect(context.conversationStarted).toBe(true);
		expect(submitted).toEqual(["hello"]);
		const rendered = context.chatContainer.render(90).join("\n");
		expect(rendered).toContain("hello");
		expect(rendered).not.toContain("startup resource listing");
	});

	it.each([
		["/settings", "showSettingsSelector"],
		["/scoped-models", "showModelsSelector"],
		["/model", "showModelSelector"],
		["/thinking", "showThinkingSelector"],
		["/trust", "showTrustSelector"],
		["/resume", "showSessionSelector"],
	])("keeps %s in the landing-page input instead of opening the conversation view", async (command, method) => {
		const open = vi.fn();
		const context = Object.assign(createSubmitContext(), { [method]: open });
		interactiveModePrototype.setupEditorSubmitHandler.call(context);

		await context.defaultEditor.onSubmit?.(command);

		expect(open).toHaveBeenCalledOnce();
		expect(context.conversationStarted).toBe(false);
		expect(context.pendingUserInputs).toEqual([]);
		expect(context.session.prompt).not.toHaveBeenCalled();
		expect(context.editor.setText).toHaveBeenCalledWith("");
	});

	it("still opens the conversation view for commands with transcript output", async () => {
		const handleSessionCommand = vi.fn();
		const context = Object.assign(createSubmitContext(), { handleSessionCommand });
		interactiveModePrototype.setupEditorSubmitHandler.call(context);

		await context.defaultEditor.onSubmit?.("/session");

		expect(handleSessionCommand).toHaveBeenCalledOnce();
		expect(context.conversationStarted).toBe(true);
		expect(context.pendingUserInputs).toEqual([]);
	});

	it("replaces the submitted user message when the session accepts it, without displaying it twice", async () => {
		const context = createSubmitContext();
		interactiveModePrototype.setupEditorSubmitHandler.call(context);
		await context.defaultEditor.onSubmit?.("hello");
		interactiveModePrototype.addMessageToChat.call(context, { role: "user", content: "hello", timestamp: 0 });
		expect(context.chatContainer.render(90).join("\n").match(/hello/g)).toHaveLength(1);
	});

	it("syncs a new session's first user message after persistence without reloading the sidebar", async () => {
		initTheme("dark", false);
		const sessionDir = mkdtempSync(join(tmpdir(), "vanora-sidebar-first-message-"));
		try {
			const sessionManager = SessionManager.create(sessionDir, sessionDir);
			const loader = vi.fn(async () => []);
			const sidebar = new SessionSidebarComponent(loader);
			await sidebar.refresh();
			sidebar.setCurrentSession(sessionManager.getSessionInfo());
			const onUpdate = vi.fn();
			sidebar.onUpdate = onUpdate;
			const context: MessageEndContext = {
				isInitialized: true,
				footer: { invalidate: vi.fn() },
				programStatus: { handleEvent: vi.fn() },
				sessionManager,
				sessionSidebar: sidebar,
			};
			const message: UserMessage = { role: "user", content: "first prompt", timestamp: Date.now() };

			// AgentSession dispatches message_end before appending the message to SessionManager.
			const handled = interactiveModePrototype.handleEvent.call(context, { type: "message_end", message });
			expect(sidebar.render(60).join("\n")).not.toContain("first prompt");
			sessionManager.appendMessage(message);
			await handled;

			const row = sidebar.render(60).find((line) => line.includes("first prompt"));
			expect(row).toContain("›");
			expect(onUpdate).toHaveBeenCalledOnce();
			expect(loader).toHaveBeenCalledOnce();
			const onSelect = vi.fn();
			sidebar.onSelect = onSelect;
			sidebar.handleInput("\r");
			expect(onSelect).toHaveBeenCalledWith(sessionManager.getSessionFile());
		} finally {
			rmSync(sessionDir, { recursive: true, force: true });
		}
	});

	it("keeps the landing page for an empty submission", async () => {
		const context = createSubmitContext();
		interactiveModePrototype.setupEditorSubmitHandler.call(context);
		await context.defaultEditor.onSubmit?.("  ");
		expect(context.conversationStarted).toBe(false);
		expect(context.pendingUserInputs).toEqual([]);
	});

	it("returns queued startup input before installing a new input callback", async () => {
		const context: InputContext = {
			pendingUserInputs: ["queued prompt"],
		};

		await expect(interactiveModePrototype.getUserInput.call(context)).resolves.toBe("queued prompt");
		expect(context.onInputCallback).toBeUndefined();
		expect(context.pendingUserInputs).toEqual([]);
	});
});
