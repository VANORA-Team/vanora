export type UsageSnapshot =
	| {
			totalTokens?: number;
			input?: number;
			output?: number;
			cacheRead?: number;
			cacheWrite?: number;
	  }
	| null
	| undefined;

export function tokenDeltaFromUsage(usage: UsageSnapshot): number {
	if (!usage) return 0;
	if (typeof usage.totalTokens === "number" && Number.isFinite(usage.totalTokens))
		return Math.max(0, usage.totalTokens);
	const positive = (value: unknown): number => {
		const number = Number(value);
		return Number.isFinite(number) && number > 0 ? number : 0;
	};
	return positive(usage.input) + positive(usage.output) + positive(usage.cacheRead) + positive(usage.cacheWrite);
}
