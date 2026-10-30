import { setKeybindings, stripTerminalSequences, visibleWidth } from "vanora/tui";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import type { SessionInfo } from "../src/core/session-manager.ts";
import { PromptInput } from "../src/modes/interactive/components/prompt-input.ts";
import { SessionSelectorComponent } from "../src/modes/interactive/components/session-selector.ts";
import { WelcomeScreen } from "../src/modes/interactive/components/welcome-screen.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

async function flushPromises(): Promise<void> {
	await new Promise<void>((resolve) => {
		setImmediate(resolve);
	});
}

function makeSession(overrides: Partial<SessionInfo> & { id: string }): SessionInfo {
	return {
		path: overrides.path ?? `/tmp/${overrides.id}.jsonl`,
		id: overrides.id,
		cwd: overrides.cwd ?? "",
		name: overrides.name,
		created: overrides.created ?? new Date(0),
		modified: overrides.modified ?? new Date(0),
		messageCount: overrides.messageCount ?? 1,
		firstMessage: overrides.firstMessage ?? "hello",
		allMessagesText: overrides.allMessagesText ?? "hello",
	};
}

// Kitty keyboard protocol encoding for Ctrl+R
const CTRL_R = "\x1b[114;5u";

describe("session selector rename", () => {
	beforeAll(() => {
		initTheme("dark");
	});

	beforeEach(() => {
		// Ensure test isolation: keybindings are a global singleton
		setKeybindings(new KeybindingsManager());
	});

	it.each([120, 74, 40, 24])("shows every /resume shortcut without truncation at input width %i", async (width) => {
		const sessions = [makeSession({ id: "a" })];
		const keybindings = new KeybindingsManager();
		const selector = new SessionSelectorComponent(
			async () => sessions,
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			{ showRenameHint: true, keybindings },
		);
		await flushPromises();

		const lines = selector.render(width).map(stripTerminalSequences);
		const output = lines.join(" ").replace(/\s+/g, " ");
		for (const hint of [
			"tab scope",
			"ctrl+s sort",
			"ctrl+n named",
			"ctrl+d delete",
			"ctrl+p path (off)",
			"ctrl+r rename",
		]) {
			expect(output).toContain(hint);
		}
		expect(lines.some((line) => line.includes("ctrl+r rename"))).toBe(true);
		expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
	});

	it.each([
		[80, 24],
		[120, 40],
		[40, 24],
	])("keeps the complete rename hint visible in the %ix%i homepage input", async (width, rows) => {
		const sessions = Array.from({ length: 10 }, (_, index) => makeSession({ id: String(index) }));
		const selector = new SessionSelectorComponent(
			async () => sessions,
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			{ showRenameHint: true, keybindings: new KeybindingsManager() },
		);
		await flushPromises();
		const home = new WelcomeScreen(
			new PromptInput(
				selector,
				() => undefined,
				() => undefined,
			),
			() => rows,
			"0.0.1",
		);
		const lines = home.render(width).map(stripTerminalSequences);
		const content = lines
			.map((line) => line.replace(/│/g, ""))
			.join(" ")
			.replace(/\s+/g, " ");
		expect(content).toContain("ctrl+r rename");
		expect(lines.some((line) => line.includes("ctrl+r rename"))).toBe(true);
		expect(lines).toHaveLength(rows);
		expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
	});

	it("wraps the configured rename shortcut without shortening its label", async () => {
		const keybindings = new KeybindingsManager({ "app.session.rename": ["ctrl+r", "ctrl+shift+r"] });
		setKeybindings(keybindings);
		const selector = new SessionSelectorComponent(
			async () => [],
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			{ showRenameHint: true, keybindings },
		);
		await flushPromises();
		const output = selector.render(40).map(stripTerminalSequences).join(" ").replace(/\s+/g, " ");
		expect(output).toContain("ctrl+r/ctrl+shift+r rename");
	});

	it("wraps the complete delete confirmation in a narrow input", async () => {
		const selector = new SessionSelectorComponent(
			async () => [makeSession({ id: "a" })],
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
		);
		await flushPromises();
		selector.handleInput("\x04");
		const lines = selector.render(24).map(stripTerminalSequences);
		const output = lines.join(" ").replace(/\s+/g, " ");
		expect(output).toContain("Delete session?");
		expect(output).toContain("confirm");
		expect(output).toContain("cancel");
		expect(lines.every((line) => visibleWidth(line) <= 24)).toBe(true);
		selector.handleInput("\x1b");
	});

	it("wraps status messages instead of truncating the explanation", async () => {
		const session = makeSession({ id: "active" });
		const selector = new SessionSelectorComponent(
			async () => [session],
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			undefined,
			session.path,
		);
		await flushPromises();
		try {
			selector.handleInput("\x04");
			const output = selector.render(24).map(stripTerminalSequences).join(" ").replace(/\s+/g, " ");
			expect(output).toContain("Cannot delete the currently active session");
		} finally {
			selector.handleInput("\x1b");
		}
	});

	it("does not show rename hint in --resume picker configuration", async () => {
		const sessions = [makeSession({ id: "a" })];
		const keybindings = new KeybindingsManager();
		const selector = new SessionSelectorComponent(
			async () => sessions,
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			{ showRenameHint: false, keybindings },
		);
		await flushPromises();

		const output = selector.render(120).join("\n");
		expect(output).not.toContain("ctrl+r");
		expect(output).not.toContain("rename");
	});

	it("enters rename mode on Ctrl+R and submits with Enter", async () => {
		const sessions = [makeSession({ id: "a", name: "Old" })];
		const renameSession = vi.fn(async () => {});

		const keybindings = new KeybindingsManager();
		const selector = new SessionSelectorComponent(
			async () => sessions,
			async () => [],
			() => {},
			() => {},
			() => {},
			() => {},
			{ renameSession, showRenameHint: true, keybindings },
		);
		await flushPromises();

		selector.getSessionList().handleInput(CTRL_R);
		await flushPromises();

		// Rename mode layout
		const output = selector.render(120).join("\n");
		expect(output).toContain("Rename Session");
		expect(output).not.toContain("Resume Session");

		// Type and submit
		selector.handleInput("X");
		selector.handleInput("\r");
		await flushPromises();

		expect(renameSession).toHaveBeenCalledTimes(1);
		expect(renameSession).toHaveBeenCalledWith(sessions[0]!.path, "XOld");
	});
});
