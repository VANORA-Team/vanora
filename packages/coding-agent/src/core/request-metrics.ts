/**
 * Timing and token metrics of the most recent successful provider request.
 *
 * The values come from the agent loop's own clock, so they describe the request as the provider
 * served it: time to first token, output throughput, and context usage.
 */
export interface RequestMetrics {
	/**
	 * Milliseconds from sending the request to the first streamed content block. Providers that
	 * stream no content blocks fall back to the time until the response started.
	 */
	ttftMs?: number;
	/** Output tokens the provider reported for the response. */
	outputTokens: number;
	/**
	 * Output tokens per second: all provider-reported output tokens divided by the time after the
	 * first streamed content block, so time to first token is excluded from the denominator. Absent
	 * when the provider reported no output tokens or the measured window is not positive.
	 */
	tokensPerSecond?: number;
	/** Current context window usage in percent, from `getContextUsage()`. */
	contextPercent?: number;
}

/** Clock readings of one provider request, taken from a monotonic timer. */
export interface RequestTimings {
	/** When the request was handed to the provider. */
	requestSentAt?: number;
	/** When the provider started responding, i.e. the first `message_start` of the request. */
	responseStartedAt?: number;
	/** When the first content block (text, thinking, or tool call) arrived. */
	firstContentAt?: number;
	/** When the finished message was received. */
	completedAt: number;
	/** Output tokens the provider reported for the response. */
	outputTokens: number;
}

/**
 * Derive request metrics from clock readings.
 *
 * Time to first token needs the send time and a response anchor: the first streamed content block,
 * or, for providers that stream no blocks, the start of the response. Output throughput divides the
 * provider-reported output tokens by the window after the first streamed block only, because a
 * response without a first block has no measurable generation window; a zero, missing, or
 * unbounded rate stays absent instead of being reported as a number.
 */
export function computeRequestMetrics(timings: RequestTimings): RequestMetrics {
	const anchorAt = timings.firstContentAt ?? timings.responseStartedAt;
	const outputTokens = Number.isFinite(timings.outputTokens) && timings.outputTokens > 0 ? timings.outputTokens : 0;

	const ttftMs =
		timings.requestSentAt === undefined || anchorAt === undefined
			? undefined
			: Math.round(anchorAt - timings.requestSentAt);

	// Only a streamed first block gives a generation window that excludes the time to first token.
	const generationMs = timings.firstContentAt === undefined ? undefined : timings.completedAt - timings.firstContentAt;
	const roundedRate =
		outputTokens > 0 && generationMs !== undefined && generationMs > 0
			? Math.round((outputTokens / generationMs) * 1000 * 10) / 10
			: undefined;

	return {
		...(ttftMs === undefined ? {} : { ttftMs }),
		outputTokens,
		...(roundedRate === undefined || roundedRate <= 0 ? {} : { tokensPerSecond: roundedRate }),
	};
}
