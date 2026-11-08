import { type FauxResponseStep, fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AgentRole } from "../../src/core/agent-roles.ts";
import { createOrchestrator, type Orchestrator, type OrchestratorOptions } from "../../src/core/orchestrator.ts";
import {
	type Assignment,
	type AssignmentPacket,
	isReviewSatisfied,
	reviewGateState,
	type TaskScheduler,
} from "../../src/core/task-scheduler.ts";
import { completeAssignmentWithReview, createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];

afterEach(async () => {
	vi.restoreAllMocks();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

function testAssignmentPacket(role: AgentRole, task: string, reviewedAssignmentId?: string): AssignmentPacket {
	switch (role) {
		case "lead":
			return { role: "lead", objective: task };
		case "scout":
			return {
				role,
				question: task,
				targets: ["packages/coding-agent/src"],
				evidenceRequirements: ["report concrete paths and evidence"],
				findingsTopic: task.slice(0, 180),
				deliverable: "persistent_findings_with_concrete_evidence",
			};
		case "planner":
			return {
				role,
				goal: task,
				scope: [task],
				inputs: [`root request: ${task}`],
				requiredOutputs: ["planner_plan with closed steps and blockers"],
			};
		case "worker":
			return {
				role,
				goal: task,
				files: ["packages/coding-agent/src/example.ts"],
				symbols: [],
				instructions: task,
				scope: [task],
				constraints: ["Do not expand the assigned scope"],
				acceptance: [task],
				verification: [{ command: "npm run check", expected: "passes" }],
			};
		case "reviewer":
			return {
				role,
				reviewedAssignmentId: reviewedAssignmentId ?? "",
				target: task,
				scope: [task],
				acceptance: [task],
				evidenceRequirements: ["cite concrete code or validation evidence"],
				deliverable: "passed_issues_found_or_incomplete_with_evidence",
			};
	}
}

async function setup(options: { resolveWorktree?: OrchestratorOptions["resolveWorktree"] } = {}) {
	const root = await createHarness();
	harnesses.push(root);
	root.setResponses(Array.from({ length: 40 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
		resolveWorktree: options.resolveWorktree,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			const response: FauxResponseStep = fauxAssistantMessage("child result");
			// Each child may run several attempts (review, continue, re-review), so queue enough responses.
			child.setResponses(Array.from({ length: 10 }, () => response));
			children.push(child);
			return child.session;
		},
	});
	const delegate = orchestrator.scheduler.delegate.bind(orchestrator.scheduler);
	// Direct worker delegations declare why planning is unnecessary; reviewer delegations get a test packet.
	orchestrator.scheduler.delegate = (request, signal) =>
		delegate(
			{
				...request,
				assignmentPacket: request.assignmentPacket ?? testAssignmentPacket(request.role, request.task),
				...(request.role === "worker" && !request.plannerPath && !request.skipPlanningReason
					? { skipPlanningReason: "trivial review-gate assertion" }
					: {}),
			},
			signal,
		);
	orchestrators.push(orchestrator);
	return { root, children, orchestrator, scheduler: orchestrator.scheduler };
}

async function finish(scheduler: TaskScheduler, id: string, status: Assignment["status"] = "completed") {
	await vi.waitFor(() => expect(scheduler.inspect(id).status, JSON.stringify(scheduler.inspect(id))).toBe(status));
	return scheduler.inspect(id);
}

/** Run a reviewer whose packet names `targetId`, leaving its own verdict unrecorded. */
async function completeReviewer(scheduler: TaskScheduler, targetId: string): Promise<Assignment> {
	const reviewer = await scheduler.createAssignment({
		role: "reviewer",
		task: `review assignment ${targetId}`,
		assignmentPacket: testAssignmentPacket("reviewer", `review assignment ${targetId}`, targetId),
	});
	await scheduler.sendAssignment(reviewer.id);
	return finish(scheduler, reviewer.id);
}

/** A normal scheduler action that runs pump(), releasing queued dependents whose gate is now open. */
async function pumpOnce(scheduler: TaskScheduler): Promise<void> {
	const nudger = await scheduler.delegate({ role: "scout", task: `pump after review ${Date.now()}` });
	await finish(scheduler, nudger.id);
}

/** A completed worker becomes dependent-releasable only after a passing review of that attempt. */
describe("review gate", () => {
	it("keeps dependents queued while the completed upstream worker is unreviewed", async () => {
		const { scheduler } = await setup();
		const worker = await scheduler.delegate({ role: "worker", task: "implement the parser" });
		await finish(scheduler, worker.id);
		const dependent = await scheduler.delegate({
			role: "scout",
			task: "inspect the implemented parser",
			dependsOn: [worker.id],
		});
		expect(scheduler.inspect(dependent.id).status).toBe("queued");
		await pumpOnce(scheduler);
		// Still waiting: completion alone is not a release.
		expect(scheduler.inspect(dependent.id).status).toBe("queued");
		expect(scheduler.inspect(dependent.id).error).toBeUndefined();
		expect(reviewGateState(scheduler.inspect(worker.id))).toBe("pending");
	});

	it("releases the dependent after a passing review of the upstream attempt", async () => {
		const { scheduler } = await setup();
		const worker = await scheduler.delegate({ role: "worker", task: "implement the parser" });
		await finish(scheduler, worker.id);
		const dependent = await scheduler.delegate({
			role: "scout",
			task: "inspect the implemented parser",
			dependsOn: [worker.id],
		});
		await completeAssignmentWithReview(scheduler, worker.id);
		expect(reviewGateState(scheduler.inspect(worker.id))).toBe("passed");
		await pumpOnce(scheduler);
		await finish(scheduler, dependent.id);
	});

	it("stalls the dependent after issues_found and blocks main-task submission", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const worker = await scheduler.createAssignment({
			role: "worker",
			task: "implement the parser",
			skipPlanningReason: "trivial review-gate assertion",
			assignmentPacket: testAssignmentPacket("worker", "implement the parser"),
		});
		await scheduler.sendAssignment(worker.id);
		await finish(scheduler, worker.id);
		const dependent = await scheduler.createAssignment({
			role: "scout",
			task: "inspect the implemented parser",
			dependsOn: [worker.id],
			assignmentPacket: testAssignmentPacket("scout", "inspect the implemented parser"),
		});
		await scheduler.sendAssignment(dependent.id);
		expect(scheduler.inspect(dependent.id).status).toBe("queued");

		await completeAssignmentWithReview(scheduler, worker.id, "issues_found", [
			"The parser drops the last character of empty input.",
		]);
		// The review write itself does not pump; the next scheduler action releases the stalled dependent.
		await pumpOnce(scheduler);
		await finish(scheduler, dependent.id, "stalled");
		expect(scheduler.inspect(dependent.id).error).toBe(
			`Depends on assignment ${worker.id}, whose review outcome was issues_found`,
		);
		// The unsettled-execution gate fires while the stalled dependent is linked; cancelling it exposes the review gate.
		await scheduler.cancel(dependent.id);
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["verified"] })).toThrow(
			`Cannot submit the main task while assignment ${worker.id} (worker) review outcome was issues_found`,
		);
	});

	it("invalidates a passing review when continue() creates a new attempt", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const worker = await scheduler.delegate({ role: "worker", task: "implement the parser" });
		await finish(scheduler, worker.id);
		await completeAssignmentWithReview(scheduler, worker.id);
		expect(scheduler.inspect(worker.id).review?.reviewedAttempt).toBe(1);

		await scheduler.continue(worker.id, "handle the trailing character");
		await finish(scheduler, worker.id);
		expect(scheduler.inspect(worker.id).attempt).toBe(2);
		expect(scheduler.inspect(worker.id).review).toBeUndefined();
		expect(reviewGateState(scheduler.inspect(worker.id))).toBe("pending");
		// The prior passing review no longer releases work for the new attempt.
		const dependent = await scheduler.delegate({
			role: "scout",
			task: "inspect the reworked parser",
			dependsOn: [worker.id],
		});
		expect(scheduler.inspect(dependent.id).status).toBe("queued");
		await pumpOnce(scheduler);
		expect(scheduler.inspect(dependent.id).status).toBe("queued");
		// Cancel the queued dependent so the unsettled-execution gate cannot mask the review gate.
		await scheduler.cancel(dependent.id);
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["verified"] })).toThrow(
			`Cannot submit the main task while assignment ${worker.id} (worker) has not been reviewed`,
		);
	});

	it("blocks main-task submission for an unreviewed completed planner", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const planner = await scheduler.delegate({ role: "planner", task: "plan the parser change" });
		await finish(scheduler, planner.id);
		expect(() => scheduler.submitResult({ summary: "Done", evidence: ["verified"] })).toThrow(
			`Cannot submit the main task while assignment ${planner.id} (planner) has not been reviewed`,
		);
		await completeAssignmentWithReview(scheduler, planner.id);
		expect(scheduler.submitResult({ summary: "Done", evidence: ["verified"] }).status).toBe("awaiting_acceptance");
	});

	it("does not gate completed scout or reviewer assignments", async () => {
		const { scheduler } = await setup();
		scheduler.proposePlan("Fix parser", "Implement and verify");
		scheduler.approvePlan();
		const worker = await scheduler.delegate({ role: "worker", task: "implement the parser" });
		await finish(scheduler, worker.id);
		await completeAssignmentWithReview(scheduler, worker.id);
		const scout = await scheduler.delegate({ role: "scout", task: "inspect the parser" });
		await finish(scheduler, scout.id);
		const reviewer = await completeReviewer(scheduler, worker.id);
		expect(reviewGateState(scout)).toBe("not_required");
		expect(reviewGateState(scheduler.inspect(scout.id))).toBe("not_required");
		expect(reviewGateState(scheduler.inspect(reviewer.id))).toBe("not_required");
		expect(isReviewSatisfied(scheduler.inspect(reviewer.id))).toBe(true);
		expect(scheduler.submitResult({ summary: "Done", evidence: ["verified"] }).status).toBe("awaiting_acceptance");
	});

	it("rejects a reviewer packet without a reviewedAssignmentId", async () => {
		const { scheduler } = await setup();
		const packet = {
			...testAssignmentPacket("reviewer", "review without a target"),
			reviewedAssignmentId: "  ",
		};
		await expect(
			scheduler.createAssignment({
				role: "reviewer",
				task: "review without a target",
				assignmentPacket: packet,
			}),
		).rejects.toThrow(
			"Reviewer packet requires reviewedAssignmentId, target, review scope, acceptance items, and evidence requirements",
		);
	});

	it("rejects a reviewer targeting a scout assignment", async () => {
		const { scheduler } = await setup();
		const scout = await scheduler.delegate({ role: "scout", task: "inspect the parser" });
		await finish(scheduler, scout.id);
		await expect(
			scheduler.createAssignment({
				role: "reviewer",
				task: "review the scout",
				assignmentPacket: testAssignmentPacket("reviewer", "review the scout", scout.id),
			}),
		).rejects.toThrow("Only worker and planner assignments are reviewable; scout assignments are not");
	});

	it("rejects a reviewer that does not use the reviewed assignment's worktree", async () => {
		const { scheduler } = await setup({
			resolveWorktree: async (id) => (id === "tree-a" || id === "tree-b" ? { id, cwd: `/tmp/${id}` } : undefined),
		});
		const worker = await scheduler.createAssignment({
			role: "worker",
			task: "implement the parser in a worktree",
			worktreeId: "tree-a",
			skipPlanningReason: "trivial review-gate assertion",
			assignmentPacket: testAssignmentPacket("worker", "implement the parser in a worktree"),
		});
		await scheduler.sendAssignment(worker.id);
		await finish(scheduler, worker.id);
		await expect(
			scheduler.createAssignment({
				role: "reviewer",
				task: "review the worktree patch",
				worktreeId: "tree-b",
				assignmentPacket: testAssignmentPacket("reviewer", "review the worktree patch", worker.id),
			}),
		).rejects.toThrow("Reviewer assignment must use the reviewed assignment's worktree tree-a");
	});

	it("rejects a review of a target that has not completed", async () => {
		const { scheduler } = await setup();
		const worker = await scheduler.createAssignment({
			role: "worker",
			task: "implement the parser",
			skipPlanningReason: "trivial review-gate assertion",
			assignmentPacket: testAssignmentPacket("worker", "implement the parser"),
		});
		expect(scheduler.inspect(worker.id).status).toBe("created");
		const reviewer = await completeReviewer(scheduler, worker.id);
		expect(() =>
			scheduler.recordReviewOutcome(reviewer.id, "passed", ["parser scope"], ["reviewed the created assignment"]),
		).toThrow(`Review requires the reviewed assignment to be completed; ${worker.id} is created`);
	});

	it("rejects a re-review recorded against an outdated attempt snapshot", async () => {
		const { scheduler } = await setup();
		const worker = await scheduler.delegate({ role: "worker", task: "implement the parser" });
		await finish(scheduler, worker.id);
		// The reviewer snapshots the worker's attempt at creation time.
		const reviewer = await completeReviewer(scheduler, worker.id);
		expect(scheduler.inspect(reviewer.id).reviewTargetAttempt).toBe(1);
		await scheduler.continue(worker.id, "handle the trailing character");
		await finish(scheduler, worker.id);
		expect(scheduler.inspect(worker.id).attempt).toBe(2);
		expect(() =>
			scheduler.recordReviewOutcome(reviewer.id, "passed", ["parser scope"], ["reviewed attempt one"]),
		).toThrow(
			`Review applies to attempt 1, but assignment ${worker.id} is at attempt 2; create a new reviewer assignment`,
		);
		expect(scheduler.inspect(worker.id).review).toBeUndefined();
	});
});
