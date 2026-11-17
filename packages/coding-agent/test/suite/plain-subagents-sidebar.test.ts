import { join } from "node:path";
import { setKeybindings, stripTerminalSequences } from "@vanora/tui";
import type { FauxResponseStep } from "vanora/ai/compat";
import { fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderLayoutFrame } from "../../../tui/src/layout.ts";
import { AgentSessionRuntime } from "../../src/core/agent-session-runtime.ts";
import { setLocale } from "../../src/core/i18n/index.ts";
import { KeybindingsManager } from "../../src/core/keybindings.ts";
import { SessionHost } from "../../src/core/session-host.ts";
import { HOST_CHILD } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import type { TodoItem } from "../../src/core/todo.ts";
import { AgentTranscriptView } from "../../src/modes/interactive/components/agent-transcript.ts";
import type { OrchestratorPanelAgent } from "../../src/modes/interactive/components/orchestrator-panel.ts";
import { OrchestratorPanelComponent, statusMarker } from "../../src/modes/interactive/components/orchestrator-panel.ts";
import { InteractiveMode } from "../../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../../src/modes/interactive/theme/theme.ts";
import { createHarness, getMessageText, type Harness, type HarnessOptions } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];
const runtimes: AgentSessionRuntime[] = [];

afterEach(async () => {
	for (const runtime of runtimes.splice(0)) await runtime.dispose();
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(sessionManager?: SessionManager, childOptions?: HarnessOptions) {
	const root = await createHarness({ sessionManager });
	harnesses.push(root);
	const children: Harness[] = [];
	const host = new SessionHost({
		createSession: async ({ sessionManager: childManager }) => {
			const child = await createHarness({ ...childOptions, sessionManager: childManager });
			harnesses.push(child);
			children.push(child);
			return child.session;
		},
	});
	hosts.push(host);
	host.attach(root.session);
	return { root, host, children };
}

async function setupPersisted() {
	const storage = await createHarness();
	harnesses.push(storage);
	const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
	return setup(manager);
}

/** A response that stays pending until the session aborts, so a child stays running in the sidebar. */
function runningResponse(): FauxResponseStep {
	return (_context, options) =>
		new Promise((resolve) => {
			const finish = () => resolve(fauxAssistantMessage("", { stopReason: "aborted" }));
			if (options?.signal?.aborted) {
				finish();
				return;
			}
			options?.signal?.addEventListener("abort", finish, { once: true });
		});
}

function appendUserMessage(child: Harness, text: string): void {
	child.sessionManager.appendMessage({
		role: "user",
		content: [{ type: "text", text }],
		timestamp: Date.now(),
	});
}

function appendTodos(child: Harness, todos: TodoItem[]): void {
	child.sessionManager.appendMessage({
		role: "toolResult",
		toolCallId: "todo-call",
		toolName: "todo",
		content: [],
		details: { todos: todos.map((todo) => ({ content: todo.content, status: todo.status })) },
		isError: false,
		timestamp: Date.now(),
	});
}

type PlainSidebarContext = {
	runtimeHost: {
		session: Harness["session"];
		subagentHost: SessionHost | undefined;
		orchestrator: undefined;
	};
	session: Harness["session"];
	sessionManager: SessionManager;
	agentView:
		| {
				taskId: string;
				sessionId?: string;
				view: AgentTranscriptView;
		  }
		| undefined;
	orchestratorPanel:
		| {
				refresh(): void;
				setWorktreeProvider(provider: unknown, isInUse: unknown): void;
		  }
		| undefined;
	orchestratorPanelUnsubscribes: Array<() => void>;
	orchestratorPanelHostUnsubscribe: (() => void) | undefined;
	orchestratorPanelRefreshTimer: ReturnType<typeof setTimeout> | undefined;
	todoSnapshotCache: WeakMap<SessionManager, { version: string; todos: TodoItem[] }>;
	attentionTracker: { reset(): void };
	refreshAgentView: () => void;
	ui: { requestRender(): void };
	showError: (message: string) => void;
	collectOrchestratorAgents: (this: PlainSidebarContext) => PlainAgent[];
	cancelOrchestratorAgent: (this: PlainSidebarContext, taskId: string) => void;
	deleteOrchestrationNode: (
		this: PlainSidebarContext,
		target: { taskId?: string; worktreeId?: string; assignmentId?: string },
	) => Promise<void>;
	bindOrchestratorPanel: (this: PlainSidebarContext) => void;
	scheduleOrchestratorPanelRefresh: (this: PlainSidebarContext) => void;
	refreshAgentViewInternal: (this: PlainSidebarContext) => void;
	todosForSession: (this: PlainSidebarContext, manager: SessionManager) => TodoItem[];
};

type PlainAgent = OrchestratorPanelAgent;

const prototype = InteractiveMode.prototype as unknown as {
	collectOrchestratorAgents(this: PlainSidebarContext): PlainAgent[];
	cancelOrchestratorAgent(this: PlainSidebarContext, taskId: string): void;
	deleteOrchestrationNode(
		this: PlainSidebarContext,
		target: { taskId?: string; worktreeId?: string; assignmentId?: string },
	): Promise<void>;
	bindOrchestratorPanel(this: PlainSidebarContext): void;
	scheduleOrchestratorPanelRefresh(this: PlainSidebarContext): void;
	refreshAgentView(this: PlainSidebarContext): void;
	todosForSession(this: PlainSidebarContext, manager: SessionManager): TodoItem[];
};

function createContext(root: Harness, host: SessionHost): PlainSidebarContext {
	const panel = {
		refresh: vi.fn(),
		setWorktreeProvider: vi.fn(),
	};
	const context: PlainSidebarContext = {
		runtimeHost: { session: root.session, subagentHost: host, orchestrator: undefined },
		session: root.session,
		sessionManager: root.sessionManager,
		agentView: undefined,
		orchestratorPanel: panel,
		orchestratorPanelUnsubscribes: [],
		orchestratorPanelHostUnsubscribe: undefined,
		orchestratorPanelRefreshTimer: undefined,
		todoSnapshotCache: new WeakMap(),
		attentionTracker: { reset: vi.fn() },
		refreshAgentView: vi.fn(),
		ui: { requestRender: vi.fn() },
		showError: vi.fn(),
		collectOrchestratorAgents: prototype.collectOrchestratorAgents,
		cancelOrchestratorAgent: prototype.cancelOrchestratorAgent,
		deleteOrchestrationNode: prototype.deleteOrchestrationNode,
		bindOrchestratorPanel: prototype.bindOrchestratorPanel,
		scheduleOrchestratorPanelRefresh: prototype.scheduleOrchestratorPanelRefresh,
		refreshAgentViewInternal: prototype.refreshAgentView,
		todosForSession: prototype.todosForSession,
	};
	return context;
}

function runtimeServices(root: Harness) {
	return {
		cwd: root.sessionManager.getCwd(),
		agentDir: root.tempDir,
		settingsManager: root.settingsManager,
		modelRuntime: root.session.modelRuntime,
		resourceLoader: root.session.resourceLoader,
		diagnostics: [],
	};
}

describe("plain subagent sidebar", () => {
	beforeEach(() => {
		initTheme("dark", false);
		setKeybindings(new KeybindingsManager());
		setLocale("en");
	});

	it("lists running and idle plain children with their name, first message, or id", async () => {
		const { root, host, children } = await setup();
		const running = await host.create({ parentId: root.session.sessionId });
		const idleWithMessage = await host.create({ parentId: root.session.sessionId });
		const idleWithoutLabel = await host.create({ parentId: root.session.sessionId });

		children[0].session.setSessionName("Named Worker");
		appendTodos(children[0], [
			{ content: "read the failure", status: "completed" },
			{ content: "apply the fix", status: "in_progress" },
		]);
		children[0].setResponses([runningResponse()]);
		await host.send(running.id, "hold this open");
		appendUserMessage(children[1], "  first   user\nmessage  ");

		const context = createContext(root, host);
		const rows = context.collectOrchestratorAgents.call(context);

		expect(rows.map((row) => row.taskId)).toEqual([running.id, idleWithMessage.id, idleWithoutLabel.id]);
		const runningRow = rows.find((row) => row.taskId === running.id);
		expect(runningRow).toMatchObject({
			taskId: running.id,
			role: "worker",
			task: "Named Worker",
			status: "running",
			todos: [
				{ content: "read the failure", status: "completed" },
				{ content: "apply the fix", status: "in_progress" },
			],
		});
		expect(runningRow).not.toHaveProperty("agentId");
		expect(runningRow).not.toHaveProperty("worktreeId");

		const messageRow = rows.find((row) => row.taskId === idleWithMessage.id);
		expect(messageRow).toMatchObject({ role: "worker", task: "first user message", status: "created", todos: [] });

		const idRow = rows.find((row) => row.taskId === idleWithoutLabel.id);
		expect(idRow).toMatchObject({ role: "worker", task: idleWithoutLabel.id, status: "created", todos: [] });
		expect(host.inspect(running.id).execution).toBe("running");
	});

	it("cancels a plain child through the host and shows the cancelled status", async () => {
		const { root, host, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([runningResponse()]);
		await host.send(child.id, "stop this work");
		expect(host.inspect(child.id).execution).toBe("running");

		const context = createContext(root, host);
		context.cancelOrchestratorAgent.call(context, child.id);

		await vi.waitFor(() => expect(host.inspect(child.id).execution).toBe("cancelled"));
		await vi.waitFor(() => expect(context.orchestratorPanel?.refresh).toHaveBeenCalled());
		expect(context.showError).not.toHaveBeenCalled();
		const row = context.collectOrchestratorAgents.call(context).find((item) => item.taskId === child.id);
		expect(row?.status).toBe("cancelled");
	});

	it("deletes a plain child and removes it from the host listing", async () => {
		const { root, host } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const context = createContext(root, host);

		await context.deleteOrchestrationNode.call(context, { taskId: child.id });

		expect(host.list(root.session.sessionId).map((info) => info.id)).not.toContain(child.id);
		expect(context.collectOrchestratorAgents.call(context).map((row) => row.taskId)).not.toContain(child.id);
		await vi.waitFor(() => expect(context.orchestratorPanel?.refresh).toHaveBeenCalled());
		expect(context.showError).not.toHaveBeenCalled();
	});

	it("renders a live child transcript from its own session", async () => {
		const { root, host, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].session.setSessionName("Live Child");
		children[0].setResponses([fauxAssistantMessage("live answer")]);
		await host.send(child.id, "live question");
		await host.wait(child.id);

		const context = createContext(root, host);
		context.agentView = { taskId: child.id, view: new AgentTranscriptView() };
		const setContent = vi.spyOn(AgentTranscriptView.prototype, "setContent").mockImplementation(() => {});
		try {
			context.refreshAgentViewInternal.call(context);
			const plan = setContent.mock.calls.at(-1)?.[0];
			if (!plan || plan.body.kind !== "messages") throw new Error("live child transcript is missing messages");
			expect(plan.title).toContain("Live Child");
			expect(plan.body.messages.map(getMessageText)).toEqual(
				expect.arrayContaining(["live question", "live answer"]),
			);
		} finally {
			setContent.mockRestore();
		}
	});

	it("renders a closed child from its persisted HOST_CHILD transcript and label", async () => {
		const { root, host, children } = await setupPersisted();
		const named = await host.create({ parentId: root.session.sessionId });
		const unnamed = await host.create({ parentId: root.session.sessionId });
		children[0].session.setSessionName("Persisted Named");
		children[0].setResponses([fauxAssistantMessage("named answer")]);
		children[1].setResponses([fauxAssistantMessage("unnamed answer")]);
		await host.send(named.id, "named question");
		await host.send(unnamed.id, "persisted first question");
		await host.wait(named.id);
		await host.wait(unnamed.id);
		expect(
			root.sessionManager
				.getEntries()
				.filter(
					(entry) =>
						entry.type === "custom" &&
						entry.customType === HOST_CHILD &&
						typeof entry.data === "object" &&
						entry.data !== null &&
						"id" in entry.data &&
						(entry.data.id === named.id || entry.data.id === unnamed.id),
				),
		).toHaveLength(2);
		await host.close(named.id);
		await host.close(unnamed.id);

		const context = createContext(root, host);
		const setContent = vi.spyOn(AgentTranscriptView.prototype, "setContent").mockImplementation(() => {});
		try {
			for (const [child, label, question, answer] of [
				[named, "Persisted Named", "named question", "named answer"],
				[unnamed, "persisted first question", "persisted first question", "unnamed answer"],
			] as const) {
				context.agentView = { taskId: child.id, view: new AgentTranscriptView() };
				context.refreshAgentViewInternal.call(context);
				const plan = setContent.mock.calls.at(-1)?.[0];
				if (!plan || plan.body.kind !== "messages") throw new Error("closed child transcript is missing messages");
				expect(plan.title).toContain(label);
				expect(plan.title).not.toContain(child.id);
				expect(plan.body.messages.map(getMessageText)).toEqual(expect.arrayContaining([question, answer]));
			}
		} finally {
			setContent.mockRestore();
		}
	});

	it("refreshes once per host event after a double bind", async () => {
		const { root, host } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		const context = createContext(root, host);

		context.bindOrchestratorPanel.call(context);
		context.bindOrchestratorPanel.call(context);
		expect(context.orchestratorPanel?.refresh).not.toHaveBeenCalled();

		vi.mocked(context.orchestratorPanel!.refresh).mockClear();
		host.setStage(child.id, "waiting_review");

		await vi.waitFor(() => expect(context.orchestratorPanel?.refresh).toHaveBeenCalledTimes(1));
	});

	it("feeds the real panel the plain rows", async () => {
		const { root, host, children } = await setup();
		const running = await host.create({ parentId: root.session.sessionId });
		await host.create({ parentId: root.session.sessionId });
		children[0].session.setSessionName("Panel Worker");
		children[0].setResponses([runningResponse()]);
		await host.send(running.id, "render me");
		appendUserMessage(children[1], "panel idle message");

		const context = createContext(root, host);
		const panel = new OrchestratorPanelComponent();
		panel.setDataProvider(() => context.collectOrchestratorAgents.call(context));
		panel.refresh();

		const lines = renderLayoutFrame(panel, 40, 20, () => {}).lines.map(stripTerminalSequences);
		expect(lines.some((line) => line.includes("Panel Worker") && line.includes(statusMarker("running")))).toBe(true);
		expect(lines.some((line) => line.includes("panel idle message"))).toBe(true);
	});

	it("forwards the plain host through the runtime constructor and clears it on replacement", async () => {
		const { root, host } = await setup();
		const runtime = new AgentSessionRuntime(
			root.session,
			runtimeServices(root),
			async ({ sessionManager }) => {
				const next = await createHarness({ sessionManager });
				harnesses.push(next);
				return {
					session: next.session,
					services: runtimeServices(next),
					extensionsResult: next.session.resourceLoader.getExtensions(),
					diagnostics: [],
				};
			},
			[],
			undefined,
			undefined,
			host,
		);
		runtimes.push(runtime);

		expect(runtime.subagentHost).toBe(host);
		await runtime.newSession();
		expect(runtime.subagentHost).toBeUndefined();
	});
});
