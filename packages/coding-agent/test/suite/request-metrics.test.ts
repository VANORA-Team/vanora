import { Agent } from "vanora/agent";
import {
	type AssistantMessage,
	createAssistantMessageEventStream,
	fauxAssistantMessage,
	fauxToolCall,
	getModel,
	type Usage,
} from "vanora/ai/compat";
import { afterEach, describe, expect, it } from "vitest";
import { AgentSession } from "../../src/core/agent-session.ts";
import { AuthStorage } from "../../src/core/auth-storage.ts";
import { computeRequestMetrics } from "../../src/core/request-metrics.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { SettingsManager } from "../../src/core/settings-manager.ts";
import { createInMemoryModelRegistry, getModelRuntime } from "../model-runtime-test-utils.ts";
import { createTestResourceLoader } from "../utilities.ts";
import { createHarness, type Harness } from "./harness.ts";

/** Paced faux streaming: 1-token chunks at 200 tokens/s, so generation takes real time. */
const PACED_FAUX = {
	fauxTokensPerSecond: 200,
	fauxTokenSize: { min: 1, max: 1 },
};

function delay(ms: number): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Text whose faux token estimate is `tokens` (4 characters per token). */
function textWithTokens(tokens: number): string {
	return "x".repeat(tokens * 4);
}

function usage(output: number): Usage {
	return {
		input: 10,
		output,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: 10 + output,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	};
}

function assistantMessage(content: AssistantMessage["content"], outputTokens: number): AssistantMessage {
	return {
		role: "assistant",
		content,
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: usage(outputTokens),
		stopReason: "stop",
		timestamp: Date.now(),
	};
}

/**
 * Session whose provider answers in a single step, without streaming content blocks. The response
 * arrives `latencyMs` after the request, which is the slowest possible time to first token.
 */
async function createNonStreamingSession(latencyMs: number, outputTokens: number): Promise<AgentSession> {
	const model = getModel("anthropic", "claude-sonnet-4-5")!;
	const authStorage = AuthStorage.inMemory();
	await authStorage.modify("anthropic", async () => ({ type: "api_key", key: "test-key" }));
	const agent = new Agent({
		getApiKey: () => "test-key",
		initialState: { model, systemPrompt: "Test", tools: [] },
		streamFn: () => {
			const stream = createAssistantMessageEventStream();
			queueMicrotask(async () => {
				await delay(latencyMs);
				const message = assistantMessage([{ type: "text", text: textWithTokens(outputTokens) }], outputTokens);
				stream.push({ type: "start", partial: message });
				stream.push({ type: "done", reason: "stop", message });
				stream.end(message);
			});
			return stream;
		},
	});
	return new AgentSession({
		agent,
		sessionManager: SessionManager.inMemory(),
		settingsManager: SettingsManager.inMemory({ retry: { enabled: false } }),
		cwd: process.cwd(),
		modelRuntime: getModelRuntime(await createInMemoryModelRegistry(authStorage)),
		resourceLoader: createTestResourceLoader(),
	});
}

describe("computeRequestMetrics", () => {
	it("measures time to first token from the send time to the first streamed block", () => {
		const metrics = computeRequestMetrics({
			requestSentAt: 1000,
			responseStartedAt: 9000,
			firstContentAt: 1250,
			completedAt: 2000,
			outputTokens: 20,
		});
		expect(metrics.ttftMs).toBe(250);
		expect(metrics.outputTokens).toBe(20);
		// 20 tokens over the 750ms generation window after the first block.
		expect(metrics.tokensPerSecond).toBe(26.7);
	});

	it("falls back to the response start when no block is streamed", () => {
		const metrics = computeRequestMetrics({
			requestSentAt: 1000,
			responseStartedAt: 1800,
			completedAt: 1810,
			outputTokens: 20,
		});
		expect(metrics.ttftMs).toBe(800);
		// Without a first block there is no generation window, so no rate is invented.
		expect(metrics.tokensPerSecond).toBeUndefined();
	});

	it("omits the rate when the provider reports no output tokens", () => {
		const metrics = computeRequestMetrics({
			requestSentAt: 1000,
			firstContentAt: 1100,
			completedAt: 3000,
			outputTokens: 0,
		});
		expect(metrics.ttftMs).toBe(100);
		expect(metrics.outputTokens).toBe(0);
		expect(metrics.tokensPerSecond).toBeUndefined();
	});

	it("omits the rate when the generation window is not positive", () => {
		const metrics = computeRequestMetrics({
			requestSentAt: 1000,
			firstContentAt: 1100,
			completedAt: 1100,
			outputTokens: 5,
		});
		expect(metrics.tokensPerSecond).toBeUndefined();
	});

	it("reports no time to first token when the send time is unknown", () => {
		const metrics = computeRequestMetrics({
			firstContentAt: 1100,
			completedAt: 3000,
			outputTokens: 5,
		});
		expect(metrics.ttftMs).toBeUndefined();
		// 5 tokens over 1.9s, reported to one decimal.
		expect(metrics.tokensPerSecond).toBe(2.6);
	});

	it("treats unusable token counts and clocks as missing", () => {
		const metrics = computeRequestMetrics({
			requestSentAt: 1000,
			firstContentAt: 1000,
			completedAt: 1000,
			outputTokens: Number.NaN,
		});
		expect(metrics.outputTokens).toBe(0);
		expect(metrics.tokensPerSecond).toBeUndefined();
		expect(metrics.ttftMs).toBe(0);
	});
});

describe("AgentSession request metrics", () => {
	const harnesses: Harness[] = [];
	const sessions: AgentSession[] = [];

	afterEach(() => {
		while (harnesses.length > 0) harnesses.pop()?.cleanup();
		while (sessions.length > 0) sessions.pop()?.dispose();
	});

	async function createMetricsHarness(): Promise<Harness> {
		const harness = await createHarness({
			...PACED_FAUX,
			settings: { retry: { enabled: false } },
		});
		harnesses.push(harness);
		return harness;
	}

	function expectSameTimings(actual: ReturnType<Harness["session"]["getRequestMetrics"]>, expected: typeof actual) {
		expect(actual?.ttftMs).toBe(expected?.ttftMs);
		expect(actual?.outputTokens).toBe(expected?.outputTokens);
		expect(actual?.tokensPerSecond).toBe(expected?.tokensPerSecond);
	}

	it("reports ttft, output tokens, tokens per second, and context percent for a successful request", async () => {
		const harness = await createMetricsHarness();
		expect(harness.session.getRequestMetrics()).toBeUndefined();

		// The factory delay stands in for provider latency before the first streamed block.
		harness.setResponses([
			async () => {
				await delay(40);
				return fauxAssistantMessage(textWithTokens(50));
			},
		]);
		await harness.session.prompt("hello");

		const metrics = harness.session.getRequestMetrics();
		expect(metrics).toBeDefined();
		expect(metrics?.outputTokens).toBe(50);
		// Time to first token starts when the request is sent, so it includes the factory delay.
		expect(metrics?.ttftMs).toBeGreaterThanOrEqual(30);
		// Upper bounds stay generous so a loaded CI runner does not fail the measurement.
		expect(metrics?.ttftMs).toBeLessThan(5000);
		// Generation speed follows the paced faux stream (200 tokens/s) with a wide CI margin.
		expect(metrics?.tokensPerSecond).toBeGreaterThan(0);
		expect(metrics?.tokensPerSecond).toBeLessThan(1000);
		expect(metrics?.contextPercent).toBe(harness.session.getContextUsage()?.percent);
		expect(metrics?.contextPercent).toBeGreaterThan(0);
	});

	it("starts the clock at the first streamed delta, not at the end of the stream", async () => {
		const harness = await createMetricsHarness();
		const streamEvents: string[] = [];
		harness.session.subscribe((event) => {
			if (event.type === "message_update") streamEvents.push(event.assistantMessageEvent.type);
		});
		// 100 tokens at 200 tokens/s take roughly half a second to generate.
		harness.setResponses([fauxAssistantMessage(textWithTokens(100))]);

		const startedAt = performance.now();
		await harness.session.prompt("hello");
		const elapsed = performance.now() - startedAt;

		const metrics = harness.session.getRequestMetrics();
		expect(streamEvents).toContain("text_start");
		expect(streamEvents).toContain("text_delta");
		expect(metrics?.ttftMs).toBeDefined();
		// Time to first token is a fraction of the whole request, so the first delta really is the anchor.
		expect(metrics?.ttftMs).toBeLessThan(elapsed);
		expect(metrics?.tokensPerSecond).toBeGreaterThan(50);
		expect(metrics?.tokensPerSecond).toBeLessThan(1000);
	});

	it("keeps the previous metrics when a request fails", async () => {
		const harness = await createMetricsHarness();
		harness.setResponses([fauxAssistantMessage(textWithTokens(20))]);
		await harness.session.prompt("first");

		const successful = harness.session.getRequestMetrics();
		expect(successful).toBeDefined();

		harness.setResponses([fauxAssistantMessage("", { stopReason: "error", errorMessage: "overloaded_error" })]);
		await harness.session.prompt("second");

		expectSameTimings(harness.session.getRequestMetrics(), successful);
	});

	it("keeps the previous metrics when a request is aborted", async () => {
		const harness = await createMetricsHarness();
		harness.setResponses([fauxAssistantMessage(textWithTokens(20))]);
		await harness.session.prompt("first");

		const successful = harness.session.getRequestMetrics();
		expect(successful).toBeDefined();

		harness.setResponses([
			async () => {
				await delay(50);
				return fauxAssistantMessage(textWithTokens(20));
			},
		]);
		const pending = harness.session.prompt("second");
		await delay(10);
		await harness.session.abort();
		await pending;

		expectSameTimings(harness.session.getRequestMetrics(), successful);
	});

	it("reports only the most recent request across turns", async () => {
		const harness = await createMetricsHarness();
		harness.setResponses([
			async () => {
				await delay(40);
				return fauxAssistantMessage(textWithTokens(50));
			},
		]);
		await harness.session.prompt("first");
		const first = harness.session.getRequestMetrics();
		expect(first?.outputTokens).toBe(50);

		harness.setResponses([fauxAssistantMessage(textWithTokens(10))]);
		await harness.session.prompt("second");
		const second = harness.session.getRequestMetrics();
		expect(second?.outputTokens).toBe(10);
		expect(second?.ttftMs).toBeDefined();
		expect(second?.tokensPerSecond).toBeGreaterThan(0);
		// Timers restart per request instead of accumulating across turns; compare turns relatively.
		expect(second?.ttftMs).toBeLessThan(first?.ttftMs ?? Number.POSITIVE_INFINITY);
	});

	it("records the final request of a tool-calling turn instead of merging both", async () => {
		const harness = await createHarness({
			...PACED_FAUX,
			settings: { retry: { enabled: false } },
			tools: [
				{
					name: "read_file",
					description: "Read a file",
					parameters: { type: "object", properties: {} } as never,
					execute: async () => ({ content: [{ type: "text", text: "contents" }] }),
				} as never,
			],
			initialActiveToolNames: ["read_file"],
		});
		harnesses.push(harness);
		harness.setResponses([
			fauxAssistantMessage([fauxToolCall("read_file", { path: "a.txt" })], { stopReason: "toolUse" }),
			fauxAssistantMessage(textWithTokens(8)),
		]);

		await harness.session.prompt("read it");

		const metrics = harness.session.getRequestMetrics();
		// The second request answered with 8 tokens; the tool call's tokens must not leak in.
		expect(metrics?.outputTokens).toBe(8);
		expect(metrics?.ttftMs).toBeDefined();
		expect(metrics?.tokensPerSecond).toBeGreaterThan(0);
	});

	it("falls back to the response time when the provider streams no content blocks", async () => {
		const session = await createNonStreamingSession(60, 12);
		sessions.push(session);

		await session.prompt("hello");

		const metrics = session.getRequestMetrics();
		expect(metrics?.ttftMs).toBeGreaterThanOrEqual(50);
		expect(metrics?.outputTokens).toBe(12);
		// No streamed block means no generation window, so the rate stays unreported.
		expect(metrics?.tokensPerSecond).toBeUndefined();
	});

	it("reports no rate when the provider omits output tokens", async () => {
		const session = await createNonStreamingSession(10, 0);
		sessions.push(session);

		await session.prompt("hello");

		const metrics = session.getRequestMetrics();
		expect(metrics?.outputTokens).toBe(0);
		expect(metrics?.tokensPerSecond).toBeUndefined();
	});
});

describe("AgentSession cache warm rounds", () => {
	const sessions: AgentSession[] = [];

	afterEach(() => {
		while (sessions.length > 0) sessions.pop()?.dispose();
	});

	it("counts persisted cache_warm usage entries and updates when one is appended", async () => {
		const session = await createNonStreamingSession(0, 0);
		sessions.push(session);
		const warmUsage = usage(0);

		expect(session.cacheWarmRounds).toBe(0);

		session.sessionManager.appendUsage("cache_warm", "anthropic", "claude-sonnet-4-5", warmUsage);
		session.sessionManager.appendUsage("cache_warm", "anthropic", "claude-sonnet-4-5", warmUsage);
		expect(session.cacheWarmRounds).toBe(2);

		session.sessionManager.appendUsage("cache_warm", "anthropic", "claude-sonnet-4-5", warmUsage);
		expect(session.cacheWarmRounds).toBe(3);
	});
});
