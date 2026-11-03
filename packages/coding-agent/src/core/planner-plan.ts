import { randomUUID } from "node:crypto";
import { closeSync, lstatSync, mkdirSync, openSync, writeFileSync } from "node:fs";
import { dirname, resolve, sep } from "node:path";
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
		projectFile: Type.Optional(Type.String({ minLength: 1 })),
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
	/** Trusted project root, normally sessionManager.getCwd(). */
	projectCwd?: string;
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
	private readonly projectCwd: string;
	private readonly ownerId: string;
	private readonly getBranchId: () => string;
	private readonly now: () => Date;
	private readonly createId: () => string;

	constructor(options: PlannerPlanStoreOptions) {
		this.sessionManager = options.sessionManager;
		this.projectCwd = resolve(options.projectCwd ?? options.sessionManager.getCwd());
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
		const generatedPlanId = previous?.planId ?? this.createId();
		if (!/^[A-Za-z0-9_-]+$/.test(generatedPlanId))
			throw new Error("Generated plan ID is not a safe filename component");
		const version = previous ? previous.version + 1 : 1;
		const plan: PlannerPlan = {
			id: this.createId(),
			planId: generatedPlanId,
			version,
			sourceTaskId: identity.taskId,
			sourceAgentId: identity.agentId,
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			...normalized,
			createdAt: this.now().toISOString(),
			supersedes: previous ? [previous.id] : [],
			projectFile: `.vanora/plans/${planGoalSlug(normalized.goal)}.md`,
		};
		if (!Value.Check(PlannerPlanSchema, plan)) throw new Error("Invalid planner plan");
		const filePath = this.createPlanFile(plan);
		try {
			this.sessionManager.appendCustomEntry(PLANNER_PLAN_ENTRY, plan);
		} catch (error) {
			throw new Error(
				`Plan file ${plan.projectFile} was created, but session entry persistence failed; orphan file remains at ${filePath}`,
				{ cause: error },
			);
		}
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

	private createPlanFile(plan: PlannerPlan): string {
		if (!plan.projectFile) throw new Error("Planner plan is missing its project file path");
		const metadataDir = resolve(this.projectCwd, ".vanora");
		const plansDir = resolve(metadataDir, "plans");
		if (!metadataDir.startsWith(`${this.projectCwd}${sep}`) || !plansDir.startsWith(`${metadataDir}${sep}`))
			throw new Error("Planner plans directory escapes project root");
		for (const directory of [metadataDir, plansDir]) {
			try {
				const stat = lstatSync(directory);
				if (stat.isSymbolicLink() || !stat.isDirectory())
					throw new Error(`Planner path must be a real directory: ${directory}`);
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
				mkdirSync(directory);
				const stat = lstatSync(directory);
				if (stat.isSymbolicLink() || !stat.isDirectory())
					throw new Error(`Planner path must be a real directory: ${directory}`);
			}
		}
		const filePath = resolve(this.projectCwd, plan.projectFile);
		if (!filePath.startsWith(`${plansDir}${sep}`) || dirname(filePath) !== plansDir)
			throw new Error("Generated planner file path escapes plans directory");
		const markdown = renderPlanMarkdown(plan);
		const fd = openSync(filePath, "w", 0o600);
		try {
			writeFileSync(fd, markdown, "utf8");
		} catch (error) {
			throw new Error(`Could not write planner file ${plan.projectFile}`, { cause: error });
		} finally {
			closeSync(fd);
		}
		return filePath;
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

function planGoalSlug(goal: string): string {
	const slug = goal
		.normalize("NFKD")
		.replace(/[\u0300-\u036f]/g, "")
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, "-")
		.replace(/^-+|-+$/g, "")
		.slice(0, 80)
		.replace(/-+$/g, "");
	return slug || "plan";
}

function renderPlanMarkdown(plan: PlannerPlan): string {
	return [
		`# Plan: ${plan.goal}`,
		"",
		`- Plan ID: ${plan.planId}`,
		`- Version: ${plan.version}`,
		`- Source task: ${plan.sourceTaskId}`,
		`- Source agent: ${plan.sourceAgentId}`,
		`- Created: ${plan.createdAt}`,
		...(plan.supersedes.length ? [`- Supersedes: ${plan.supersedes.join(", ")}`] : []),
		"",
		"## Steps",
		...plan.steps.flatMap((step) => [
			`### ${step.id}`,
			step.description,
			...(step.dependencies.length ? [`Dependencies: ${step.dependencies.join(", ")}`] : []),
			"",
		]),
		"## Risks",
		...(plan.risks.length ? plan.risks.map((risk) => `- ${risk}`) : ["- None"]),
		"",
		"## Evidence",
		...(plan.evidence.length ? plan.evidence.map((item) => `- ${item}`) : ["- None"]),
		"",
	].join("\n");
}

function parsePlan(entry: CustomEntry<unknown>): PlannerPlan | undefined {
	if (!Value.Check(PlannerPlanSchema, entry.data)) return undefined;
	return structuredClone(entry.data);
}
