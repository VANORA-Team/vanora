import { describe, expect, it } from "vitest";
import { MAIN_TASK_ENTRY, proposePlan, readMainTask } from "../src/core/main-task.ts";
import { PLANNER_PLAN_ENTRY, type PlannerPlanIdentity, PlannerPlanStore } from "../src/core/planner-plan.ts";
import { SessionManager } from "../src/core/session-manager.ts";

function setup() {
	const session = SessionManager.inMemory();
	let branchId = "request-branch";
	let id = 0;
	const store = new PlannerPlanStore({
		sessionManager: session,
		ownerId: session.getSessionId(),
		getBranchId: () => branchId,
		now: () => new Date("2026-01-02T03:04:05.000Z"),
		createId: () => `id-${++id}`,
	});
	const identity: PlannerPlanIdentity = {
		role: "planner",
		ownerId: session.getSessionId(),
		branchId,
		agentId: "agent-planner-1",
		taskId: "task-planner-1",
	};
	return {
		session,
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
		{ id: "inspect", description: "Inspect the parser", dependencies: [] },
		{ id: "implement", description: "Implement the fix", dependencies: ["inspect"] },
	],
	risks: ["Existing callers may rely on empty input"],
	evidence: ["Reproduced with the parser fixture"],
};

describe("planner plan persistence", () => {
	it("stores versioned plans with planner provenance and allows all roles to read", () => {
		const { session, store, identity } = setup();
		const first = store.write(identity, planInput);
		const second = store.write(identity, { ...planInput, goal: "Revised parser change" }, first.planId);

		expect(first).toMatchObject({
			planId: "id-2",
			version: 1,
			sourceTaskId: "task-planner-1",
			sourceAgentId: "agent-planner-1",
			createdAt: "2026-01-02T03:04:05.000Z",
			supersedes: [],
		});
		expect(second).toMatchObject({ planId: first.planId, version: 2, supersedes: [first.id] });
		expect(store.list({ ...identity, role: "worker" })).toEqual([first, second]);
		expect(store.inspect({ ...identity, role: "reviewer" }, first.id)).toEqual(first);
		expect(store.inspect({ ...identity, role: "scout" }, first.planId)).toEqual(second);
		expect(
			session.getBranch().filter((entry) => entry.type === "custom" && entry.customType === PLANNER_PLAN_ENTRY),
		).toHaveLength(2);
	});

	it("enforces planner-only writes and root-session ownership", () => {
		const { store, identity } = setup();
		expect(() => store.write({ ...identity, role: "worker" }, planInput)).toThrow("Only planners");
		expect(() => store.write({ ...identity, ownerId: "other-session" }, planInput)).toThrow("root session");
		expect(() => store.list({ ...identity, branchId: "stale-branch" })).toThrow("current root branch");
	});

	it("keeps versions branch-local and prevents references to plans on abandoned branches", () => {
		const { session, store, identity, setBranch } = setup();
		session.appendCustomEntry("test.root");
		const root = session.getLeafId();
		const first = store.write(identity, planInput);
		const branchPoint = session.getLeafId()!;
		session.branch(root!);
		setBranch("new-branch");
		const newBranchIdentity = { ...identity, branchId: "new-branch" };
		expect(store.list(newBranchIdentity)).toEqual([]);
		expect(() => store.write(newBranchIdentity, planInput, first.planId)).toThrow(
			"does not exist on the current branch",
		);
		const other = store.write(newBranchIdentity, planInput);
		expect(other.planId).not.toBe(first.planId);
		session.branch(branchPoint);
		setBranch("request-branch");
		expect(store.list(identity)).toEqual([first]);
	});

	it("rejects identities from an abandoned leaf and reads/writes on the active leaf", () => {
		const session = SessionManager.inMemory();
		const ownerId = session.getSessionId();
		const store = new PlannerPlanStore({
			sessionManager: session,
			ownerId,
			getBranchId: () => session.getLeafId() ?? ownerId,
		});
		const anchorId = session.appendCustomEntry("branch.anchor", {});
		const identity = (): PlannerPlanIdentity => ({
			role: "planner",
			ownerId,
			branchId: session.getLeafId() ?? ownerId,
			agentId: "agent-planner",
			taskId: "task-planner",
		});
		store.write(identity(), planInput);
		const oldIdentity = identity();
		session.branch(anchorId);
		expect(() => store.list(oldIdentity)).toThrow("current root branch");
		expect(store.list(identity())).toEqual([]);
		expect(store.write(identity(), planInput)).toMatchObject({ version: 1 });
		expect(store.list(identity())).toHaveLength(1);
	});

	it("validates dependency references before appending", () => {
		const { session, store, identity } = setup();
		expect(() =>
			store.write(identity, {
				...planInput,
				steps: [{ id: "one", description: "Do work", dependencies: ["missing"] }],
			}),
		).toThrow("Unknown dependency");
		expect(session.getBranch()).toHaveLength(0);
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
