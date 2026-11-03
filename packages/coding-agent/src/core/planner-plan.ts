import { randomUUID } from "node:crypto";
import { type Static, Type } from "typebox";
import { Value } from "typebox/value";
import type { CustomEntry, SessionManager } from "./session-manager.ts";

export const PLANNER_PLAN_ENTRY = "vanora.planner-plan";

const PlanStepSchema = Type.Object(
	{
		id: Type.String({ minLength: 1, maxLength: 100 }),
		description: Type.String({ minLength: 1, maxLength: 4000 }),
		dependencies: Type.Array(Type.String({ minLength: 1, maxLength: 100 }), { maxItems: 100 }),
	},
	{ additionalProperties: false },
);

const PlannerPlanSchema = Type.Object(
	{
		id: Type.String({ minLength: 1 }),
		planId: Type.String({ minLength: 1 }),
		version: Type.Integer({ minimum: 1 }),
		sourceTaskId: Type.String({ minLength: 1 }),
		sourceAgentId: Type.String({ minLength: 1 }),
		sourceOwnerId: Type.Optional(Type.String({ minLength: 1 })),
		sourceBranchId: Type.Optional(Type.String({ minLength: 1 })),
		goal: Type.String({ minLength: 1, maxLength: 4000 }),
		steps: Type.Array(PlanStepSchema, { minItems: 1, maxItems: 200 }),
		risks: Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 }),
		evidence: Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 }),
		createdAt: Type.String({ format: "date-time" }),
		supersedes: Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 }),
	},
	{ additionalProperties: false },
);
export type PlannerPlan = Static<typeof PlannerPlanSchema>;

export type PlannerRole = "planner" | "scout" | "worker" | "reviewer" | "orchestrator";

export function plannerPlanActions(role: PlannerRole): readonly string[] {
	return role === "planner" ? ["write", "list", "inspect"] : ["list", "inspect"];
}

export interface PlannerPlanIdentity {
	role: PlannerRole;
	ownerId: string;
	/** Active leaf token, not a stable branch ID. */
	branchId: string;
	agentId: string;
	taskId: string;
}

export interface PlannerPlanStoreOptions {
	sessionManager: SessionManager;
	ownerId: string;
	/** Returns the active leaf token (or session ID before the first entry). */
	getBranchId: () => string;
	now?: () => Date;
	createId?: () => string;
}

export interface NewPlannerPlan {
	goal: string;
	steps: PlannerPlan["steps"];
	risks: string[];
	evidence: string[];
}

/** Append-only plan versions stored on the active root-session branch. */
export class PlannerPlanStore {
	private readonly sessionManager: SessionManager;
	private readonly ownerId: string;
	private readonly getBranchId: () => string;
	private readonly now: () => Date;
	private readonly createId: () => string;

	constructor(options: PlannerPlanStoreOptions) {
		this.sessionManager = options.sessionManager;
		this.ownerId = options.ownerId;
		this.getBranchId = options.getBranchId;
		this.now = options.now ?? (() => new Date());
		this.createId = options.createId ?? randomUUID;
	}

	write(identity: PlannerPlanIdentity, input: NewPlannerPlan, planId?: string): PlannerPlan {
		this.assertIdentity(identity);
		if (!plannerPlanActions(identity.role).includes("write")) throw new Error("Only planners may write plans");
		const normalized = {
			goal: input.goal.trim(),
			steps: structuredClone(input.steps),
			risks: input.risks.map((risk) => risk.trim()),
			evidence: input.evidence.map((item) => item.trim()),
		};
		this.validatePlanContent(normalized);

		const existing = planId ? this.list(identity).filter((plan) => plan.planId === planId) : [];
		if (planId && existing.length === 0) throw new Error(`Plan ${planId} does not exist on the current branch`);
		const previous = existing.at(-1);
		const plan: PlannerPlan = {
			id: this.createId(),
			planId: previous?.planId ?? this.createId(),
			version: previous ? previous.version + 1 : 1,
			sourceTaskId: identity.taskId,
			sourceAgentId: identity.agentId,
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			...normalized,
			createdAt: this.now().toISOString(),
			supersedes: previous ? [previous.id] : [],
		};
		if (!Value.Check(PlannerPlanSchema, plan)) throw new Error("Invalid planner plan");
		this.sessionManager.appendCustomEntry(PLANNER_PLAN_ENTRY, plan);
		return structuredClone(plan);
	}

	list(identity: PlannerPlanIdentity): PlannerPlan[] {
		this.assertIdentity(identity);
		return this.readCurrentBranch();
	}

	inspect(identity: PlannerPlanIdentity, id: string): PlannerPlan | undefined {
		this.assertIdentity(identity);
		const plans = this.readCurrentBranch();
		const exactVersion = plans.find((plan) => plan.id === id);
		return exactVersion ?? plans.findLast((plan) => plan.planId === id);
	}

	private assertIdentity(identity: PlannerPlanIdentity): void {
		if (identity.ownerId !== this.ownerId || identity.ownerId !== this.sessionManager.getSessionId()) {
			throw new Error("Plan owner does not match the root session");
		}
		if (!identity.branchId || identity.branchId !== this.getBranchId()) {
			throw new Error("Plan branch does not match the current root branch");
		}
		if (!identity.agentId || !identity.taskId) throw new Error("Agent and task identities are required");
	}

	private validatePlanContent(input: NewPlannerPlan): void {
		if (!input.goal || input.goal.length > 4000) throw new Error("A non-empty plan goal is required");
		if (!Array.isArray(input.steps) || input.steps.length === 0 || input.steps.length > 200) {
			throw new Error("A plan must contain between 1 and 200 steps");
		}
		const stepIds = new Set<string>();
		for (const step of input.steps) {
			if (stepIds.has(step.id)) throw new Error(`Duplicate plan step id: ${step.id}`);
			stepIds.add(step.id);
		}
		for (const step of input.steps) {
			for (const dependency of step.dependencies) {
				if (!stepIds.has(dependency)) throw new Error(`Unknown dependency ${dependency} in step ${step.id}`);
				if (dependency === step.id) throw new Error(`Step ${step.id} cannot depend on itself`);
			}
		}
	}

	private readCurrentBranch(): PlannerPlan[] {
		const plans: PlannerPlan[] = [];
		for (const entry of this.sessionManager.getBranch()) {
			if (entry.type !== "custom" || entry.customType !== PLANNER_PLAN_ENTRY) continue;
			const plan = parsePlan(entry as CustomEntry<unknown>);
			if (plan) plans.push(plan);
		}
		return plans;
	}
}

function parsePlan(entry: CustomEntry<unknown>): PlannerPlan | undefined {
	if (!Value.Check(PlannerPlanSchema, entry.data)) return undefined;
	return structuredClone(entry.data);
}
