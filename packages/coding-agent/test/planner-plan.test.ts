import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { MAIN_TASK_ENTRY, proposePlan, readMainTask } from "../src/core/main-task.ts";
import { type PlannerPlanIdentity, PlannerPlanStore } from "../src/core/planner-plan.ts";
import { SessionManager } from "../src/core/session-manager.ts";
import { createPlannerPlanTool } from "../src/core/tools/planner-plan.ts";

const tempDirs: string[] = [];
afterEach(() => {
	for (const path of tempDirs.splice(0)) rmSync(path, { recursive: true, force: true });
});

function setup() {
	const projectCwd = mkdtempSync(join(tmpdir(), "planner-plan-"));
	tempDirs.push(projectCwd);
	const session = SessionManager.inMemory();
	let branchId = "request-branch";
	let tick = 0;
	const store = new PlannerPlanStore({
		sessionManager: session,
		projectCwd,
		ownerId: session.getSessionId(),
		getBranchId: () => branchId,
		now: () => new Date(Date.UTC(2026, 0, 2, 3, 4, 5 + tick++)),
	});
	const identity: PlannerPlanIdentity = {
		role: "planner",
		ownerId: session.getSessionId(),
		branchId,
		agentId: "agent-planner-1",
		assignmentId: "task-planner-1",
	};
	return {
		session,
		projectCwd,
		store,
		identity,
		setBranch: (next: string) => {
			branchId = next;
		},
	};
}

const planInput = {
	goal: "Implement the parser change",
	steps: [
		{
			id: "inspect",
			readiness: "ready" as const,
			rootDecisionIds: [],
			goal: "Add a parser regression test for empty input",
			files: ["test/parser.test.ts"],
			symbols: ["parseInput"],
			instructions: "Add a test that asserts empty input returns the documented empty result.",
			scope: ["Add only the empty-input regression case to the parser test file."],
			constraints: ["Do not change parser runtime behavior in this step."],
			dependencies: [],
			acceptance: ["The regression test fails before the parser fix and passes after it."],
			verification: [{ command: "npm run check", expected: "Type checks and lint pass." }],
		},
		{
			id: "implement",
			readiness: "ready" as const,
			rootDecisionIds: [],
			goal: "Make empty parser input return the documented empty result",
			files: ["src/parser.ts"],
			symbols: ["parseInput"],
			instructions:
				"Update parseInput to return an empty result before entering the token loop when input is empty.",
			scope: ["Change only parseInput's empty-input branch."],
			constraints: ["Keep the public function signature and non-empty parsing behavior unchanged."],
			dependencies: ["inspect"],
			acceptance: ["The parser regression test passes."],
			verification: [
				{
					command: "node ../../node_modules/vitest/dist/cli.js --run test/parser.test.ts",
					expected: "The parser test file passes.",
				},
			],
		},
	],
	rootDecisions: [],
	risks: ["Existing callers may rely on empty input"],
	evidence: ["Reproduced with the parser fixture"],
};

describe("planner Markdown snapshots", () => {
	it("writes a readable project file and reads it without session plan entries", () => {
		const { session, projectCwd, store, identity } = setup();
		const plan = store.write(identity, planInput);
		const markdown = readFileSync(join(projectCwd, plan.path), "utf8");
		expect(plan).toMatchObject({
			title: planInput.goal,
			path: ".vanora/plans/implement-the-parser-change.md",
			updatedAt: "2026-01-02T03:04:05.000Z",
			status: "ready",
			goal: planInput.goal,
			evidence: planInput.evidence,
		});
		expect(markdown).toContain("# Plan: Implement the parser change");
		expect(markdown).toContain("### implement");
		expect(markdown).toContain("- Allowed files: src/parser.ts");
		expect(markdown).toContain("Reproduced with the parser fixture");
		expect(session.getBranch()).toHaveLength(0);
		expect(store.list({ ...identity, role: "worker" })).toEqual([
			{ title: plan.title, path: plan.path, updatedAt: plan.updatedAt, status: "ready" },
		]);
		expect(store.inspect({ ...identity, role: "reviewer" }, plan.path)).toEqual(plan);

		const newSession = SessionManager.inMemory();
		const restoredStore = new PlannerPlanStore({
			sessionManager: newSession,
			projectCwd,
			ownerId: newSession.getSessionId(),
			getBranchId: () => "new-root-branch",
		});
		expect(
			restoredStore.inspect(
				{
					role: "worker",
					ownerId: newSession.getSessionId(),
					branchId: "new-root-branch",
					agentId: "agent-new",
					assignmentId: "task-new",
				},
				plan.path,
			),
		).toMatchObject({ title: plan.title, markdown });
	});

	it("persists provenance under the literal sourceTaskId key, not assignmentId", () => {
		// The plan metadata block is on-disk data. Persisted plans are read back by key, so a key
		// rename silently drops provenance instead of failing a read.
		const { projectCwd, store, identity } = setup();
		const plan = store.write(identity, planInput);
		const markdown = readFileSync(join(projectCwd, plan.path), "utf8");
		const start = markdown.indexOf("<!-- vanora-planner:metadata\n") + "<!-- vanora-planner:metadata\n".length;
		const end = markdown.indexOf("\n-->", start);
		const metadata = JSON.parse(markdown.slice(start, end)) as Record<string, unknown>;
		// The value under the frozen key is the assignment id from the identity.
		expect(metadata.sourceTaskId).toBe(identity.assignmentId);
		expect(metadata).not.toHaveProperty("assignmentId");
		expect(metadata).not.toHaveProperty("taskId");
		expect(markdown).toContain(`- Source task: ${identity.assignmentId}`);
	});

	it("overwrites a same-title snapshot and allocates a suffix for a different colliding title", () => {
		const { projectCwd, store, identity } = setup();
		const first = store.write(identity, planInput);
		const revised = store.write(identity, { ...planInput, evidence: ["Updated evidence"] });
		expect(revised.path).toBe(first.path);
		expect(revised.updatedAt).not.toBe(first.updatedAt);
		expect(readFileSync(join(projectCwd, first.path), "utf8")).toContain("Updated evidence");
		expect(store.list(identity)).toHaveLength(1);

		const collision = store.write(identity, {
			...planInput,
			goal: "Implement-the-parser change",
		});
		expect(collision.path).toBe(".vanora/plans/implement-the-parser-change-2.md");
		expect(store.list(identity)).toHaveLength(2);
	});

	it("returns concise write/list results and reads the full plan only on inspect", async () => {
		const { store, identity } = setup();
		const tool = createPlannerPlanTool(store, identity);
		const signal = new AbortController().signal;
		const written = await tool.execute(
			"write-call",
			{ action: "write", ...planInput },
			signal,
			undefined,
			undefined as never,
		);
		const writtenText = written.content[0]?.type === "text" ? written.content[0].text : "";
		expect(writtenText).toContain(".vanora/plans/implement-the-parser-change.md");
		expect(writtenText).not.toContain("Add a parser regression test");
		expect(writtenText).toContain('"status":"ready"');

		const listed = await tool.execute("list-call", { action: "list" }, signal, undefined, undefined as never);
		const listedText = listed.content[0]?.type === "text" ? listed.content[0].text : "";
		expect(listedText).toContain("Implement the parser change");
		expect(listedText).not.toContain("Add a parser regression test");
		expect(listedText).toContain('"status":"ready"');

		const inspected = await tool.execute(
			"inspect-call",
			{ action: "inspect", path: ".vanora/plans/implement-the-parser-change.md" },
			signal,
			undefined,
			undefined as never,
		);
		expect(inspected.content[0]?.type === "text" ? inspected.content[0].text : "").toContain(
			"Add a parser regression test",
		);
	});

	it("uses readable Unicode slugs and safe suffixes", () => {
		const { store, identity } = setup();
		const first = store.write(identity, { ...planInput, goal: "修复解析器" });
		const second = store.write(identity, { ...planInput, goal: "修复解析器!" });
		expect(first.path).toBe(".vanora/plans/修复解析器.md");
		expect(second.path).toBe(".vanora/plans/修复解析器-2.md");
	});

	it("enforces planner-only writes and root-session ownership", () => {
		const { store, identity, setBranch } = setup();
		expect(() => store.write({ ...identity, role: "worker" }, planInput)).toThrow("Only planners");
		expect(() => store.write({ ...identity, ownerId: "other-session" }, planInput)).toThrow("root session");
		expect(() => store.list({ ...identity, branchId: "stale-branch" })).toThrow("current root branch");
		setBranch("new-branch");
		expect(() => store.list(identity)).toThrow("current root branch");
	});

	it("validates dependency references before writing", () => {
		const { session, store, identity } = setup();
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ ...planInput.steps[0]!, id: "one", dependencies: ["missing"] }],
			}),
		).toThrow("Unknown dependency");
		expect(session.getBranch()).toHaveLength(0);
	});

	it("persists per-step blockers and keeps unrelated ready steps executable", () => {
		const { store, identity } = setup();
		const blockedStep = {
			...planInput.steps[1]!,
			id: "storage",
			readiness: "needs_root_decision" as const,
			rootDecisionIds: ["storage-path"],
			goal: "Update the storage migration behavior",
			files: [],
			symbols: [],
			instructions: "Do not execute this step until the root resolves storage-path.",
			scope: [],
			constraints: ["Do not dispatch before the root decision is resolved."],
			dependencies: [],
			acceptance: [],
			verification: [],
		};
		const dependentStep = {
			...planInput.steps[0]!,
			id: "storage-test",
			goal: "Add the migration regression test",
			dependencies: ["storage"],
		};
		const plan = store.write(identity, {
			...planInput,
			steps: [planInput.steps[0]!, blockedStep, dependentStep],
			rootDecisions: [
				{
					id: "storage-path",
					kind: "missing_evidence",
					issue: "The evidence does not identify the migration file.",
					whyBlocked: "The planner has no repository inspection tools and the findings omit the path.",
					rootAction: "gather_evidence",
					requiredInput: "A scout finding naming the exact migration file and current behavior.",
					evidence: [],
				},
			],
		});
		expect(plan.status).toBe("needs_root_decision");
		expect(plan.steps.map(({ id, readiness, rootDecisionIds }) => ({ id, readiness, rootDecisionIds }))).toEqual([
			{ id: "inspect", readiness: "ready", rootDecisionIds: [] },
			{ id: "storage", readiness: "needs_root_decision", rootDecisionIds: ["storage-path"] },
			{ id: "storage-test", readiness: "needs_root_decision", rootDecisionIds: ["storage-path"] },
		]);
		expect(plan.markdown).toContain('"status": "needs_root_decision"');
		expect(plan.markdown).toContain("## Root decisions / blockers");
		expect(plan.markdown).toContain("The evidence does not identify the migration file.");
		expect(store.inspect(identity, plan.path)).toMatchObject({ status: "needs_root_decision", steps: plan.steps });
		expect(store.list(identity)).toEqual([
			{ title: plan.title, path: plan.path, updatedAt: plan.updatedAt, status: "needs_root_decision" },
		]);
	});

	it("rejects incomplete ready packets and worker-delegated choices", () => {
		const { store, identity } = setup();
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ ...planInput.steps[0]!, acceptance: [] }],
			}),
		).toThrow("define acceptance and verification");
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ ...planInput.steps[0]!, instructions: "Select the appropriate implementation for empty input." }],
			}),
		).toThrow("leaves an implementation decision to its worker");
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ ...planInput.steps[0]!, instructions: "视情况自行决定如何处理空输入。" }],
			}),
		).toThrow("leaves an implementation decision to its worker");
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ ...planInput.steps[0]!, files: ["../src/parser.ts"] }],
			}),
		).toThrow("unsafe or non-exact repository path");
	});

	it("marks legacy plan files as blocked instead of exposing them as executable", () => {
		const { projectCwd, store, identity } = setup();
		mkdirSync(join(projectCwd, ".vanora/plans"), { recursive: true });
		writeFileSync(
			join(projectCwd, ".vanora/plans/legacy.md"),
			'<!-- vanora-planner:metadata\n{"title":"Legacy plan","goal":"Legacy plan","updatedAt":"2026-01-01T00:00:00.000Z","steps":[{"id":"one","description":"Do work","dependencies":[]}],"evidence":[]}\n-->\n# Plan: Legacy plan\n',
		);
		const plan = store.inspect(identity, ".vanora/plans/legacy.md");
		expect(plan?.status).toBe("needs_root_decision");
		expect(plan?.steps).toEqual([]);
		expect(plan?.markdown).toContain("not an executable packet");
	});

	it("rejects path traversal and does not overwrite a directory", () => {
		const { projectCwd, store, identity } = setup();
		const plan = store.write(identity, planInput);
		expect(() => store.inspect(identity, "../../outside.md")).toThrow("under .vanora/plans");
		mkdirSync(join(projectCwd, ".vanora/plans/other-plan.md"));
		expect(() => store.write(identity, { ...planInput, goal: "other plan" })).toThrow("regular file");
		expect(store.inspect(identity, plan.path)?.path).toBe(plan.path);
	});

	it("rejects symlinked metadata directories", () => {
		const { projectCwd, session, store, identity } = setup();
		const outside = mkdtempSync(join(tmpdir(), "planner-outside-"));
		tempDirs.push(outside);
		symlinkSync(outside, join(projectCwd, ".vanora"));
		expect(() => store.write(identity, planInput)).toThrow("real directory");
		expect(session.getBranch()).toHaveLength(0);
	});

	it("rejects symlinked plans directories", () => {
		const { projectCwd, store, identity } = setup();
		const outside = mkdtempSync(join(tmpdir(), "planner-outside-"));
		tempDirs.push(outside);
		mkdirSync(join(projectCwd, ".vanora"));
		symlinkSync(outside, join(projectCwd, ".vanora", "plans"));
		expect(() => store.write(identity, planInput)).toThrow("real directory");
	});

	it("does not approve or change the main-task state when a plan is saved", () => {
		const { session, store, identity } = setup();
		const mainTask = proposePlan(undefined, "Existing goal", "Await user approval", { id: "main-1", now: 10 });
		session.appendCustomEntry(MAIN_TASK_ENTRY, mainTask);
		const before = readMainTask(session.getBranch());
		store.write(identity, planInput);
		expect(readMainTask(session.getBranch())).toEqual(before);
		expect(readMainTask(session.getBranch())?.status).toBe("pending_approval");
	});
});
