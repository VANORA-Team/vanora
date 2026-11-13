import type { AgentMessage } from "@vanora/agent";
import { type Component, Container, setKeybindings, Text } from "@vanora/tui";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { t } from "../src/core/i18n/index.ts";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { HOST_CHILD } from "../src/core/session-host-state.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { AgentTranscriptView } from "../src/modes/interactive/components/agent-transcript.ts";
import type { OrchestratorPanelMetrics } from "../src/modes/interactive/components/orchestrator-panel.ts";
import { formatAssignmentStatus } from "../src/modes/interactive/components/orchestrator-panel.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

interface FocusUi {
	setFocus(component: Component): void;
	getFocusedComponent(): Component | undefined;
	requestRender(): void;
}

type AgentViewSlotContext = {
	agentView: { taskId: string; sessionId?: string; view: Component } | undefined;
	extensionDialogs: Array<{ component: Component; blocked?: unknown }>;
	activeSelectorToken: object | undefined;
	activeSelectorDispose: (() => void) | undefined;
	unsubscribe: (() => void) | undefined;
	editor: Component & { getText(): string; setText(text: string): void };
	editorContainer: Container;
	chatContainer: Container;
	transcriptHost: { show(component: Component): void };
	programStatus: { reset(): void; setBlocked(id: string, blocked?: unknown): void };
	runtimeHost: { orchestrator?: undefined };
	sessionManager: { getCwd(): string };
	session: { sessionManager: { getCwd(): string } };
	orchestratorPanel: undefined;
	/** Conversation pane of a fullscreen workspace; the slot tests leave it unset. */
	transcriptScrollView: Component | undefined;
	ui: FocusUi;
	showStatus: (message: string) => void;
	disposeActiveSelector: () => void;
	conversationFocusTarget(this: AgentViewSlotContext): Component | undefined;
	openAgentView(this: AgentViewSlotContext, taskId: string): void;
	closeAgentView(this: AgentViewSlotContext): void;
	openMainSession(this: AgentViewSlotContext): void;
	showTopExtensionDialog(this: AgentViewSlotContext): void;
	setEditorSlot(this: AgentViewSlotContext, component: Component, focus?: Component): void;
	restoreEditorSlot(this: AgentViewSlotContext, editor?: Component): void;
	showAgentViewSlot(this: AgentViewSlotContext): void;
	isInputFrameVisible(this: AgentViewSlotContext): boolean;
	refreshAgentView(this: AgentViewSlotContext): void;
	renderAgentMessages(
		this: AgentViewSlotContext,
		target: AgentTranscriptView,
		messages: readonly AgentMessage[],
		cwd: string,
	): void;
	rebindCurrentSession(this: AgentViewSlotContext, options?: { renderBeforeBind?: boolean }): Promise<void>;
	applyRuntimeSettings(this: AgentViewSlotContext): void;
	bindOrchestratorPanel(this: AgentViewSlotContext): void;
	bindCurrentSessionExtensions(this: AgentViewSlotContext): Promise<void>;
	updateAvailableProviderCount(this: AgentViewSlotContext): void;
	updateEditorBorderColor(this: AgentViewSlotContext): void;
	configureEditorSelection(this: AgentViewSlotContext, editor: Component): void;
	updateTerminalTitle(this: AgentViewSlotContext): void;
	subscribeToAgent(this: AgentViewSlotContext): void;
};

const prototype = InteractiveMode.prototype as unknown as AgentViewSlotContext;

type CustomEditorSlotContext = AgentViewSlotContext & {
	editorComponentFactory: unknown;
	defaultEditor: AgentViewSlotContext["editor"] & {
		getPaddingX(): number;
		getAutocompleteMaxVisible(): number;
		borderColor?: string;
	};
	keybindings: KeybindingsManager;
	autocompleteProvider: undefined;
	activeStatusIndicator: undefined;
	statusContainer: Container;
};

type ReloadSlotContext = AgentViewSlotContext & {
	hideThinkingBlock: boolean;
	outputPad: number;
	settingsManager: { getHideThinkingBlock(): boolean; getOutputPad(): 0 | 1 };
	rebuildChatFromMessages(): void;
	customHeader?: unknown;
	builtInHeader?: unknown;
	toolOutputExpanded: boolean;
	applyRuntimeSettings(): void;
	themeController: { applyFromSettings(): Promise<void> };
	setupAutocompleteProvider(): void;
	setupExtensionShortcuts(runner: unknown): void;
	showLoadedResources(options: unknown): void;
	maybeSaveImplicitProjectTrustAfterReload(): boolean;
	resetExtensionUI(): void;
	showError(message: string): void;
	session: AgentViewSlotContext["session"] & {
		isStreaming: boolean;
		isCompacting: boolean;
		reload(options?: { beforeSessionStart?: () => void | Promise<void> }): Promise<void>;
		resourceLoader: { getThemes(): { themes: [] } };
		extensionRunner: unknown;
		modelRuntime: { getError(): string | undefined };
	};
};

type MetricsSession = {
	getRequestMetrics():
		| { ttftMs?: number; contextPercent?: number; tokensPerSecond?: number; outputTokens: number }
		| undefined;
	getContextUsage(): { percent: number | null } | undefined;
	getSessionStats(): { tokens: { input: number; cacheRead: number; cacheWrite: number } };
	sessionManager: { getBranchVersion(): string };
};

type MetricsContext = {
	agentView: { taskId: string } | undefined;
	readonly session: MetricsSession;
	runtimeHost: {
		session: MetricsSession;
		orchestrator: {
			scheduler: {
				list(): Array<{
					id: string;
					agentId?: string;
					request: { role: string; task: string };
					status: "running";
				}>;
				host: { session(agentId: string): MetricsSession };
			};
		};
	};
};

type InteractiveModePrototype = AgentViewSlotContext & {
	setCustomEditorComponent(this: CustomEditorSlotContext, factory: unknown): void;
	handleReloadCommand(this: ReloadSlotContext): Promise<void>;
	currentSessionMetrics(this: MetricsContext): OrchestratorPanelMetrics | undefined;
};

const modePrototype = InteractiveMode.prototype as unknown as InteractiveModePrototype;

function createUi(): FocusUi {
	let focused: Component | undefined;
	return {
		setFocus: (component) => {
			focused = component;
		},
		getFocusedComponent: () => focused,
		requestRender: () => {},
	};
}

function createContext(): AgentViewSlotContext {
	const editorContainer = new Container();
	const editor = Object.assign(new Text("editor", 0, 0), {
		getText: () => "",
		setText: () => {},
	});
	editorContainer.addChild(editor);
	const session = { sessionManager: { getCwd: () => "/tmp" } };
	return {
		agentView: undefined,
		extensionDialogs: [],
		activeSelectorToken: undefined,
		activeSelectorDispose: undefined,
		unsubscribe: undefined,
		editor,
		editorContainer,
		chatContainer: new Container(),
		transcriptHost: { show: vi.fn() },
		programStatus: { reset: vi.fn(), setBlocked: vi.fn() },
		runtimeHost: { orchestrator: undefined },
		sessionManager: session.sessionManager,
		session,
		orchestratorPanel: undefined,
		transcriptScrollView: undefined,
		ui: createUi(),
		showStatus: vi.fn(),
		disposeActiveSelector: vi.fn(),
		conversationFocusTarget: prototype.conversationFocusTarget,
		openAgentView: prototype.openAgentView,
		closeAgentView: prototype.closeAgentView,
		openMainSession: prototype.openMainSession,
		showTopExtensionDialog: prototype.showTopExtensionDialog,
		setEditorSlot: prototype.setEditorSlot,
		restoreEditorSlot: prototype.restoreEditorSlot,
		showAgentViewSlot: prototype.showAgentViewSlot,
		isInputFrameVisible: prototype.isInputFrameVisible,
		refreshAgentView: prototype.refreshAgentView,
		renderAgentMessages: vi.fn(),
		rebindCurrentSession: prototype.rebindCurrentSession,
		applyRuntimeSettings: vi.fn(),
		bindOrchestratorPanel: vi.fn(),
		bindCurrentSessionExtensions: async () => {},
		updateAvailableProviderCount: vi.fn(),
		updateEditorBorderColor: vi.fn(),
		configureEditorSelection: prototype.configureEditorSelection,
		updateTerminalTitle: vi.fn(),
		subscribeToAgent: vi.fn(),
	};
}

describe("InteractiveMode read-only agent view slot", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
	});

	it("keeps the read-only slot when an extension dialog closes while the view is open", () => {
		const context = createContext();
		context.openAgentView.call(context, "task-1");
		const view = context.agentView?.view;
		expect(view).toBeDefined();

		const dialog = new Text("dialog", 0, 0);
		context.extensionDialogs.push({ component: dialog });
		context.showTopExtensionDialog.call(context);
		// A dialog arriving under an open view parks: it stays in the stack unrendered, the slot
		// keeps the view.
		expect(context.editorContainer.children).not.toContain(dialog);
		expect(context.ui.getFocusedComponent()).toBe(view);

		context.extensionDialogs.length = 0;
		context.showTopExtensionDialog.call(context);

		expect(context.editorContainer.children).not.toContain(context.editor);
		expect(context.agentView?.view).toBe(view);
		expect(context.ui.getFocusedComponent()).toBe(view);
	});

	it("switches directly from one selected agent transcript to another", () => {
		const context = createContext();
		context.openAgentView.call(context, "task-a");
		const firstView = context.agentView?.view;

		context.openAgentView.call(context, "task-b");

		expect(context.agentView?.taskId).toBe("task-b");
		expect(context.agentView?.view).not.toBe(firstView);
		expect(context.transcriptHost.show).toHaveBeenLastCalledWith(context.agentView?.view);
		expect(context.ui.getFocusedComponent()).toBe(context.agentView?.view);
	});

	it("refuses to open while a selector owns the editor slot", () => {
		const context = createContext();
		context.activeSelectorToken = {};

		context.openAgentView.call(context, "task-1");

		expect(context.agentView).toBeUndefined();
		expect(context.showStatus).toHaveBeenCalledWith(t("orchestrator.agentView.busy"));
	});

	it("keeps the read-only slot when a custom editor is installed", () => {
		const context = createContext() as CustomEditorSlotContext;
		context.editorComponentFactory = undefined;
		context.defaultEditor = Object.assign(context.editor, {
			getPaddingX: () => 1,
			getAutocompleteMaxVisible: () => 10,
			borderColor: undefined,
		});
		context.keybindings = new KeybindingsManager();
		context.autocompleteProvider = undefined;
		context.activeStatusIndicator = undefined;
		context.statusContainer = new Container();
		context.openAgentView.call(context, "task-1");
		const view = context.agentView?.view;

		const customEditor = Object.assign(new Text("custom", 0, 0), {
			getText: () => "",
			setText: () => {},
		});
		modePrototype.setCustomEditorComponent.call(context, () => customEditor);

		expect(context.editorContainer.children).not.toContain(customEditor);
		expect(context.editorContainer.children).toHaveLength(0);
		expect(context.isInputFrameVisible.call(context)).toBe(false);
		expect(context.ui.getFocusedComponent()).toBe(view);
	});

	it("keeps the read-only slot when the reload box is dismissed", async () => {
		const context = createContext() as ReloadSlotContext;
		Object.assign(context, {
			hideThinkingBlock: false,
			outputPad: 1,
			settingsManager: { getHideThinkingBlock: () => false, getOutputPad: () => 1 },
			rebuildChatFromMessages: vi.fn(),
			customHeader: undefined,
			builtInHeader: undefined,
			toolOutputExpanded: false,
			applyRuntimeSettings: vi.fn(),
			themeController: { applyFromSettings: async () => {} },
			setupAutocompleteProvider: vi.fn(),
			setupExtensionShortcuts: vi.fn(),
			showLoadedResources: vi.fn(),
			maybeSaveImplicitProjectTrustAfterReload: () => false,
			resetExtensionUI: vi.fn(),
			showError: vi.fn(),
		});
		Object.assign(context.session, {
			isStreaming: false,
			isCompacting: false,
			reload: async (options?: { beforeSessionStart?: () => void | Promise<void> }) => {
				await options?.beforeSessionStart?.();
				context.openAgentView.call(context, "task-1");
			},
			resourceLoader: { getThemes: () => ({ themes: [] }) },
			extensionRunner: {},
			modelRuntime: { getError: () => undefined },
		});

		await modePrototype.handleReloadCommand.call(context);

		const view = context.agentView?.view;
		expect(view).toBeDefined();
		expect(context.editorContainer.children).not.toContain(context.editor);
		expect(context.editorContainer.children).toHaveLength(0);
		expect(context.isInputFrameVisible.call(context)).toBe(false);
		expect(context.ui.getFocusedComponent()).toBe(view);
	});

	it("closes the view and restores the editor when the session is replaced", async () => {
		const context = createContext();
		context.openAgentView.call(context, "task-1");

		await context.rebindCurrentSession.call(context);

		expect(context.agentView).toBeUndefined();
		expect(context.editorContainer.children.at(-1)).toBe(context.editor);
		expect(context.ui.getFocusedComponent()).toBe(context.editor);
		expect(context.transcriptHost.show).toHaveBeenCalledWith(context.chatContainer);
	});

	it("returns to the main session from the panel entry", () => {
		const context = createContext();
		context.openAgentView.call(context, "task-1");
		expect(context.agentView).toBeDefined();

		context.openMainSession.call(context);

		expect(context.agentView).toBeUndefined();
		expect(context.transcriptHost.show).toHaveBeenCalledWith(context.chatContainer);
		expect(context.editorContainer.children.at(-1)).toBe(context.editor);
		expect(context.ui.getFocusedComponent()).toBe(context.editor);
	});

	it("hides the input frame while the read-only view is open and restores it on the way back", () => {
		const context = createContext();
		expect(context.isInputFrameVisible.call(context)).toBe(true);

		context.openAgentView.call(context, "task-1");
		expect(context.isInputFrameVisible.call(context)).toBe(false);

		const requestRender = vi.fn();
		context.ui.requestRender = requestRender;
		context.closeAgentView.call(context);

		expect(context.isInputFrameVisible.call(context)).toBe(true);
		expect(requestRender).toHaveBeenCalled();
	});

	it("keeps the input frame hidden while a dialog parks under the view", () => {
		const context = createContext();
		context.openAgentView.call(context, "task-1");
		context.extensionDialogs.push({ component: new Text("dialog", 0, 0) });

		// The parked dialog is unrendered, so the frame still counts as hidden.
		expect(context.isInputFrameVisible.call(context)).toBe(false);

		context.extensionDialogs.length = 0;
		expect(context.isInputFrameVisible.call(context)).toBe(false);
	});

	it("keeps the main conversation untouched when no child view is open", () => {
		const context = createContext();

		context.openMainSession.call(context);

		expect(context.transcriptHost.show).not.toHaveBeenCalled();
		expect(context.agentView).toBeUndefined();
	});
});

describe("InteractiveMode orchestrator panel metrics", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
	});

	it("refreshes the panel when the read-only view opens and closes", () => {
		const context = createContext();
		const refresh = vi.fn();
		Object.assign(context, { orchestratorPanel: { refresh } });

		context.openAgentView.call(context, "task-1");
		expect(refresh).toHaveBeenCalledTimes(1);

		context.closeAgentView.call(context);
		expect(refresh).toHaveBeenCalledTimes(2);
	});

	it("shows the root session metrics in the main view", () => {
		const context = createMetricsContext();

		expect(modePrototype.currentSessionMetrics.call(context)).toEqual({
			ttftMs: 120,
			contextPercent: 8,
			tokensPerSecond: 30,
			cacheHitRate: 90,
		});
	});

	it("switches to the child session metrics while the read-only view is open", () => {
		const context = createMetricsContext();
		context.agentView = { taskId: "task-1" };

		expect(modePrototype.currentSessionMetrics.call(context)).toEqual({
			ttftMs: 45,
			contextPercent: 22,
			tokensPerSecond: 12,
			cacheHitRate: 25,
		});
	});

	it("restores the root session metrics after the read-only view closes", () => {
		const context = createMetricsContext();
		context.agentView = { taskId: "task-1" };
		expect(modePrototype.currentSessionMetrics.call(context)).toMatchObject({ ttftMs: 45, cacheHitRate: 25 });

		context.agentView = undefined;

		expect(modePrototype.currentSessionMetrics.call(context)).toEqual({
			ttftMs: 120,
			contextPercent: 8,
			tokensPerSecond: 30,
			cacheHitRate: 90,
		});
	});

	it("falls back to session context usage when no request metrics exist", () => {
		const context = createMetricsContext();
		context.runtimeHost.session = metricsSession("fallback", { percent: 37 });

		expect(modePrototype.currentSessionMetrics.call(context)).toEqual({
			ttftMs: undefined,
			contextPercent: 37,
			tokensPerSecond: undefined,
			// No billed prompt tokens yet, so there is no hit rate to report.
			cacheHitRate: undefined,
		});
	});

	it.each(["completed", "cancelled"] as const)("loads persisted history for a %s agent", (status) => {
		const context = createContext();
		const history = [{ role: "user", content: "persisted history" }] as unknown as AgentMessage[];
		const manager = {
			getSessionId: () => "agent-1",
			getCwd: () => "/agent",
			buildSessionProjection: () => ({ messages: history }),
		};
		const open = vi.spyOn(SessionManager, "open").mockReturnValue(manager as SessionManager);
		const parentSessionManager = {
			getCwd: () => "/parent",
			getEntries: () => [
				{ type: "custom", customType: HOST_CHILD, data: { id: "agent-1", path: "/agent/session.jsonl" } },
			],
		};
		Object.assign(context, {
			sessionManager: parentSessionManager,
			runtimeHost: {
				orchestrator: {
					// The deleted agent no longer has a sidebar row, so the header must come from the assignment.
					deletedAgents: () => new Set(["agent-1"]),
					scheduler: {
						list: () => [
							{
								id: "task-1",
								agentId: "agent-1",
								request: { role: "worker", task: "historical work" },
								status,
							},
						],
						host: {
							session: () => {
								throw new Error("Session is closed: agent-1");
							},
							inspect: () => ({ closed: true }),
						},
					},
				},
			},
		});
		const setContent = vi.spyOn(AgentTranscriptView.prototype, "setContent");

		try {
			context.agentView = { taskId: "task-1", view: new AgentTranscriptView() };
			context.refreshAgentView.call(context);

			expect(open).toHaveBeenCalledWith("/agent/session.jsonl");
			expect(setContent.mock.calls.at(-1)?.[0].body).toEqual({ kind: "messages", messages: history });
			expect(setContent.mock.calls.at(-1)?.[0].title).toContain("historical work");
			expect(setContent.mock.calls.at(-1)?.[0].title).toContain(formatAssignmentStatus(status));
		} finally {
			open.mockRestore();
			setContent.mockRestore();
		}
	});

	it("uses the unavailable fallback when persisted history cannot be opened", () => {
		const context = createContext();
		const open = vi.spyOn(SessionManager, "open").mockImplementation(() => {
			throw new Error("missing session file");
		});
		Object.assign(context, {
			sessionManager: {
				getCwd: () => "/parent",
				getEntries: () => [
					{ type: "custom", customType: HOST_CHILD, data: { id: "agent-1", path: "/missing/session.jsonl" } },
				],
			},
			runtimeHost: {
				orchestrator: {
					deletedAgents: () => new Set<string>(),
					scheduler: {
						list: () => [
							{
								id: "task-1",
								agentId: "agent-1",
								request: { role: "worker", task: "historical work" },
								status: "cancelled",
							},
						],
						host: {
							session: () => {
								throw new Error("closed");
							},
						},
					},
				},
			},
		});
		const setContent = vi.spyOn(AgentTranscriptView.prototype, "setContent");

		try {
			context.agentView = { taskId: "task-1", view: new AgentTranscriptView() };
			context.refreshAgentView.call(context);
			expect(setContent.mock.calls.at(-1)?.[0].body.kind).toBe("missing");
		} finally {
			open.mockRestore();
			setContent.mockRestore();
		}
	});

	it("does not use closed transcript recovery for footer metrics", () => {
		const context = createMetricsContext();
		context.agentView = { taskId: "task-1" };
		context.runtimeHost.orchestrator.scheduler.host.session = () => {
			throw new Error("Session is closed: agent-1");
		};

		expect(modePrototype.currentSessionMetrics.call(context)).toBeUndefined();
	});

	it("shows placeholders when the open agent has no child session", () => {
		const context = createMetricsContext();
		context.agentView = { taskId: "task-1" };
		context.runtimeHost.orchestrator.scheduler.list = () => [];

		expect(modePrototype.currentSessionMetrics.call(context)).toBeUndefined();
	});
});

/** Stand-in session for the panel metrics; the hit rate comes from the same token totals /session reports. */
function metricsSession(
	id: string,
	values: {
		ttftMs?: number;
		contextPercent?: number;
		tokensPerSecond?: number;
		percent?: number | null;
		/** Billed prompt tokens: the hit rate is cacheRead over input + cacheRead + cacheWrite. */
		tokens?: { input: number; cacheRead: number; cacheWrite: number };
	},
): MetricsSession {
	const hasRequestMetrics =
		values.ttftMs !== undefined || values.contextPercent !== undefined || values.tokensPerSecond !== undefined;
	const tokens = values.tokens ?? { input: 0, cacheRead: 0, cacheWrite: 0 };
	return {
		getRequestMetrics: () =>
			hasRequestMetrics
				? {
						ttftMs: values.ttftMs,
						contextPercent: values.contextPercent,
						tokensPerSecond: values.tokensPerSecond,
						outputTokens: 1,
					}
				: undefined,
		getContextUsage: () => (values.percent === undefined ? undefined : { percent: values.percent }),
		getSessionStats: () => ({ tokens }),
		sessionManager: { getBranchVersion: () => `${id}:${tokens.input}:${tokens.cacheRead}:${tokens.cacheWrite}` },
	};
}

function createMetricsContext(): MetricsContext {
	const root = metricsSession("root", {
		ttftMs: 120,
		contextPercent: 8,
		tokensPerSecond: 30,
		tokens: { input: 1000, cacheRead: 9000, cacheWrite: 0 },
	});
	const child = metricsSession("child", {
		ttftMs: 45,
		contextPercent: 22,
		tokensPerSecond: 12,
		tokens: { input: 3000, cacheRead: 1000, cacheWrite: 0 },
	});
	const runtimeHost: MetricsContext["runtimeHost"] = {
		session: root,
		orchestrator: {
			scheduler: {
				list: () => [
					{
						id: "task-1",
						agentId: "agent-1",
						request: { role: "worker", task: "fix the parser" },
						status: "running",
					},
				],
				host: {
					session: (agentId) => {
						if (agentId !== "agent-1") throw new Error(`unknown agent ${agentId}`);
						return child;
					},
				},
			},
		},
	};
	return {
		agentView: undefined,
		// Mirrors the private `session` getter the implementation reads.
		get session() {
			return runtimeHost.session;
		},
		runtimeHost,
	};
}
