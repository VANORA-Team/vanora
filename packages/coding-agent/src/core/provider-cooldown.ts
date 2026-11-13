import { sleep } from "../utils/sleep.ts";

/**
 * A process-wide clock for provider rate limits. Every agent that meets a rate limit notes it
 * here instead of backing off on its own private schedule, so all of the root's agents wait out
 * the same window and none of them burns its retry budget firing into a still-open limit.
 */
export class ProviderCooldown {
	private openUntil = 0;

	/**
	 * Recognize a rate-limit error. Kept broad on purpose: providers phrase the refusal as an HTTP
	 * 429, "rate limit", "quota" or "too many requests", sometimes buried after other text.
	 */
	isRateLimited(errorMessage: string | undefined): boolean {
		return (
			errorMessage !== undefined && /rate.?limit|(^|[^0-9])429([^0-9]|$)|quota|too many requests/i.test(errorMessage)
		);
	}

	/** Parse a provider's "retry after N seconds" hint when the message carries one. */
	private retryAfterMs(errorMessage: string | undefined): number {
		if (!errorMessage) return 0;
		const match = /retry[- ]after\D{0,5}(\d{1,4})/i.exec(errorMessage);
		if (!match) return 0;
		// Cap the hint: a hostile or absurd value must not silence the process for an hour.
		return Math.min(Number(match[1]), 600) * 1000;
	}

	/** Record a rate limit: the window extends to the longest outstanding obligation. */
	note(errorMessage: string | undefined): void {
		if (!this.isRateLimited(errorMessage)) return;
		const window = Math.max(DEFAULT_COOLDOWN_WINDOW_MS, this.retryAfterMs(errorMessage));
		this.openUntil = Math.max(this.openUntil, Date.now() + window);
	}

	remainingMs(): number {
		return Math.max(0, this.openUntil - Date.now());
	}

	/** Resolve once the window has closed. Abortable; resolves at once when already open. */
	async waitUntilOpen(signal?: AbortSignal): Promise<void> {
		while (this.remainingMs() > 0) {
			await sleep(this.remainingMs(), signal);
		}
	}
}

export const DEFAULT_COOLDOWN_WINDOW_MS = 60_000;

export const providerCooldown = new ProviderCooldown();
