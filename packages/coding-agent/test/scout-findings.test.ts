import { mkdtempSync, readFileSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { type ScoutFindingsIdentity, ScoutFindingsStore } from "../src/core/scout-findings.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { createFindingsTool } from "../src/core/tools/scout-findings.ts";

const tempDirs: string[] = [];
afterEach(() => {
	for (const path of tempDirs.splice(0)) rmSync(path, { recursive: true, force: true });
});

function setup(projectCwd = mkdtempSync(join(tmpdir(), "scout-findings-"))) {
	tempDirs.push(projectCwd);
	const sessionManager = SessionManager.inMemory();
	const ownerId = sessionManager.getSessionId();
	let branchId = "branch-a";
	const store = new ScoutFindingsStore({
		sessionManager,
		projectCwd,
		ownerId,
		getBranchId: () => branchId,
	});
	const scout: ScoutFindingsIdentity = { role: "scout", ownerId, branchId, agentId: "agent-scout", taskId: "task-1" };
	const reader: ScoutFindingsIdentity = { ...scout, role: "worker", agentId: "agent-worker" };
	return {
		sessionManager,
		projectCwd,
		store,
		scout,
		reader,
		setBranch: (id: string) => {
			branchId = id;
		},
	};
}

const draft = {
	topic: "session storage",
	paths: ["src/core/session-manager.ts"],
	finding: "Custom entries are appended as children of the active leaf.",
	evidence: ["appendCustomEntry creates parentId from leafId"],
};

describe("ScoutFindingsStore", () => {
	it("persists readable Markdown and supports list, search, and inspect for every role", () => {
		const { projectCwd, store, scout, reader, sessionManager } = setup();
		const created = store.append(scout, draft);
		const markdown = readFileSync(join(projectCwd, created.filePath), "utf8");
		expect(markdown).toContain("# session storage");
		expect(markdown).toContain("## Finding");
		expect(markdown).toContain(draft.finding);
		expect(sessionManager.getBranch()).toHaveLength(0);
		expect(store.list(reader)).toEqual([created]);
		expect(store.search(reader, "active leaf")).toEqual([created]);
		expect(store.inspect(reader, created.filePath)).toEqual(created);
		expect(store.inspect(reader, ".vanora/findings/missing.md")).toBeUndefined();
	});

	it("reads project findings independently of session history and branch changes", () => {
		const { projectCwd, store, scout, setBranch } = setup();
		const created = store.append(scout, draft);
		setBranch("branch-b");
		expect(store.list({ ...scout, branchId: "branch-b" })).toEqual([created]);

		const newSession = SessionManager.inMemory();
		const restoredStore = new ScoutFindingsStore({
			sessionManager: newSession,
			projectCwd,
			ownerId: newSession.getSessionId(),
			getBranchId: () => "new-root-branch",
		});
		expect(
			restoredStore.list({
				role: "worker",
				ownerId: newSession.getSessionId(),
				branchId: "new-root-branch",
				agentId: "agent-new",
				taskId: "task-new",
			}),
		).toEqual([created]);
	});

	it("deduplicates archived reports across store reconstruction and preserves provenance", () => {
		const { projectCwd, store, scout } = setup();
		const archive = {
			...draft,
			sourceAttempt: 2,
			sourceStatus: "reported",
			reportId: "task-1:2",
			chunkIndex: 0,
			chunkCount: 3,
			archiveKey: "scout:task-1:2:0",
		};
		const first = store.append(scout, archive);
		const restoredStore = new ScoutFindingsStore({
			sessionManager: SessionManager.inMemory(),
			projectCwd,
			ownerId: "another-owner",
			getBranchId: () => "branch-b",
		});
		const restored = restoredStore.append(
			{
				role: "scout",
				ownerId: "another-owner",
				branchId: "branch-b",
				agentId: "agent-restored",
				taskId: "task-1",
			},
			archive,
		);
		expect(restored).toEqual(first);
		expect(
			restoredStore.list({
				role: "scout",
				ownerId: "another-owner",
				branchId: "branch-b",
				agentId: "agent-restored",
				taskId: "task-1",
			}),
		).toHaveLength(1);
		expect(first).toMatchObject({
			sourceOwnerId: scout.ownerId,
			sourceBranchId: scout.branchId,
			sourceAttempt: 2,
			reportId: "task-1:2",
			chunkIndex: 0,
			chunkCount: 3,
		});
	});

	it("adds numeric suffixes for title collisions and keeps Unicode titles readable", () => {
		const { store, scout } = setup();
		const first = store.append(scout, draft);
		const second = store.append(scout, { ...draft, finding: "A second observation." });
		const chinese = store.append(scout, { ...draft, topic: "会话存储", finding: "发现记录" });
		expect(first.filePath).toBe(".vanora/findings/session-storage.md");
		expect(second.filePath).toBe(".vanora/findings/session-storage-2.md");
		expect(chinese.filePath).toBe(".vanora/findings/会话存储.md");
		expect(store.list(scout)).toHaveLength(3);
	});

	it("returns concise list/write results and reads the full record only on inspect", async () => {
		const { store, scout } = setup();
		const tool = createFindingsTool(store, scout);
		const signal = new AbortController().signal;
		const written = await tool.execute(
			"write-call",
			{ action: "write", ...draft },
			signal,
			undefined,
			undefined as never,
		);
		expect(written.content[0]?.type === "text" ? written.content[0].text : "").toContain(
			".vanora/findings/session-storage.md",
		);
		expect(written.content[0]?.type === "text" ? written.content[0].text : "").not.toContain(draft.finding);

		const listed = await tool.execute("list-call", { action: "list" }, signal, undefined, undefined as never);
		const listedText = listed.content[0]?.type === "text" ? listed.content[0].text : "";
		expect(listedText).toContain("session storage");
		expect(listedText).not.toContain(draft.finding);

		const inspected = await tool.execute(
			"inspect-call",
			{ action: "inspect", path: ".vanora/findings/session-storage.md" },
			signal,
			undefined,
			undefined as never,
		);
		expect(inspected.content[0]?.type === "text" ? inspected.content[0].text : "").toContain(draft.finding);
	});

	it("restricts writes to scouts and verifies owner and active branch", () => {
		const { store, scout, reader, setBranch } = setup();
		expect(() => store.append(reader, draft)).toThrow("Only scouts");
		expect(() => store.list({ ...reader, ownerId: "other-root" })).toThrow("owner");
		expect(() => store.append({ ...scout, branchId: "wrong-branch" }, draft)).toThrow("branch");
		setBranch("branch-b");
		expect(() => store.list(scout)).toThrow("branch");
	});

	it("rejects a symlinked findings directory", () => {
		const projectCwd = mkdtempSync(join(tmpdir(), "scout-findings-"));
		tempDirs.push(projectCwd);
		const outside = mkdtempSync(join(tmpdir(), "scout-findings-outside-"));
		tempDirs.push(outside);
		symlinkSync(outside, join(projectCwd, ".vanora"));
		const sessionManager = SessionManager.inMemory();
		const ownerId = sessionManager.getSessionId();
		const store = new ScoutFindingsStore({
			sessionManager,
			projectCwd,
			ownerId,
			getBranchId: () => "branch-a",
		});
		const scout: ScoutFindingsIdentity = {
			role: "scout",
			ownerId,
			branchId: "branch-a",
			agentId: "agent-scout",
			taskId: "task-1",
		};
		expect(() => store.append(scout, draft)).toThrow("real directory");
	});
});
