import { describe, expect, it } from "vitest";
import type { AgentSessionEvent } from "../src/core/agent-session.ts";
import { ProgressTracker } from "../src/core/progress.ts";

function assistantEnd(stopReason: "stop" | "error"): AgentSessionEvent {
	return {
		type: "message_end",
		message: {
			role: "assistant",
			content: [],
			api: "anthropic-messages",
			provider: "anthropic",
			model: "test",
			usage: {
				input: 0,
				output: 0,
				cacheRead: 0,
				cacheWrite: 0,
				totalTokens: 0,
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
			},
			stopReason,
			timestamp: 0,
		},
	} as AgentSessionEvent;
}

describe("ProgressTracker", () => {
	it("records tool boundaries and finished replies as progress", () => {
		const tracker = new ProgressTracker();
		tracker.start("a1", 1, 1_000);
		tracker.observe(
			"a1",
			{ type: "tool_execution_start", toolCallId: "c1", toolName: "bash", args: {} } as AgentSessionEvent,
			2_000,
		);
		expect(tracker.facts("a1", 5_000)).toMatchObject({
			lastAction: { kind: "tool_start", toolName: "bash", at: 2_000 },
			startedAt: 1_000,
			lastProgressAt: 2_000,
			silentMs: 3_000,
		});
		tracker.observe("a1", assistantEnd("stop"), 6_000);
		expect(tracker.facts("a1", 6_000)).toMatchObject({ lastAction: { kind: "message" }, lastProgressAt: 6_000 });
	});

	it("tracks model retries without counting them as progress", () => {
		const tracker = new ProgressTracker();
		tracker.start("a1", 1, 0);
		tracker.observe("a1", assistantEnd("error"), 1_000);
		tracker.observe(
			"a1",
			{ type: "auto_retry_start", attempt: 2, maxAttempts: 5, delayMs: 10, errorMessage: "overloaded" },
			2_000,
		);
		expect(tracker.facts("a1", 3_000)).toMatchObject({
			lastAction: { kind: "retry_start" },
			lastProgressAt: 0,
			retry: { inRetry: true, attempt: 2, lastError: "overloaded", since: 2_000 },
		});
		tracker.observe("a1", { type: "auto_retry_end", success: false, attempt: 2, finalError: "gave up" }, 4_000);
		expect(tracker.facts("a1", 4_000)?.retry).toEqual({ inRetry: false, attempt: 2, lastError: "gave up" });
	});

	it("keeps a running attempt's record, resets on a new attempt, and forgets dropped ones", () => {
		const tracker = new ProgressTracker();
		tracker.start("a1", 1, 0);
		tracker.observe("a1", assistantEnd("stop"), 500);
		tracker.start("a1", 1, 900);
		expect(tracker.facts("a1", 1_000)?.lastProgressAt).toBe(500);
		tracker.start("a1", 2, 1_000);
		expect(tracker.facts("a1", 1_000)).toMatchObject({ attempt: 2, lastAction: { kind: "start" }, alive: true });
		tracker.setAlive("a1", false);
		expect(tracker.facts("a1", 1_000)?.alive).toBe(false);
		tracker.drop("a1");
		expect(tracker.all(1_000)).toEqual([]);
		// Events for an attempt that is not running are ignored.
		tracker.observe("a1", assistantEnd("stop"), 2_000);
		expect(tracker.facts("a1", 2_000)).toBeUndefined();
	});
});
