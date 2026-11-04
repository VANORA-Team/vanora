import { describe, expect, it } from "vitest";
import type { AgentSessionEvent } from "../src/core/agent-session.ts";
import { ToolExecutionUpdateAccumulator } from "../src/core/tool-update-accumulator.ts";
import { toJsonEvent } from "../src/modes/json-event.ts";

describe("ToolExecutionUpdateAccumulator", () => {
	it("accumulates JSON/RPC deltas by toolCallId and replaces them with the final result", () => {
		const accumulator = new ToolExecutionUpdateAccumulator();
		const events: AgentSessionEvent[] = [
			{
				type: "tool_execution_update",
				toolCallId: "call-a",
				toolName: "bash",
				args: {},
				partialResult: { updateMode: "delta", content: [{ type: "text", text: "first " }], details: undefined },
			},
			{
				type: "tool_execution_update",
				toolCallId: "call-b",
				toolName: "bash",
				args: {},
				partialResult: { updateMode: "delta", content: [{ type: "text", text: "other" }], details: undefined },
			},
			{
				type: "tool_execution_update",
				toolCallId: "call-a",
				toolName: "bash",
				args: {},
				partialResult: { updateMode: "delta", content: [{ type: "text", text: "second" }], details: undefined },
			},
		];
		const wireEvents = events.map((event) => toJsonEvent(event));
		const streamed = new Map<string, ReturnType<typeof accumulator.update>>();
		expect(
			wireEvents
				.filter((event) => event.type === "tool_execution_update")
				.map((event) =>
					event.partialResult.content[0]?.type === "text" ? event.partialResult.content[0].text : "",
				),
		).toEqual(["first ", "other", "second"]);

		for (const event of wireEvents) {
			if (event.type === "tool_execution_update") {
				streamed.set(event.toolCallId, accumulator.update(event.toolCallId, event.partialResult));
			}
		}

		expect(streamed.get("call-a")?.content).toEqual([{ type: "text", text: "first second" }]);
		expect(streamed.get("call-b")?.content).toEqual([{ type: "text", text: "other" }]);

		const finalResult = {
			content: [{ type: "text" as const, text: "authoritative final output" }],
			details: undefined,
		};
		const finalEvent = toJsonEvent({
			type: "tool_execution_end",
			toolCallId: "call-a",
			toolName: "bash",
			result: finalResult,
			isError: false,
		});
		if (finalEvent.type !== "tool_execution_end") throw new Error("Expected tool execution end event");
		expect(accumulator.finish(finalEvent.toolCallId, finalEvent.result)).toBe(finalResult);
		expect(accumulator.update("call-a", { content: [], details: undefined }).content).toEqual([]);

		const snapshot = accumulator.update("snapshot-call", {
			content: [{ type: "text", text: "snapshot" }],
			details: undefined,
		});
		expect(
			accumulator.update("snapshot-call", {
				updateMode: "delta",
				content: [{ type: "text", text: " + delta" }],
				details: undefined,
			}).content,
		).toEqual([{ type: "text", text: "snapshot + delta" }]);
		expect(snapshot.content).toEqual([{ type: "text", text: "snapshot" }]);
		expect(
			accumulator.update("snapshot-call", {
				content: [{ type: "text", text: "replacement snapshot" }],
				details: undefined,
			}).content,
		).toEqual([{ type: "text", text: "replacement snapshot" }]);
	});

	it("can bound live text while accepting the full authoritative final result", () => {
		const accumulator = new ToolExecutionUpdateAccumulator({ maxTextChars: 4 });
		const live = accumulator.update("call", {
			updateMode: "delta",
			content: [{ type: "text", text: "123456" }],
			details: undefined,
		});
		expect(live.content).toEqual([{ type: "text", text: "3456" }]);

		const final = { content: [{ type: "text" as const, text: "complete output" }], details: undefined };
		expect(accumulator.finish("call", final)).toBe(final);
	});
});
