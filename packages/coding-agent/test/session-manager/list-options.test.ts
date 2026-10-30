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

describe("SessionManager.list options", () => {
	it("omits searchable text without changing sidebar metadata", async () => {
		const session = createSession();
		const [full] = await SessionManager.list(cwd, sessionDir);
		const [metadata] = await SessionManager.list(cwd, sessionDir, undefined, undefined, {
			includeMessagesText: false,
		});

		expect(full?.allMessagesText).toBe("first request reply later request");
		expect(metadata).toEqual({ ...full, allMessagesText: "" });
		expect(metadata).toMatchObject({
			name: "Session title",
			messageCount: 3,
			firstMessage: "first request",
			modified: new Date(3),
		});
		expect(session.getSessionInfo()).toEqual(metadata);
		const options = { includeMessagesText: false };
		expect(await SessionManager.list(cwd, sessionDir, undefined, undefined, options)).toEqual([metadata]);
		session.appendSessionInfo("Renamed session");
		const [renamed] = await SessionManager.list(cwd, sessionDir, undefined, undefined, options);
		expect(renamed).toMatchObject({ ...metadata, name: "Renamed session" });
		expect(session.getSessionInfo()).toEqual(renamed);
	});

	it("includes searchable text when explicitly enabled", async () => {
		createSession();
		const sessions = await SessionManager.list(cwd, sessionDir, undefined, undefined, {
			includeMessagesText: true,
		});
		expect(sessions[0]?.allMessagesText).toBe("first request reply later request");
	});

	it("applies metadata-only mode and cwd filtering to progress updates", async () => {
		const current = createSession();
		createSession(join(sessionDir, "other-project"));
		const partials: SessionInfo[][] = [];
		const sessions = await SessionManager.list(
			cwd,
			sessionDir,
			(_loaded, _total, partial) => {
				if (partial) partials.push([...partial]);
			},
			undefined,
			{ includeMessagesText: false },
		);

		expect(sessions.map((session) => session.path)).toEqual([current.getSessionFile()]);
		expect(partials.length).toBeGreaterThan(0);
		expect(partials.at(-1)).toEqual(sessions);
		for (const session of partials.flat()) {
			expect(session.cwd).toBe(cwd);
			expect(session.allMessagesText).toBe("");
			expect(session.firstMessage).toBe("first request");
		}
	});

	it("retains the first nonempty user message after empty messages", async () => {
		const session = SessionManager.create(cwd, sessionDir);
		session.appendMessage({ role: "user", content: "", timestamp: 1 });
		session.appendMessage({ role: "user", content: "title fallback", timestamp: 2 });
		session.appendMessage({ role: "user", content: "later", timestamp: 3 });
		const sessions = await SessionManager.list(cwd, sessionDir, undefined, undefined, {
			includeMessagesText: false,
		});
		expect(sessions[0]).toMatchObject({
			firstMessage: "title fallback",
			messageCount: 3,
			allMessagesText: "",
		});
	});

	it("propagates cancellation in metadata-only mode", async () => {
		createSession();
		const controller = new AbortController();
		await expect(
			SessionManager.list(cwd, sessionDir, () => controller.abort(), controller.signal, {
				includeMessagesText: false,
			}),
		).rejects.toMatchObject({ name: "AbortError" });
		await expect(
			SessionManager.list(cwd, sessionDir, undefined, controller.signal, { includeMessagesText: false }),
		).rejects.toMatchObject({ name: "AbortError" });
	});
});
