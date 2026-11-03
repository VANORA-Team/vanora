import { describe, expect, it } from "vitest";
import { type ScoutFindingsIdentity, ScoutFindingsStore } from "../src/core/scout-findings.ts";
import { SessionManager } from "../src/core/session-manager.ts";

function setup() {
	const sessionManager = SessionManager.inMemory();
	const ownerId = sessionManager.getSessionId();
	let branchId = "branch-a";
	const store = new ScoutFindingsStore({ sessionManager, ownerId, getBranchId: () => branchId });
	const scout: ScoutFindingsIdentity = { role: "scout", ownerId, branchId, agentId: "agent-scout", taskId: "task-1" };
	const reader: ScoutFindingsIdentity = { ...scout, role: "worker", agentId: "agent-worker" };
	return {
		sessionManager,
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
	it("appends findings and supports list, search, and inspect for every role", () => {
		const { store, scout, reader } = setup();
		const created = store.append(scout, draft);
		expect(store.list(reader)).toEqual([created]);
		expect(store.search(reader, "active leaf")).toEqual([created]);
		expect(store.inspect(reader, created.id)).toEqual(created);
		expect(store.inspect(reader, "missing")).toBeUndefined();
	});

	it("deduplicates deterministic archive chunks while preserving their provenance", () => {
		const { store, scout } = setup();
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
		const restored = store.append(scout, archive);
		expect(restored).toEqual(first);
		expect(store.list(scout)).toEqual([first]);
		expect(first).toMatchObject({
			sourceOwnerId: scout.ownerId,
			sourceBranchId: scout.branchId,
			sourceAttempt: 2,
			reportId: "task-1:2",
			chunkIndex: 0,
			chunkCount: 3,
		});
	});

	it("preserves conflicting and superseding records without overwriting", () => {
		const { store, scout } = setup();
		const original = store.append(scout, draft);
		const revised = store.append(scout, {
			...draft,
			finding: "A later observation differs.",
			supersedes: [original.id],
			conflicts: [original.id],
		});
		expect(store.list(scout)).toEqual([original, revised]);
	});

	it("restricts writes to scouts and verifies owner and branch", () => {
		const { store, scout, reader, setBranch } = setup();
		expect(() => store.append(reader, draft)).toThrow("Only scouts");
		expect(() => store.list({ ...reader, ownerId: "other-root" })).toThrow("owner");
		expect(() => store.append({ ...scout, branchId: "wrong-branch" }, draft)).toThrow("branch");
		setBranch("branch-b");
		expect(() => store.list(scout)).toThrow("branch");
	});

	it("reads only findings on the current SessionManager branch", () => {
		const { sessionManager, store, scout, setBranch } = setup();
		const anchor = sessionManager.appendCustomEntry("anchor", {});
		const first = store.append(scout, draft);
		sessionManager.createBranchedSession(anchor);
		setBranch("branch-b");
		expect(store.list({ ...scout, branchId: "branch-b" })).toEqual([]);
		expect(store.inspect({ ...scout, branchId: "branch-b" }, first.id)).toBeUndefined();
	});

	it("binds identity to the active leaf and accepts fresh current-branch identities", () => {
		const sessionManager = SessionManager.inMemory();
		const ownerId = sessionManager.getSessionId();
		const store = new ScoutFindingsStore({
			sessionManager,
			ownerId,
			getBranchId: () => sessionManager.getLeafId() ?? ownerId,
		});
		const anchorId = sessionManager.appendCustomEntry("branch.anchor", {});
		const identity = (): ScoutFindingsIdentity => ({
			role: "scout",
			ownerId,
			branchId: sessionManager.getLeafId() ?? ownerId,
			agentId: "agent-current",
			taskId: "task-current",
		});
		const first = store.append(identity(), draft);
		const stale = identity();
		sessionManager.branch(anchorId);
		expect(() => store.list(stale)).toThrow("branch");
		const current = identity();
		expect(store.list(current)).toEqual([]);
		const second = store.append(current, draft);
		expect(store.list(identity())).toEqual([second]);
		expect(store.inspect(identity(), first.id)).toBeUndefined();
	});

	it("returns an empty list when no findings exist", () => {
		const { store, reader } = setup();
		expect(store.list(reader)).toEqual([]);
		expect(store.search(reader, "nothing")).toEqual([]);
	});
});
