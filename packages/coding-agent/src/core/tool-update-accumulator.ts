import type { AgentToolResult, AgentToolUpdate } from "@vanora/agent";

export interface ToolExecutionUpdateAccumulatorOptions {
	/** Maximum retained UTF-16 code units per streamed text result. Omitted means unbounded. */
	maxTextChars?: number;
}

/** Rebuilds partial tool results from updates that are keyed by toolCallId. */
export class ToolExecutionUpdateAccumulator {
	private readonly results = new Map<string, AgentToolResult<unknown>>();
	private readonly maxTextChars: number;

	constructor(options: ToolExecutionUpdateAccumulatorOptions = {}) {
		this.maxTextChars = options.maxTextChars ?? Number.POSITIVE_INFINITY;
	}

	/** Apply a snapshot or append a content delta, returning the current partial result. */
	update(toolCallId: string, update: AgentToolUpdate<unknown>): AgentToolResult<unknown> {
		const { updateMode, ...result } = update;
		const previous = this.results.get(toolCallId);
		let accumulated = result;
		if (updateMode === "delta") {
			const content = [...(previous?.content ?? [])];
			for (const block of result.content) {
				const last = content.at(-1);
				if (block.type === "text" && last?.type === "text") {
					content[content.length - 1] = { ...last, text: this.keepTail(`${last.text}${block.text}`) };
				} else {
					content.push(block.type === "text" ? { ...block, text: this.keepTail(block.text) } : block);
				}
			}
			accumulated = { ...result, content };
		}
		this.results.set(toolCallId, accumulated);
		return accumulated;
	}

	/** Replace accumulated progress with the authoritative final result and forget that call. */
	finish(toolCallId: string, result: AgentToolResult<unknown>): AgentToolResult<unknown> {
		this.results.delete(toolCallId);
		return result;
	}

	/** Forget one call, such as after a cancelled UI turn. */
	delete(toolCallId: string): void {
		this.results.delete(toolCallId);
	}

	clear(): void {
		this.results.clear();
	}

	private keepTail(text: string): string {
		if (text.length <= this.maxTextChars) return text;
		let start = text.length - this.maxTextChars;
		if (start > 0) {
			const first = text.charCodeAt(start);
			if (first >= 0xdc00 && first <= 0xdfff) start++;
		}
		return text.slice(start);
	}
}
