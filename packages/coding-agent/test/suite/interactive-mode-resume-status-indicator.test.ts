import { describe, expect, it, vi } from "vitest";
import { MissingSessionCwdError } from "../../src/core/session-cwd.ts";
import { InteractiveMode } from "../../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../../src/modes/interactive/theme/theme.ts";

initTheme("dark");

// Users reported that clicking a session in the resume picker froze the UI with no
// feedback until the (slow) session switch finished: handleResumeSession cleared any
// status indicator before awaiting runtimeHost.switchSession() instead of showing one.
// This verifies a "working" indicator spans the full switch and is cleared afterward,
// on success, on cancellation, and on error.

type ResumeContext = {
	ui: { requestRender: () => void };
	runtimeHost: { switchSession: (sessionPath: string, options: unknown) => Promise<{ cancelled: boolean }> };
	showStatusIndicator: (indicator: { kind: string; message: string }) => void;
	clearStatusIndicator: () => void;
	showStatus: (message: string) => void;
	createProjectTrustContext: (cwd: string) => unknown;
	promptForMissingSessionCwd: (error: MissingSessionCwdError) => Promise<string | undefined>;
	handleFatalRuntimeError: (message: string, error: unknown) => { cancelled: boolean };
};

type InteractiveModePrototype = {
	handleResumeSession(this: ResumeContext, sessionPath: string, options?: unknown): Promise<{ cancelled: boolean }>;
};

const interactiveModePrototype = InteractiveMode.prototype as unknown as InteractiveModePrototype;

function createContext(switchSession: ResumeContext["runtimeHost"]["switchSession"]) {
	const shown: string[] = [];
	let cleared = 0;
	const context: ResumeContext = {
		ui: { requestRender: vi.fn() },
		runtimeHost: { switchSession },
		showStatusIndicator: (indicator) => {
			shown.push(indicator.message);
		},
		clearStatusIndicator: () => {
			cleared += 1;
		},
		showStatus: vi.fn(),
		createProjectTrustContext: vi.fn(),
		promptForMissingSessionCwd: vi.fn(),
		handleFatalRuntimeError: vi.fn(() => ({ cancelled: true })),
	};
	return { context, shown, clearedCount: () => cleared };
}

describe("handleResumeSession status indicator", () => {
	it("shows a working indicator for the full switch and clears it on success", async () => {
		const { promise, resolve: resolveSwitch } = Promise.withResolvers<{ cancelled: boolean }>();
		const switchSession = vi.fn(() => promise);
		const { context, shown, clearedCount } = createContext(switchSession);

		const pending = interactiveModePrototype.handleResumeSession.call(context, "/path/to/session.jsonl");

		expect(shown).toEqual(["Resuming session"]);
		expect(clearedCount()).toBe(0);

		resolveSwitch({ cancelled: false });
		const result = await pending;

		expect(result).toEqual({ cancelled: false });
		expect(clearedCount()).toBe(1);
		expect(context.showStatus).toHaveBeenCalledWith("Resumed session");
	});

	it("clears the indicator when the switch is cancelled", async () => {
		const switchSession = vi.fn(async () => ({ cancelled: true }));
		const { context, shown, clearedCount } = createContext(switchSession);

		const result = await interactiveModePrototype.handleResumeSession.call(context, "/path/to/session.jsonl");

		expect(shown).toEqual(["Resuming session"]);
		expect(clearedCount()).toBe(1);
		expect(result).toEqual({ cancelled: true });
		expect(context.showStatus).not.toHaveBeenCalled();
	});

	it("clears the indicator when the switch throws", async () => {
		const switchSession = vi.fn(async () => {
			throw new Error("boom");
		});
		const { context, shown, clearedCount } = createContext(switchSession);

		await interactiveModePrototype.handleResumeSession.call(context, "/path/to/session.jsonl");

		expect(shown).toEqual(["Resuming session"]);
		expect(clearedCount()).toBe(1);
		expect(context.handleFatalRuntimeError).toHaveBeenCalled();
	});

	it("re-shows the indicator for the retried switch after a missing-cwd prompt", async () => {
		const switchSession = vi.fn(async () => ({ cancelled: false }));
		const { context, shown, clearedCount } = createContext(switchSession);
		switchSession.mockRejectedValueOnce(
			new MissingSessionCwdError({
				sessionFile: "/path/to/session.jsonl",
				sessionCwd: "/old/cwd",
				fallbackCwd: "/fallback",
			}),
		);
		context.promptForMissingSessionCwd = vi.fn(async () => "/new/cwd");

		const result = await interactiveModePrototype.handleResumeSession.call(context, "/path/to/session.jsonl");

		expect(shown).toEqual(["Resuming session", "Resuming session"]);
		expect(clearedCount()).toBe(2);
		expect(result).toEqual({ cancelled: false });
		expect(context.showStatus).toHaveBeenCalledWith("Resumed session in current cwd");
	});
});
