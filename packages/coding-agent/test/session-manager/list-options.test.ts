import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { type SessionInfo, SessionManager } from "../../src/core/session-manager.ts";

let sessionDir: string;
let cwd: string;

beforeEach(() => {
	sessionDir = mkdtempSync(join(tmpdir(), "vanora-session-list-options-"));
	cwd = join(sessionDir, "project");
});

afterEach(() => {
	rmSync(sessionDir, { recursive: true, force: true });
});

function createSession(project = cwd): SessionManager {
	const session = SessionManager.create(project, sessionDir);
	session.appendMessage({
		role: "user",
		content: [
			{ type: "text", text: "first" },
			{ type: "text", text: "request" },
		],
		timestamp: 1,
	});
	session.appendMessage({
		role: "assistant",
		content: [{ type: "text", text: "reply" }],
		api: "openai-completions",
		provider: "openai",
		model: "test",
		usage: {
			input: 1,
			output: 1,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 2,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "stop",
		timestamp: 2,
	});
	session.appendMessage({ role: "user", content: "later request", timestamp: 3 });
	session.appendSessionInfo("Session title");
	return session;
}

describe("SessionManager.list", () => {
	it("includes searchable text and metadata", async () => {
		const session = createSession();
		const [listed] = await SessionManager.list(cwd, sessionDir);

		expect(listed?.allMessagesText).toBe("first request reply later request");
		expect(listed).toMatchObject({
			name: "Session title",
			messageCount: 3,
			firstMessage: "first request",
			modified: new Date(3),
		});
		expect(session.getSessionInfo()).toEqual({ ...listed, allMessagesText: "" });
	});

	it("applies cwd filtering to progress updates", async () => {
		const current = createSession();
		createSession(join(sessionDir, "other-project"));
		const partials: SessionInfo[][] = [];
		const sessions = await SessionManager.list(cwd, sessionDir, (_loaded, _total, partial) => {
			if (partial) partials.push([...partial]);
		});

		expect(sessions.map((session) => session.path)).toEqual([current.getSessionFile()]);
		expect(partials.length).toBeGreaterThan(0);
		expect(partials.at(-1)).toEqual(sessions);
		for (const session of partials.flat()) expect(session.cwd).toBe(cwd);
	});

	it("retains the first nonempty user message after empty messages", async () => {
		const session = SessionManager.create(cwd, sessionDir);
		session.appendMessage({ role: "user", content: "", timestamp: 1 });
		session.appendMessage({ role: "user", content: "title fallback", timestamp: 2 });
		session.appendMessage({ role: "user", content: "later", timestamp: 3 });
		const sessions = await SessionManager.list(cwd, sessionDir);
		expect(sessions[0]).toMatchObject({
			firstMessage: "title fallback",
			messageCount: 3,
			allMessagesText: "title fallback later",
		});
	});

	it("propagates cancellation", async () => {
		createSession();
		const controller = new AbortController();
		await expect(
			SessionManager.list(cwd, sessionDir, () => controller.abort(), controller.signal),
		).rejects.toMatchObject({ name: "AbortError" });
		await expect(SessionManager.list(cwd, sessionDir, undefined, controller.signal)).rejects.toMatchObject({
			name: "AbortError",
		});
	});
});
