/** A task's plan: numbered steps with their own files, acceptance and dependencies. */
export type StepState = "pending" | "running" | "done" | "blocked";

export interface PlanStep {
	id: string;
	goal: string;
	files: string[];
	acceptance: string[];
	dependencies: string[];
	state: StepState;
}

export interface Plan {
	/** Markdown file the planner saved. */
	path: string;
	steps: PlanStep[];
}

/** A step may start when it is pending and every dependency is done. */
export function stepReady(plan: Plan, stepId: string): { ready: boolean; reason?: string } {
	const step = plan.steps.find((item) => item.id === stepId);
	if (!step) return { ready: false, reason: `Unknown step: ${stepId}` };
	if (step.state === "blocked") return { ready: false, reason: `Step ${stepId} needs a root decision` };
	if (step.state !== "pending") return { ready: false, reason: `Step ${stepId} is ${step.state}` };
	const incomplete = step.dependencies.filter(
		(dependency) => plan.steps.find((item) => item.id === dependency)?.state !== "done",
	);
	if (incomplete.length) return { ready: false, reason: `Step ${stepId} waits on ${incomplete.join(", ")}` };
	return { ready: true };
}

/** Every step that may start now, in plan order. */
export function readySteps(plan: Plan): PlanStep[] {
	return plan.steps.filter((step) => stepReady(plan, step.id).ready);
}

/** The files a plan claims across all its steps, for the task's write lease. */
export function planLease(plan: Plan): string[] {
	return [...new Set(plan.steps.flatMap((step) => step.files))];
}
