import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ProviderCooldown } from "../src/core/provider-cooldown.ts";

describe("ProviderCooldown", () => {
	beforeEach(() => {
		vi.useFakeTimers();
		vi.setSystemTime(0);
	});
	afterEach(() => {
		vi.useRealTimers();
	});

	it("recognizes rate-limit errors in their common phrasings and nothing else", () => {
		const cooldown = new ProviderCooldown();
		expect(cooldown.isRateLimited("429 Too Many Requests")).toBe(true);
		expect(cooldown.isRateLimited("HTTP 429: capacity")).toBe(true);
		expect(cooldown.isRateLimited("rate limit exceeded for org")).toBe(true);
		expect(cooldown.isRateLimited("RateLimitError: slow down")).toBe(true);
		expect(cooldown.isRateLimited("quota exhausted for this key")).toBe(true);
		expect(cooldown.isRateLimited("you are sending too many requests")).toBe(true);
		// A number that merely contains 429 is not the status code.
		expect(cooldown.isRateLimited("1429 items rejected")).toBe(false);
		expect(cooldown.isRateLimited("overloaded_error")).toBe(false);
		expect(cooldown.isRateLimited("invalid input")).toBe(false);
		expect(cooldown.isRateLimited(undefined)).toBe(false);
	});

	it("notes a rate limit as a sixty-second shared window and extends it on later notes", () => {
		const cooldown = new ProviderCooldown();
		cooldown.note("429 too many requests");
		expect(cooldown.remainingMs()).toBe(60_000);
		vi.setSystemTime(30_000);
		// Another agent hits the limit: the window restarts for everyone.
		cooldown.note("rate limit exceeded");
		expect(cooldown.remainingMs()).toBe(60_000);
		vi.setSystemTime(75_000);
		expect(cooldown.remainingMs()).toBe(15_000);
		vi.setSystemTime(90_000);
		expect(cooldown.remainingMs()).toBe(0);
	});

	it("follows the provider's retry-after hint, capped", () => {
		const cooldown = new ProviderCooldown();
		cooldown.note("rate limit exceeded; retry after 120 seconds");
		expect(cooldown.remainingMs()).toBe(120_000);
		const capped = new ProviderCooldown();
		capped.note("rate limit exceeded; retry after 99999 seconds");
		expect(capped.remainingMs()).toBe(600_000);
		// A hint shorter than the default window loses to the window.
		const windowed = new ProviderCooldown();
		windowed.note("rate limit exceeded; retry after 5 seconds");
		expect(windowed.remainingMs()).toBe(60_000);
	});

	it("a non-rate-limit error notes nothing", () => {
		const cooldown = new ProviderCooldown();
		cooldown.note("invalid input");
		cooldown.note(undefined);
		expect(cooldown.remainingMs()).toBe(0);
	});

	it("waitUntilOpen resolves only after the window closes, and aborts cleanly", async () => {
		const cooldown = new ProviderCooldown();
		cooldown.note("429 too many requests");
		const waited = cooldown.waitUntilOpen();
		const expectation = expect(waited).resolves.toBeUndefined();
		await vi.advanceTimersByTimeAsync(60_000);
		await expectation;

		const controller = new AbortController();
		cooldown.note("429 too many requests");
		const aborted = cooldown.waitUntilOpen(controller.signal);
		controller.abort();
		await expect(aborted).rejects.toThrow("Aborted");
	});
});
