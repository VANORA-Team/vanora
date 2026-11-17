import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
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
	const scout: ScoutFindingsIdentity = {
		role: "scout",
		ownerId,
		branchId,
		agentId: "agent-scout",
		assignmentId: "task-1",
	};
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
		expect(created.entries).toHaveLength(1);
		expect(store.list(reader)).toEqual([created]);
		expect(store.search(reader, "active leaf")).toEqual([created]);
		expect(store.inspect(reader, created.filePath)).toEqual(created);
		expect(store.inspect(reader, ".vanora/findings/missing.md")).toBeUndefined();
	});

	it("persists provenance under the literal sourceTaskId key, not assignmentId", () => {
		// Finding metadata is on-disk data read back by key. A key rename makes provenance
		// silently disappear from existing findings instead of failing loudly.
		const { projectCwd, store, scout } = setup();
		const created = store.append(scout, draft);
		const markdown = readFileSync(join(projectCwd, created.filePath), "utf8");
		const start = markdown.indexOf("<!-- vanora-finding:metadata\n") + "<!-- vanora-finding:metadata\n".length;
		const end = markdown.indexOf("\n-->", start);
		const metadata = JSON.parse(markdown.slice(start, end)) as Record<string, unknown>;
		// The value under the frozen key is the assignment id from the identity.
		expect(metadata.sourceTaskId).toBe(scout.assignmentId);
		expect(metadata).not.toHaveProperty("assignmentId");
		expect(metadata).not.toHaveProperty("taskId");
		const entries = metadata.entries as Array<Record<string, unknown>>;
		expect(entries[0]?.sourceTaskId).toBe(scout.assignmentId);
		expect(entries[0]).not.toHaveProperty("assignmentId");
		expect(markdown).toContain(`- Source task: ${scout.assignmentId}`);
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
				assignmentId: "task-new",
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
				assignmentId: "task-1",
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
				assignmentId: "task-1",
			}),
		).toHaveLength(1);
		expect(first).toMatchObject({
			sourceOwnerId: scout.ownerId,
			sourceBranchId: scout.branchId,
			entries: [
				{
					sourceAttempt: 2,
					reportId: "task-1:2",
					chunkIndex: 0,
					chunkCount: 3,
				},
			],
		});
	});

	it("groups findings from one assignment and separates assignments with readable filenames", () => {
		const { projectCwd, store, scout } = setup();
		const first = store.append(scout, draft);
		const second = store.append(scout, { ...draft, finding: "A second observation." });
		const sameTitleOtherTask = store.append(
			{ ...scout, assignmentId: "task-2", agentId: "agent-scout-2" },
			{ ...draft, finding: "A separate scout assignment." },
		);
		const chinese = store.append(
			{ ...scout, assignmentId: "task-3", agentId: "agent-scout-3" },
			{ ...draft, topic: "会话存储", finding: "发现记录" },
		);
		expect(first.filePath).toBe(".vanora/findings/session-storage.md");
		expect(second.filePath).toBe(first.filePath);
		expect(second.entries).toHaveLength(2);
		expect(readFileSync(join(projectCwd, first.filePath), "utf8")).toContain("A second observation.");
		expect(sameTitleOtherTask.filePath).toBe(".vanora/findings/session-storage-2.md");
		expect(chinese.filePath).toBe(".vanora/findings/会话存储.md");
		expect(store.list(scout)).toHaveLength(3);
	});

	it("reads existing single-finding files and appends new entries in place", () => {
		const { projectCwd, store, scout } = setup();
		const findingsDir = join(projectCwd, ".vanora", "findings");
		mkdirSync(findingsDir, { recursive: true });
		const filePath = ".vanora/findings/session-storage.md";
		const createdAt = "2026-01-02T03:04:05.000Z";
		const legacyMetadata = {
			id: "legacy-entry",
			filePath,
			sourceTaskId: scout.assignmentId,
			sourceAgentId: scout.agentId,
			topic: draft.topic,
			paths: draft.paths,
			evidence: draft.evidence,
			createdAt,
			sourceOwnerId: scout.ownerId,
			sourceBranchId: scout.branchId,
		};
		writeFileSync(
			join(projectCwd, filePath),
			[
				"<!-- vanora-finding:metadata",
				JSON.stringify(legacyMetadata, null, 2),
				"\n-->",
				"# session storage",
				"",
				"## Finding",
				"",
				draft.finding,
				"",
				"## Evidence",
				...draft.evidence.map((item) => `- ${item}`),
				"",
			].join("\n"),
		);

		const updated = store.append(scout, { ...draft, finding: "A later observation." });
		expect(updated.filePath).toBe(filePath);
		expect(updated.entries.map((entry) => entry.finding)).toEqual([draft.finding, "A later observation."]);
		expect(store.list(scout)).toHaveLength(1);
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

	it("allows writes from any role and verifies owner and active branch", () => {
		const { store, scout, reader, setBranch } = setup();
		expect(store.append(reader, draft).entries[0]?.finding).toBe(draft.finding);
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
			assignmentId: "task-1",
		};
		expect(() => store.append(scout, draft)).toThrow("real directory");
	});
});
