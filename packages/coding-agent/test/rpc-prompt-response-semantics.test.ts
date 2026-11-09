import { existsSync, mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Agent } from "vanora/agent";
import { type AssistantMessage, createAssistantMessageEventStream, getModel, type Model } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AgentSession } from "../src/core/agent-session.ts";
import type { AgentSessionRuntime } from "../src/core/agent-session-runtime.ts";
import { AuthStorage } from "../src/core/auth-storage.ts";
import type { LoadExtensionsResult } from "../src/core/extensions/index.ts";
import { HOST_REPORT } from "../src/core/session-host-state.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { SettingsManager } from "../src/core/settings-manager.ts";
import { runRpcMode } from "../src/modes/rpc/rpc-mode.ts";
import { createInMemoryModelRegistry, getModelRuntime } from "./model-runtime-test-utils.ts";
import { createTestExtensionsResult, createTestResourceLoader } from "./utilities.ts";

const rpcIo = vi.hoisted(() => ({
	outputLines: [] as string[],
	lineHandler: undefined as ((line: string) => void) | undefined,
}));

vi.mock("../src/core/output-guard.js", () => ({
	flushRawStdout: vi.fn(async () => {}),
	takeOverStdout: vi.fn(),
	waitForRawStdoutBackpressure: vi.fn(async () => {}),
	writeRawStdout: (line: string) => {
		rpcIo.outputLines.push(line);
	},
}));

vi.mock("../src/modes/interactive/theme/theme.js", () => ({ theme: {} }));

vi.mock("../src/modes/rpc/jsonl.js", () => ({
	attachJsonlLineReader: vi.fn((_stream: NodeJS.ReadableStream, onLine: (line: string) => void) => {
		rpcIo.lineHandler = onLine;
		return () => {};
	}),
	serializeJsonLine: (value: unknown) => `${JSON.stringify(value)}\n`,
}));

function createAssistantMessage(text: string): AssistantMessage {
	return {
		role: "assistant",
		content: [{ type: "text", text }],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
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

type ParsedOutputLine = Record<string, unknown>;

function parseOutputLines(outputLines: string[]): ParsedOutputLine[] {
	return outputLines
		.flatMap((line) => line.split("\n"))
		.filter((line) => line.trim().length > 0)
		.map((line) => JSON.parse(line) as ParsedOutputLine);
}

function getPromptResponses(outputLines: string[], id: string): ParsedOutputLine[] {
	return parseOutputLines(outputLines).filter(
		(record) => record.id === id && record.type === "response" && record.command === "prompt",
	);
}

function sleep(ms: number): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, ms));
}

async function createRuntimeHost(options: {
	withAuth: boolean;
	responseDelayMs: number;
	model?: Model<any>;
	extensionsResult?: LoadExtensionsResult;
}): Promise<{
	runtimeHost: AgentSessionRuntime;
	cleanup: () => Promise<void>;
}> {
	const tempDir = join(tmpdir(), `pi-rpc-prompt-${Date.now()}-${Math.random().toString(36).slice(2)}`);
	mkdirSync(tempDir, { recursive: true });

	const model = options.model ?? getModel("anthropic", "claude-sonnet-4-5");
	if (!model) {
		throw new Error("Test model not found");
	}

	const createResponseStream = () => {
		const stream = createAssistantMessageEventStream();
		queueMicrotask(() => {
			stream.push({ type: "start", partial: createAssistantMessage("") });
			setTimeout(() => {
				stream.push({ type: "done", reason: "stop", message: createAssistantMessage("done") });
			}, options.responseDelayMs);
		});
		return stream;
	};
	const agent = new Agent({
		getApiKey: () => "test-key",
		initialState: {
			model,
			systemPrompt: "Test",
			tools: [],
		},
		streamFn: createResponseStream,
	});

	const sessionManager = SessionManager.inMemory();
	const settingsManager = SettingsManager.create(tempDir, tempDir);
	settingsManager.setTaskCompletionNotificationMode("off");
	const authStorage = AuthStorage.create(join(tempDir, "auth.json"));
	const modelRegistry = await createInMemoryModelRegistry(authStorage);
	if (options.withAuth) {
		await authStorage.modify("anthropic", async () => ({ type: "api_key", key: "test-key" }));
		modelRegistry.registerProvider(model.provider, { api: model.api, streamSimple: createResponseStream });
	}

	const session = new AgentSession({
		agent,
		sessionManager,
		settingsManager,
		cwd: tempDir,
		modelRuntime: getModelRuntime(modelRegistry),
		resourceLoader: createTestResourceLoader({ extensionsResult: options.extensionsResult }),
	});

	const runtimeHost = {
		session,
		services: {
			agentDir: tempDir,
			settingsManager,
		},
		newSession: vi.fn(async () => ({ cancelled: true })),
		switchSession: vi.fn(async () => ({ cancelled: true })),
		fork: vi.fn(async () => ({ cancelled: true, selectedText: "" })),
		dispose: vi.fn(async () => {}),
		setRebindSession: vi.fn(),
	} as unknown as AgentSessionRuntime;

	return {
		runtimeHost,
		cleanup: async () => {
			try {
				await session.abort();
			} catch {
				// ignore test cleanup failures
			}
			session.dispose();
			if (existsSync(tempDir)) {
				rmSync(tempDir, { recursive: true });
			}
		},
	};
}

async function startRpcMode(options: Parameters<typeof createRuntimeHost>[0]): Promise<{
	runtimeHost: AgentSessionRuntime;
	lineHandler: (line: string) => void;
	cleanup: () => Promise<void>;
}> {
	rpcIo.outputLines = [];
	rpcIo.lineHandler = undefined;

	const { runtimeHost, cleanup } = await createRuntimeHost(options);
	const sigtermListeners = new Set(process.listeners("SIGTERM"));
	const sighupListeners = new Set(process.listeners("SIGHUP"));
	const inputEndListeners = new Set(process.stdin.listeners("end"));
	void runRpcMode(runtimeHost);
	await vi.waitFor(() => expect(rpcIo.lineHandler).toBeDefined());

	return {
		runtimeHost,
		lineHandler: rpcIo.lineHandler!,
		cleanup: async () => {
			await cleanup();
			for (const listener of process.listeners("SIGTERM")) {
				if (!sigtermListeners.has(listener)) process.off("SIGTERM", listener);
			}
			for (const listener of process.listeners("SIGHUP")) {
				if (!sighupListeners.has(listener)) process.off("SIGHUP", listener);
			}
			for (const listener of process.stdin.listeners("end")) {
				if (!inputEndListeners.has(listener)) process.stdin.off("end", listener as () => void);
			}
		},
	};
}

describe("RPC prompt response semantics", () => {
	afterEach(() => {
		rpcIo.outputLines = [];
		rpcIo.lineHandler = undefined;
	});

	it("emits one failure response when prompt preflight rejects", async () => {
		const { lineHandler, cleanup } = await startRpcMode({
			withAuth: false,
			responseDelayMs: 0,
			model: {
				id: "fake-model",
				name: "Fake Model",
				api: "openai-completions",
				provider: "fake-provider",
				baseUrl: "https://example.invalid",
				reasoning: false,
				input: [],
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
				contextWindow: 0,
				maxTokens: 0,
			},
		});

		try {
			lineHandler(JSON.stringify({ id: "b1", type: "prompt", message: "Hello" }));

			await vi.waitFor(() => {
				const responses = getPromptResponses(rpcIo.outputLines, "b1");
				expect(responses).toHaveLength(1);
				expect(responses[0]).toMatchObject({
					id: "b1",
					type: "response",
					command: "prompt",
					success: false,
					error: expect.stringContaining(
						"No API key found for fake-provider.\n\nUse /login to log into a provider via OAuth or API key. See:",
					),
				});
			});
		} finally {
			await cleanup();
		}
	});

	// #9098: a successful prompt may start an agent run or be consumed by an extension.
	it("emits one started response when prompt preflight succeeds", async () => {
		const { lineHandler, cleanup } = await startRpcMode({ withAuth: true, responseDelayMs: 0 });

		try {
			lineHandler(JSON.stringify({ id: "b2", type: "prompt", message: "Hello" }));

			await vi.waitFor(() => {
				const responses = getPromptResponses(rpcIo.outputLines, "b2");
				expect(responses).toHaveLength(1);
				expect(responses[0]).toMatchObject({
					id: "b2",
					type: "response",
					command: "prompt",
					success: true,
					data: { disposition: "started" },
				});
			});
		} finally {
			await cleanup();
		}
	});

	it("reports extension commands and intercepted input as handled without starting a run", async () => {
		const { lineHandler, cleanup } = await startRpcMode({
			withAuth: false,
			responseDelayMs: 0,
			extensionsResult: await createTestExtensionsResult([
				(pi) => {
					pi.registerCommand("handled", { handler: async () => {} });
					pi.on("input", (event) => {
						if (event.text === "handled input") return { action: "handled" };
					});
				},
			]),
		});

		try {
			for (const [id, message] of [
				["command", "/handled"],
				["input", "handled input"],
			]) {
				lineHandler(JSON.stringify({ id, type: "prompt", message }));
				await vi.waitFor(() => {
					expect(getPromptResponses(rpcIo.outputLines, id)).toEqual([
						{ id, type: "response", command: "prompt", success: true, data: { disposition: "handled" } },
					]);
				});
			}
			expect(parseOutputLines(rpcIo.outputLines).filter((line) => line.type === "agent_start")).toHaveLength(0);
		} finally {
			await cleanup();
		}
	});

	it("emits one success response when prompt is queued during streaming", async () => {
		const { lineHandler, cleanup } = await startRpcMode({ withAuth: true, responseDelayMs: 100 });

		try {
			lineHandler(JSON.stringify({ id: "b3-start", type: "prompt", message: "Start" }));
			await vi.waitFor(() => {
				expect(getPromptResponses(rpcIo.outputLines, "b3-start")).toHaveLength(1);
			});

			rpcIo.outputLines = [];
			lineHandler(
				JSON.stringify({
					id: "b3",
					type: "prompt",
					message: "Queue this",
					streamingBehavior: "followUp",
				}),
			);

			await vi.waitFor(() => {
				const responses = getPromptResponses(rpcIo.outputLines, "b3");
				expect(responses).toHaveLength(1);
				expect(responses[0]).toMatchObject({
					id: "b3",
					type: "response",
					command: "prompt",
					success: true,
					data: { disposition: "queued" },
				});
			});

			await sleep(150);
		} finally {
			await cleanup();
		}
	});

	// #9803: a handler can consume A while independently queueing B; report A's outcome.
	it.each(["steer", "follow_up"] as const)(
		"reports %s as handled even when an extension queues another message",
		async (type) => {
			const { lineHandler, cleanup } = await startRpcMode({
				withAuth: true,
				responseDelayMs: 500,
				extensionsResult: await createTestExtensionsResult([
					(pi) => {
						pi.on("input", (event) => {
							if (event.text === "A" && event.source === "rpc") {
								pi.sendUserMessage("B", { deliverAs: type === "steer" ? "steer" : "followUp" });
								return { action: "handled" };
							}
						});
					},
				]),
			});

			try {
				lineHandler(JSON.stringify({ id: "start", type: "prompt", message: "Start" }));
				await vi.waitFor(() => expect(getPromptResponses(rpcIo.outputLines, "start")).toHaveLength(1));

				lineHandler(JSON.stringify({ id: "A", type, message: "A" }));
				await vi.waitFor(() => {
					expect(parseOutputLines(rpcIo.outputLines)).toContainEqual({
						id: "A",
						type: "response",
						command: type,
						success: true,
						data: { disposition: "handled" },
					});
					expect(parseOutputLines(rpcIo.outputLines)).toContainEqual({
						type: "queue_update",
						steering: type === "steer" ? ["B"] : [],
						followUp: type === "follow_up" ? ["B"] : [],
					});
				});
				await vi.waitFor(() => {
					expect(
						parseOutputLines(rpcIo.outputLines).filter((line) => line.type === "response" && line.id === "A"),
					).toHaveLength(1);
				});
			} finally {
				await cleanup();
			}
		},
	);

	it.each(["steer", "follow_up"] as const)("reports %s as queued after input transformation", async (type) => {
		const { lineHandler, cleanup } = await startRpcMode({
			withAuth: false,
			responseDelayMs: 0,
			extensionsResult: await createTestExtensionsResult([
				(pi) => {
					pi.on("input", (event) => {
						if (event.text === "A") return { action: "transform", text: "B" };
					});
				},
			]),
		});

		try {
			lineHandler(JSON.stringify({ id: "A", type, message: "A" }));
			await vi.waitFor(() => {
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual({
					id: "A",
					type: "response",
					command: type,
					success: true,
					data: { disposition: "queued" },
				});
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual({
					type: "queue_update",
					steering: type === "steer" ? ["B"] : [],
					followUp: type === "follow_up" ? ["B"] : [],
				});
			});
		} finally {
			await cleanup();
		}
	});

	it("rebinds the host when the root instance changes but its conversation ID does not", async () => {
		const { runtimeHost, lineHandler, cleanup } = await startRpcMode({ withAuth: true, responseDelayMs: 0 });
		const previous = runtimeHost.session;
		const replacement = new AgentSession({
			agent: new Agent({
				getApiKey: () => "test-key",
				initialState: { model: previous.model, systemPrompt: "Test", tools: [] },
				streamFn: (model, context, options) => previous.modelRuntime.streamSimple(model, context, options),
			}),
			sessionManager: previous.sessionManager,
			settingsManager: previous.settingsManager,
			cwd: previous.sessionManager.getCwd(),
			modelRuntime: previous.modelRuntime,
			resourceLoader: createTestResourceLoader(),
		});
		try {
			await previous.abort();
			previous.dispose();
			Object.defineProperty(runtimeHost, "session", { value: replacement });
			const rebind = vi.mocked(runtimeHost.setRebindSession).mock.calls[0][0];
			if (!rebind) throw new Error("RPC rebind callback missing");
			await rebind(replacement);
			expect(replacement.sessionId).toBe(previous.sessionId);
			expect(replacement.getActiveToolNames()).toContain("subagents");
			lineHandler(JSON.stringify({ id: "rebound-create", type: "subagent_create", tools: [] }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines).some((line) => line.id === "rebound-create")).toBe(true),
			);
			const response = parseOutputLines(rpcIo.outputLines).find((line) => line.id === "rebound-create")!;
			expect(response.success).toBe(true);
			const child = response.data as { id: string };
			lineHandler(
				JSON.stringify({
					id: "rebound-send",
					type: "subagent_send",
					sessionId: child.id,
					message: "background task",
					background: true,
				}),
			);
			await vi.waitFor(() =>
				expect(
					replacement.messages.some((message) => message.role === "custom" && message.customType === HOST_REPORT),
				).toBe(true),
			);
			lineHandler(JSON.stringify({ id: "rebound-close", type: "subagent_close", sessionId: child.id }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({ id: "rebound-close", success: true }),
				),
			);
		} finally {
			await replacement.abort();
			replacement.dispose();
			await cleanup();
		}
	});

	it("creates, inspects and closes a native child without replacing the RPC root", async () => {
		const { lineHandler, cleanup } = await startRpcMode({ withAuth: true, responseDelayMs: 0 });
		try {
			lineHandler(JSON.stringify({ id: "root-state", type: "get_state" }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines).some((line) => line.id === "root-state")).toBe(true),
			);
			const root = parseOutputLines(rpcIo.outputLines).find((line) => line.id === "root-state")!.data as {
				sessionId: string;
			};
			lineHandler(JSON.stringify({ id: "child-create", type: "subagent_create", tools: ["read"] }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines).some((line) => line.id === "child-create")).toBe(true),
			);
			const created = parseOutputLines(rpcIo.outputLines).find((line) => line.id === "child-create")!;
			expect(created.success).toBe(true);
			const child = created.data as { id: string; parentId: string };
			expect(child.parentId).toBe(root.sessionId);
			lineHandler(
				JSON.stringify({
					id: "child-send",
					type: "subagent_send",
					sessionId: child.id,
					message: "do delegated work",
				}),
			);
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({
						id: "child-send",
						success: true,
						data: expect.objectContaining({ status: "completed", output: "done" }),
					}),
				),
			);
			lineHandler(JSON.stringify({ id: "child-wait", type: "subagent_wait", sessionId: child.id }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({
						id: "child-wait",
						success: true,
						data: expect.objectContaining({ status: "completed", output: "done" }),
					}),
				),
			);
			const delivered = parseOutputLines(rpcIo.outputLines).find((line) => line.id === "child-wait")!.data as {
				deliveryId: string;
			};
			lineHandler(
				JSON.stringify({
					id: "child-ack",
					type: "subagent_ack",
					sessionId: child.id,
					deliveryId: delivered.deliveryId,
				}),
			);
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({ id: "child-ack", success: true, data: { acknowledged: true } }),
				),
			);
			expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
				expect.objectContaining({
					type: "session_host_event",
					event: expect.objectContaining({
						type: "session_event",
						sessionId: child.id,
						event: expect.objectContaining({ type: "agent_settled" }),
					}),
				}),
			);
			expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
				expect.objectContaining({
					type: "session_host_event",
					event: expect.objectContaining({
						type: "session_state",
						session: expect.objectContaining({ id: child.id }),
					}),
				}),
			);
			lineHandler(
				JSON.stringify({ id: "child-invalid", type: "subagent_stage", sessionId: child.id, stage: "unrecognized" }),
			);
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({ id: "child-invalid", success: false, error: "Invalid subagent command" }),
				),
			);
			lineHandler(JSON.stringify({ id: "child-close", type: "subagent_close", sessionId: child.id }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({
						id: "child-close",
						success: true,
						data: expect.objectContaining({ closed: true }),
					}),
				),
			);
			lineHandler(JSON.stringify({ id: "root-after-close", type: "get_state" }));
			await vi.waitFor(() =>
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual(
					expect.objectContaining({
						id: "root-after-close",
						data: expect.objectContaining({ sessionId: root.sessionId }),
					}),
				),
			);
		} finally {
			await cleanup();
		}
	});

	it("returns and clears queued steering and follow-up messages", async () => {
		const { lineHandler, cleanup } = await startRpcMode({ withAuth: true, responseDelayMs: 500 });

		try {
			lineHandler(JSON.stringify({ id: "clear-start", type: "prompt", message: "Start" }));
			await vi.waitFor(() => {
				expect(getPromptResponses(rpcIo.outputLines, "clear-start")).toHaveLength(1);
			});

			lineHandler(
				JSON.stringify({
					id: "clear-steering",
					type: "prompt",
					message: "Change direction",
					streamingBehavior: "steer",
				}),
			);
			await vi.waitFor(() => {
				expect(getPromptResponses(rpcIo.outputLines, "clear-steering")).toMatchObject([
					{ data: { disposition: "queued" } },
				]);
			});

			lineHandler(
				JSON.stringify({
					id: "clear-follow-up",
					type: "prompt",
					message: "Summarize when finished",
					streamingBehavior: "followUp",
				}),
			);
			await vi.waitFor(() => {
				expect(getPromptResponses(rpcIo.outputLines, "clear-follow-up")).toHaveLength(1);
			});

			lineHandler(JSON.stringify({ id: "clear", type: "clear_queue" }));
			await vi.waitFor(() => {
				expect(parseOutputLines(rpcIo.outputLines)).toContainEqual({
					id: "clear",
					type: "response",
					command: "clear_queue",
					success: true,
					data: {
						steering: ["Change direction"],
						followUp: ["Summarize when finished"],
					},
				});
			});

			await sleep(600);
			expect(parseOutputLines(rpcIo.outputLines).filter((record) => record.type === "agent_start")).toHaveLength(1);
		} finally {
			await cleanup();
		}
	});
});
