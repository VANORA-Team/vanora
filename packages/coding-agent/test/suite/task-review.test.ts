import { type FauxResponseStep, fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createOrchestrator, type Orchestrator } from "../../src/core/orchestrator.ts";
import type { Assignment, TaskScheduler } from "../../src/core/task-scheduler.ts";
import { createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];

afterEach(async () => {
	vi.restoreAllMocks();
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup() {
	const root = await createHarness();
	harnesses.push(root);
	root.setResponses(Array.from({ length: 40 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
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
	orchestrators.push(orchestrator);
	return { orchestrator, scheduler: orchestrator.scheduler };
}

async function finish(scheduler: TaskScheduler, id: string, status: Assignment["status"] = "completed") {
	await vi.waitFor(() => expect(scheduler.inspect(id).status, JSON.stringify(scheduler.inspect(id))).toBe(status));
	return scheduler.inspect(id);
}

/** Run a completed reviewer whose outcome nobody recorded yet. */
async function runReviewer(scheduler: TaskScheduler): Promise<Assignment> {
	const reviewer = await scheduler.createAssignment({
		role: "reviewer",
		task: "review the parser",
		assignmentPacket: {
			role: "reviewer",
			target: "review the parser",
			scope: ["the parser"],
			acceptance: ["the parser matches its expectation"],
			deliverable: "passed_issues_found_or_incomplete_with_evidence",
		},
	});
	await scheduler.sendAssignment(reviewer.id);
	return finish(scheduler, reviewer.id);
}

/** The review of record: one completed reviewer's outcome recorded through the scheduler. */
describe("task review", () => {
	it("records a completed reviewer's outcome with plain claims as evidence", async () => {
		const { scheduler } = await setup();
		const reviewer = await runReviewer(scheduler);
		const outcome = scheduler.recordReviewOutcome(
			reviewer.id,
			"passed",
			["the parser"],
			["The parser code handles every expectation item; nothing breaks on the recorded inputs."],
		);
		expect(outcome.reviewOutcome).toBe("passed");
		expect(outcome.reviewScope).toEqual(["the parser"]);
		expect(outcome.reviewEvidence).toEqual([
			"The parser code handles every expectation item; nothing breaks on the recorded inputs.",
		]);
	});

	it("requires completion but does not restrict review outcomes to reviewer roles", async () => {
		const { scheduler } = await setup();
		const scout = await scheduler.createAssignment({
			role: "scout",
			task: "inspect the parser",
			assignmentPacket: {
				role: "scout",
				question: "inspect the parser",
				targets: ["packages/coding-agent/src"],
				evidenceRequirements: ["report concrete paths and evidence"],
				findingsTopic: "inspect the parser",
				deliverable: "persistent_findings_with_concrete_evidence",
			},
		});
		expect(() => scheduler.recordReviewOutcome(scout.id, "passed", ["the parser"], ["a claim"])).toThrow(
			"Review outcomes require a completed task",
		);
		await scheduler.sendAssignment(scout.id);
		await finish(scheduler, scout.id);
		const outcome = scheduler.recordReviewOutcome(scout.id, "passed", ["the parser"], ["a claim"]);
		expect(outcome.reviewOutcome).toBe("passed");
	});

	it("accepts review outcomes without evidence or scope", async () => {
		const { scheduler } = await setup();
		const reviewer = await runReviewer(scheduler);
		const outcome = scheduler.recordReviewOutcome(reviewer.id, "passed", [], []);
		expect(outcome).toMatchObject({
			reviewOutcome: "passed",
			reviewScope: [],
			reviewEvidence: [],
		});
		const incomplete = scheduler.recordReviewOutcome(reviewer.id, "incomplete", [], [], ["edge cases"]);
		expect(incomplete.reviewOutcome).toBe("incomplete");
		expect(incomplete.reviewNotRun).toEqual(["edge cases"]);
	});

	it("rejects review outcome writes from unfinished tasks", async () => {
		const { scheduler } = await setup();
		const scout = await scheduler.createAssignment({
			role: "scout",
			task: "inspect the parser",
		});
		expect(() => scheduler.recordReviewOutcome(scout.id, "passed", ["the parser"], ["a claim"])).toThrow(
			"Review outcomes require a completed task",
		);
	});
});
