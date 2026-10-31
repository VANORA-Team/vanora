import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it } from "vitest";
import { SessionHost } from "../../src/core/session-host.ts";
import { deleteSessionFile, SessionManager } from "../../src/core/session-manager.ts";
import { createHarness, getMessageText, type Harness } from "./harness.ts";

const cleanupFns: Array<() => void | Promise<void>> = [];

afterEach(async () => {
	for (const cleanup of cleanupFns.splice(0).reverse()) await cleanup();
});

async function setup(sessionManager?: SessionManager) {
	const tempDir = mkdtempSync(join(tmpdir(), "vanora-child-storage-"));
	const sessionDir = join(tempDir, "sessions");
	cleanupFns.push(() => rmSync(tempDir, { recursive: true, force: true }));

	const root = await createHarness({
		sessionManager: sessionManager ?? SessionManager.create(tempDir, sessionDir),
	});
	cleanupFns.push(() => root.cleanup());

	const children = await createHost(root);
	return { root, host: children.host, children: children.harnesses, tempDir, sessionDir };
}

async function createHost(root: Harness) {
	const harnesses: Harness[] = [];
	const host = new SessionHost({
		createSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			cleanupFns.push(() => child.cleanup());
			harnesses.push(child);
			return child.session;
		},
	});
	cleanupFns.push(() => host.dispose());
	host.attach(root.session);
	return { host, harnesses };
}

describe("child session storage", () => {
	it("stores child sessions under the parent session directory without filtering listings", async () => {
		const { root, host, tempDir, sessionDir } = await setup();
		const parentId = root.session.sessionId;
		const child = await host.create({ parentId });
		const childFile = host.inspect(child.id).sessionFile!;

		expect(existsSync(childFile)).toBe(true);
		expect(dirname(childFile)).toBe(join(sessionDir, parentId, "children"));

		const childIds = (await SessionManager.list(tempDir, sessionDir)).map((session) => session.id);
		expect(childIds).toContain(parentId);
		expect(childIds).not.toContain(child.id);

		const allIds = (await SessionManager.listAll(sessionDir)).map((session) => session.id);
		expect(allIds).not.toContain(child.id);

		const grandchild = await host.create({ parentId: child.id });
		expect(dirname(host.inspect(grandchild.id).sessionFile!)).toBe(
			join(sessionDir, parentId, "children", child.id, "children"),
		);
	});

	it("keeps user forks visible, including forks of a child session", async () => {
		const { root, host, tempDir, sessionDir } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });

		const fork = SessionManager.forkFrom(root.sessionManager.getSessionFile()!, tempDir, sessionDir);
		const childFork = SessionManager.forkFrom(host.inspect(child.id).sessionFile!, tempDir, sessionDir);

		const ids = (await SessionManager.list(tempDir, sessionDir)).map((session) => session.id);
		expect(ids).toContain(fork.getSessionId());
		expect(ids).toContain(childFork.getSessionId());
		expect(ids).not.toContain(child.id);
	});

	it("removes the parent's children directory when the parent session is deleted", async () => {
		const { root, host, tempDir, sessionDir } = await setup();
		const parentId = root.session.sessionId;
		const child = await host.create({ parentId });
		const childFile = host.inspect(child.id).sessionFile!;
		const parentFile = root.sessionManager.getSessionFile()!;
		const identityDir = join(sessionDir, parentId);
		const childrenDir = join(identityDir, "children");
		expect(existsSync(childFile)).toBe(true);
		expect(existsSync(childrenDir)).toBe(true);

		// Close the host first: disposing it writes host state into the child session files.
		await host.dispose();

		// Another root session keeps its own children directory and must stay untouched.
		const other = SessionManager.create(tempDir, sessionDir);
		other.appendMessage({ role: "user", content: "other", timestamp: Date.now() });
		const otherChildrenDir = join(sessionDir, other.getSessionId(), "children");
		mkdirSync(otherChildrenDir, { recursive: true });
		writeFileSync(join(otherChildrenDir, "child.jsonl"), "{}\n");

		// Simulate a machine without the `trash` CLI so the test never moves real files to the trash.
		const result = await deleteSessionFile(parentFile, parentId, { trash: () => ({ ok: false }) });

		expect(result).toEqual({ ok: true, method: "unlink" });
		expect(existsSync(parentFile)).toBe(false);
		expect(existsSync(childrenDir)).toBe(false);
		expect(existsSync(identityDir)).toBe(false);
		expect(existsSync(childFile)).toBe(false);
		expect(existsSync(other.getSessionFile()!)).toBe(true);
		expect(existsSync(otherChildrenDir)).toBe(true);
	});

	it("restores a child and continues its original agent", async () => {
		const { root, host, children } = await setup();
		const child = await host.create({ parentId: root.session.sessionId });
		children[0].setResponses([fauxAssistantMessage("implementation")]);
		await host.send(child.id, "implement parser");
		await host.wait(child.id);
		const childFile = host.inspect(child.id).sessionFile!;
		await host.dispose();

		const restoredRoot = await createHarness({
			sessionManager: SessionManager.open(root.sessionManager.getSessionFile()!),
		});
		cleanupFns.push(() => restoredRoot.cleanup());
		const restored = await createHost(restoredRoot);
		await restored.host.restore(restoredRoot.session.sessionId);

		expect(restored.host.inspect(child.id).sessionFile).toBe(childFile);
		expect(restored.harnesses[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining(["implement parser", "implementation"]),
		);

		restored.harnesses[0].appendResponses([fauxAssistantMessage("fixed")]);
		await restored.host.send(child.id, "review feedback");
		await restored.host.wait(child.id);
		expect(restored.harnesses[0].session.messages.map(getMessageText)).toEqual(
			expect.arrayContaining(["implement parser", "implementation", "review feedback"]),
		);
	});
});
