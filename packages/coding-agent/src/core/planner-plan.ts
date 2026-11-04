import { randomUUID } from "node:crypto";
import {
	closeSync,
	lstatSync,
	mkdirSync,
	openSync,
	readdirSync,
	readFileSync,
	renameSync,
	unlinkSync,
	writeFileSync,
} from "node:fs";
import { dirname, resolve, sep } from "node:path";
import type { AgentRoleOrOrchestrator } from "./agent-roles.ts";
import type { SessionManager } from "./session-manager.ts";

const PLAN_METADATA_START = "<!-- vanora-planner:metadata\n";
const PLAN_METADATA_END = "\n-->";

export type PlannerRole = AgentRoleOrOrchestrator;
export type PlannerPlanAction = "write" | "list" | "inspect";

export function plannerPlanActions(role: PlannerRole): readonly PlannerPlanAction[] {
	return role === "planner" ? ["write", "list", "inspect"] : ["list", "inspect"];
}

export interface PlannerPlanIdentity {
	role: PlannerRole;
	ownerId: string;
	/** Active leaf token, not a stable branch ID. */
	branchId: string;
	agentId: string;
	assignmentId: string;
}

export type PlannerPlanStatus = "ready" | "needs_root_decision";
export type PlannerStepReadiness = PlannerPlanStatus;

export interface PlannerPlanStep {
	id: string;
	readiness: PlannerStepReadiness;
	rootDecisionIds: string[];
	goal: string;
	files: string[];
	symbols: string[];
	instructions: string;
	scope: string[];
	constraints: string[];
	dependencies: string[];
	acceptance: string[];
	verification: Array<{ command: string; expected: string }>;
}

export interface PlannerRootDecision {
	id: string;
	kind: "missing_evidence" | "ambiguous_intent";
	issue: string;
	whyBlocked: string;
	rootAction: "gather_evidence" | "clarify_intent";
	requiredInput: string;
	evidence: string[];
}

export interface PlannerPlanStoreOptions {
	sessionManager: SessionManager;
	/** Trusted project root, normally sessionManager.getCwd(). */
	projectCwd?: string;
	ownerId: string;
	/** Returns the active leaf token (or session ID before the first entry). */
	getBranchId: () => string;
	now?: () => Date;
}

export interface NewPlannerPlan {
	goal: string;
	steps: PlannerPlanStep[];
	rootDecisions: PlannerRootDecision[];
	risks: string[];
	evidence: string[];
}

export interface PlannerPlanSummary {
	title: string;
	path: string;
	updatedAt: string;
	status: PlannerPlanStatus;
}

export interface PlannerPlanArtifact extends PlannerPlanSummary {
	goal: string;
	steps: PlannerPlanStep[];
	rootDecisions: PlannerRootDecision[];
	evidence: string[];
	markdown: string;
}

interface PlanMetadata {
	title: string;
	goal: string;
	updatedAt: string;
	sourceTaskId?: string;
	sourceAgentId?: string;
	sourceOwnerId?: string;
	sourceBranchId?: string;
	status?: PlannerPlanStatus;
	steps?: PlannerPlanStep[];
	rootDecisions?: PlannerRootDecision[];
	risks?: string[];
	evidence: string[];
}

/** Markdown snapshots stored in the project, with no separate session plan database. */
export class PlannerPlanStore {
	private readonly sessionManager: SessionManager;
	private readonly projectCwd: string;
	private readonly ownerId: string;
	private readonly getBranchId: () => string;
	private readonly now: () => Date;

	constructor(options: PlannerPlanStoreOptions) {
		this.sessionManager = options.sessionManager;
		this.projectCwd = resolve(options.projectCwd ?? options.sessionManager.getCwd());
		this.ownerId = options.ownerId;
		this.getBranchId = options.getBranchId;
		this.now = options.now ?? (() => new Date());
	}

	write(identity: PlannerPlanIdentity, input: NewPlannerPlan): PlannerPlanArtifact {
		this.assertIdentity(identity);
		if (!plannerPlanActions(identity.role).includes("write")) throw new Error("Only planners may write plans");
		if (!input || typeof input !== "object") throw new Error("A planner plan is required");
		const normalized = normalizePlan(input);
		validatePlanContent(normalized);
		propagateRootDecisions(normalized.steps);
		const status = planStatus(normalized.steps);
		const title = normalized.goal.replace(/\s+/g, " ");
		const updatedAt = this.now().toISOString();
		const metadata: PlanMetadata = {
			title,
			goal: normalized.goal,
			updatedAt,
			status,
			sourceTaskId: identity.assignmentId,
			sourceAgentId: identity.agentId,
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			steps: normalized.steps,
			rootDecisions: normalized.rootDecisions,
			risks: normalized.risks,
			evidence: normalized.evidence,
		};
		const plansDir = this.ensurePlansDirectory();
		const filename = this.targetFilename(plansDir, title);
		const path = `.vanora/plans/${filename}`;
		const markdown = renderPlanMarkdown(metadata, path);
		this.writeSnapshot(plansDir, filename, markdown);
		return {
			title,
			path,
			updatedAt,
			status,
			goal: normalized.goal,
			steps: normalized.steps,
			rootDecisions: normalized.rootDecisions,
			evidence: normalized.evidence,
			markdown,
		};
	}

	list(identity: PlannerPlanIdentity): PlannerPlanSummary[] {
		this.assertIdentity(identity);
		const plansDir = this.plansDirectory(false);
		if (!plansDir) return [];
		const plans: PlannerPlanSummary[] = [];
		for (const filename of readdirSync(plansDir)) {
			if (!filename.endsWith(".md")) continue;
			const path = `.vanora/plans/${filename}`;
			const plan = this.readPlanFile(plansDir, filename, path);
			if (plan) plans.push({ title: plan.title, path, updatedAt: plan.updatedAt, status: plan.status });
		}
		return plans.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt) || a.path.localeCompare(b.path));
	}

	inspect(identity: PlannerPlanIdentity, path: string): PlannerPlanArtifact | undefined {
		this.assertIdentity(identity);
		const match = /^\.vanora\/plans\/([^/]+\.md)$/.exec(path);
		if (!match) throw new Error("Plan path must be a file under .vanora/plans");
		const plansDir = this.plansDirectory(false);
		if (!plansDir) return undefined;
		return this.readPlanFile(plansDir, match[1]!, path);
	}

	private targetFilename(plansDir: string, title: string): string {
		const slug = planTitleSlug(title);
		for (let suffix = 1; suffix <= 10_000; suffix++) {
			const filename = `${slug}${suffix === 1 ? "" : `-${suffix}`}.md`;
			const absolutePath = resolve(plansDir, filename);
			try {
				const stat = lstatSync(absolutePath);
				if (!stat.isFile() || stat.isSymbolicLink()) {
					throw new Error(`Planner path must be a regular file: ${absolutePath}`);
				}
				const existing = this.readPlanFile(plansDir, filename, `.vanora/plans/${filename}`);
				if (existing?.title === title) return filename;
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code === "ENOENT") return filename;
				throw error;
			}
		}
		throw new Error(`Could not allocate a plan filename for: ${title}`);
	}

	private writeSnapshot(plansDir: string, filename: string, markdown: string): void {
		const targetPath = resolve(plansDir, filename);
		if (dirname(targetPath) !== plansDir || !targetPath.startsWith(`${plansDir}${sep}`)) {
			throw new Error("Generated planner file path escapes plans directory");
		}
		const temporaryPath = resolve(plansDir, `.tmp-${randomUUID()}`);
		let fd: number | undefined;
		try {
			fd = openSync(temporaryPath, "wx", 0o600);
			writeFileSync(fd, markdown, "utf8");
			closeSync(fd);
			fd = undefined;
			renameSync(temporaryPath, targetPath);
		} catch (error) {
			if (fd !== undefined) {
				try {
					closeSync(fd);
				} catch {
					// Preserve the original write error.
				}
			}
			try {
				unlinkSync(temporaryPath);
			} catch {
				// The temporary file may not have been created.
			}
			throw new Error(`Could not write planner file .vanora/plans/${filename}`, { cause: error });
		}
	}

	private assertIdentity(identity: PlannerPlanIdentity): void {
		if (identity.ownerId !== this.ownerId || identity.ownerId !== this.sessionManager.getSessionId()) {
			throw new Error("Plan owner does not match the root session");
		}
		if (!identity.branchId || identity.branchId !== this.getBranchId()) {
			throw new Error("Plan branch does not match the current root branch");
		}
		if (!identity.agentId || !identity.assignmentId) throw new Error("Agent and assignment identities are required");
	}

	private readPlanFile(plansDir: string, filename: string, path: string): PlannerPlanArtifact | undefined {
		const absolutePath = resolve(plansDir, filename);
		if (!absolutePath.startsWith(`${plansDir}${sep}`)) return undefined;
		try {
			const stat = lstatSync(absolutePath);
			if (!stat.isFile() || stat.isSymbolicLink()) return undefined;
			const markdown = readFileSync(absolutePath, "utf8");
			const metadata = parsePlanMetadata(markdown);
			const title = metadata?.title ?? parsePlanTitle(markdown);
			if (!title) return undefined;
			const snapshot = getPersistedPlanSnapshot(metadata);
			const visibleMarkdown = snapshot.valid
				? markdown
				: `> Execution status: needs_root_decision. This legacy or incomplete plan is not an executable packet.\n\n${markdown}`;
			return {
				title,
				path,
				updatedAt: metadata?.updatedAt ?? stat.mtime.toISOString(),
				status: snapshot.status,
				goal: metadata?.goal ?? title,
				steps: snapshot.steps,
				rootDecisions: snapshot.rootDecisions,
				evidence: metadata?.evidence ?? [],
				markdown: visibleMarkdown,
			};
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
			throw error;
		}
	}

	private plansDirectory(create: boolean): string | undefined {
		const metadataDir = resolve(this.projectCwd, ".vanora");
		const plansDir = resolve(metadataDir, "plans");
		if (!metadataDir.startsWith(`${this.projectCwd}${sep}`) || !plansDir.startsWith(`${metadataDir}${sep}`)) {
			throw new Error("Planner plans directory escapes project root");
		}
		for (const directory of [metadataDir, plansDir]) {
			try {
				const stat = lstatSync(directory);
				if (stat.isSymbolicLink() || !stat.isDirectory()) {
					throw new Error(`Planner path must be a real directory: ${directory}`);
				}
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
				if (!create) return undefined;
				mkdirSync(directory);
			}
		}
		return plansDir;
	}

	private ensurePlansDirectory(): string {
		return this.plansDirectory(true)!;
	}
}

function normalizePlan(input: NewPlannerPlan): NewPlannerPlan {
	if (typeof input.goal !== "string") throw new Error("A non-empty plan goal is required");
	if (!Array.isArray(input.steps)) throw new Error("Plan steps must be an array");
	if (!Array.isArray(input.rootDecisions)) throw new Error("Plan rootDecisions must be an array");
	return {
		goal: input.goal.trim(),
		steps: input.steps.map((step) => {
			if (!step || typeof step !== "object") throw new Error("Each plan step must be an object");
			return {
				id: trimText(step.id, "step id"),
				readiness: step.readiness,
				rootDecisionIds: normalizeStringArray(step.rootDecisionIds, "step rootDecisionIds"),
				goal: trimText(step.goal, "step goal"),
				files: normalizeStringArray(step.files, "step files"),
				symbols: normalizeStringArray(step.symbols, "step symbols"),
				instructions: trimText(step.instructions, "step instructions"),
				scope: normalizeStringArray(step.scope, "step scope"),
				constraints: normalizeStringArray(step.constraints, "step constraints"),
				dependencies: normalizeStringArray(step.dependencies, "step dependencies"),
				acceptance: normalizeStringArray(step.acceptance, "step acceptance"),
				verification: normalizeVerification(step.verification),
			};
		}),
		rootDecisions: input.rootDecisions.map((decision) => {
			if (!decision || typeof decision !== "object") throw new Error("Each root decision must be an object");
			return {
				id: trimText(decision.id, "root decision id"),
				kind: decision.kind,
				issue: trimText(decision.issue, "root decision issue"),
				whyBlocked: trimText(decision.whyBlocked, "root decision reason"),
				rootAction: decision.rootAction,
				requiredInput: trimText(decision.requiredInput, "root decision required input"),
				evidence: normalizeStringArray(decision.evidence, "root decision evidence"),
			};
		}),
		risks: normalizeStringArray(input.risks, "plan risks"),
		evidence: normalizeStringArray(input.evidence, "plan evidence"),
	};
}

function normalizeVerification(value: PlannerPlanStep["verification"]): PlannerPlanStep["verification"] {
	if (!Array.isArray(value)) throw new Error("Step verification must be an array");
	return value.map((item) => {
		if (!item || typeof item !== "object") throw new Error("Each verification item must be an object");
		return {
			command: trimText(item.command, "verification command"),
			expected: trimText(item.expected, "verification expectation"),
		};
	});
}

function normalizeStringArray(value: string[], label: string): string[] {
	if (!Array.isArray(value)) throw new Error(`${label} must be an array`);
	return value.map((item) => trimText(item, label));
}

function trimText(value: string, label: string): string {
	if (typeof value !== "string") throw new Error(`${label} must be text`);
	return value.trim();
}

function validatePlanContent(input: NewPlannerPlan): void {
	assertText(input.goal, "plan goal", 4000);
	if (input.steps.length === 0 || input.steps.length > 200)
		throw new Error("A plan must contain between 1 and 200 steps");
	if (input.rootDecisions.length > 100) throw new Error("A plan may contain at most 100 root decisions");
	assertStringArray(input.risks, "plan risks", 0, 100, 4000);
	assertStringArray(input.evidence, "plan evidence", 0, 100, 4000);
	const stepIds = new Set<string>();
	for (const step of input.steps) {
		assertText(step.id, "step id", 100);
		if (stepIds.has(step.id)) throw new Error(`Duplicate plan step id: ${step.id}`);
		stepIds.add(step.id);
	}
	const decisionIds = new Set<string>();
	for (const decision of input.rootDecisions) {
		assertText(decision.id, "root decision id", 100);
		if (decisionIds.has(decision.id)) throw new Error(`Duplicate root decision id: ${decision.id}`);
		decisionIds.add(decision.id);
		if (decision.kind !== "missing_evidence" && decision.kind !== "ambiguous_intent") {
			throw new Error(`Invalid kind for root decision ${decision.id}`);
		}
		if (decision.rootAction !== "gather_evidence" && decision.rootAction !== "clarify_intent") {
			throw new Error(`Invalid root action for decision ${decision.id}`);
		}
		assertText(decision.issue, `root decision ${decision.id} issue`, 4000);
		assertText(decision.whyBlocked, `root decision ${decision.id} reason`, 4000);
		assertText(decision.requiredInput, `root decision ${decision.id} required input`, 4000);
		assertStringArray(decision.evidence, `root decision ${decision.id} evidence`, 0, 100, 4000);
	}
	for (const step of input.steps) {
		if (step.readiness !== "ready" && step.readiness !== "needs_root_decision") {
			throw new Error(`Invalid readiness on step ${step.id}`);
		}
		assertText(step.goal, `step ${step.id} goal`, 4000);
		assertText(step.instructions, `step ${step.id} instructions`, 4000);
		assertStringArray(step.files, `step ${step.id} files`, 0, 100, 1000);
		assertStringArray(step.symbols, `step ${step.id} symbols`, 0, 100, 1000);
		assertStringArray(step.scope, `step ${step.id} scope`, 0, 100, 4000);
		assertStringArray(step.constraints, `step ${step.id} constraints`, 0, 100, 4000);
		assertStringArray(step.rootDecisionIds, `step ${step.id} rootDecisionIds`, 0, 100, 100);
		assertStringArray(step.dependencies, `step ${step.id} dependencies`, 0, 200, 100);
		assertStringArray(step.acceptance, `step ${step.id} acceptance`, 0, 100, 4000);
		if (!Array.isArray(step.verification) || step.verification.length > 100) {
			throw new Error(`Step ${step.id} verification must be an array of commands`);
		}
		for (const [index, verification] of step.verification.entries()) {
			assertText(verification.command, `step ${step.id} verification command ${index + 1}`, 2000);
			assertText(verification.expected, `step ${step.id} verification expectation ${index + 1}`, 4000);
		}
		for (const file of step.files) assertRepositoryPath(file, step.id);
		if (step.readiness === "ready") {
			if (step.files.length === 0 && step.symbols.length === 0) {
				throw new Error(`Ready step ${step.id} must name at least one allowed file or symbol`);
			}
			if (step.scope.length === 0 || step.constraints.length === 0) {
				throw new Error(`Ready step ${step.id} must define scope and constraints`);
			}
			if (step.acceptance.length === 0 || step.verification.length === 0) {
				throw new Error(`Ready step ${step.id} must define acceptance and verification`);
			}
			if (step.rootDecisionIds.length > 0) {
				throw new Error(`Ready step ${step.id} cannot reference unresolved root decisions`);
			}
		} else {
			if (step.rootDecisionIds.length === 0) {
				throw new Error(`Blocked step ${step.id} must reference at least one root decision`);
			}
			if (step.constraints.length === 0) {
				throw new Error(`Blocked step ${step.id} must state its dispatch constraint`);
			}
		}
		for (const decisionId of step.rootDecisionIds) {
			if (!decisionIds.has(decisionId)) throw new Error(`Unknown root decision ${decisionId} in step ${step.id}`);
		}
		const workerText = [
			step.goal,
			step.instructions,
			...step.scope,
			...step.constraints,
			...step.acceptance,
			...step.verification.flatMap((item) => [item.command, item.expected]),
		].join("\n");
		if (containsDelegatedDecision(workerText)) {
			throw new Error(`Step ${step.id} leaves an implementation decision to its worker`);
		}
	}
	for (const step of input.steps) {
		const dependencies = new Set<string>();
		for (const dependency of step.dependencies) {
			if (!stepIds.has(dependency)) throw new Error(`Unknown dependency ${dependency} in step ${step.id}`);
			if (dependency === step.id) throw new Error(`Step ${step.id} cannot depend on itself`);
			if (dependencies.has(dependency)) throw new Error(`Duplicate dependency ${dependency} in step ${step.id}`);
			dependencies.add(dependency);
		}
	}
	assertDependencyGraphAcyclic(input.steps);
	for (const decision of input.rootDecisions) {
		if (
			!input.steps.some(
				(step) => step.readiness === "needs_root_decision" && step.rootDecisionIds.includes(decision.id),
			)
		) {
			throw new Error(`Root decision ${decision.id} is not attached to a blocked step`);
		}
	}
}

function assertText(value: string, label: string, maxLength: number): void {
	if (typeof value !== "string" || !value.trim() || value.length > maxLength) {
		throw new Error(`${label} must be non-empty and at most ${maxLength} characters`);
	}
}

function assertStringArray(
	values: string[],
	label: string,
	minItems: number,
	maxItems: number,
	maxLength: number,
): void {
	if (!Array.isArray(values) || values.length < minItems || values.length > maxItems) {
		throw new Error(`${label} must contain between ${minItems} and ${maxItems} items`);
	}
	for (const value of values) assertText(value, label, maxLength);
}

function assertRepositoryPath(path: string, stepId: string): void {
	if (
		path.startsWith("/") ||
		path.includes("\\") ||
		/^[a-zA-Z]:/.test(path) ||
		/[?*{}[\]]/.test(path) ||
		path.split("/").some((part) => !part || part === "." || part === "..")
	) {
		throw new Error(`Step ${stepId} has an unsafe or non-exact repository path: ${path}`);
	}
}

function assertDependencyGraphAcyclic(steps: PlannerPlanStep[]): void {
	const byId = new Map(steps.map((step) => [step.id, step]));
	const visiting = new Set<string>();
	const visited = new Set<string>();
	const visit = (id: string): void => {
		if (visiting.has(id)) throw new Error(`Plan dependencies contain a cycle at step ${id}`);
		if (visited.has(id)) return;
		visiting.add(id);
		for (const dependency of byId.get(id)!.dependencies) visit(dependency);
		visiting.delete(id);
		visited.add(id);
	};
	for (const step of steps) visit(step.id);
}

function propagateRootDecisions(steps: PlannerPlanStep[]): void {
	const byId = new Map(steps.map((step) => [step.id, step]));
	const visited = new Set<string>();
	const visit = (step: PlannerPlanStep): void => {
		if (visited.has(step.id)) return;
		for (const dependencyId of step.dependencies) visit(byId.get(dependencyId)!);
		const inherited = step.dependencies.flatMap((id) => {
			const dependency = byId.get(id)!;
			return dependency.readiness === "needs_root_decision" ? dependency.rootDecisionIds : [];
		});
		if (inherited.length > 0) {
			step.readiness = "needs_root_decision";
			step.rootDecisionIds = [...new Set([...step.rootDecisionIds, ...inherited])];
		}
		visited.add(step.id);
	};
	for (const step of steps) visit(step);
}

function planStatus(steps: PlannerPlanStep[]): PlannerPlanStatus {
	return steps.some((step) => step.readiness === "needs_root_decision") ? "needs_root_decision" : "ready";
}

function containsDelegatedDecision(text: string): boolean {
	const patterns = [
		/自行决定|自行选择|视情况|看情况|酌情(?:决定|处理|调整)?|选择(?:合适|适当|适宜)(?:的)?(?:方案|实现|方式|方法)/gu,
		/\b(?:choose|select|pick)\s+(?:the\s+)?(?:appropriate|suitable|best|preferred|correct)\s+(?:solution|approach|implementation|option|method)\b/giu,
		/\b(?:as|if)\s+(?:needed|appropriate|necessary|applicable)\b/giu,
		/\buse\s+your\s+(?:judgment|discretion)\b/giu,
		/\b(?:you|the worker)\s+(?:may|can|should|must)\s+(?:choose|select|decide)\b/giu,
		/\bdecide\s+(?:how|whether|which)\b/giu,
	];
	for (const pattern of patterns) {
		pattern.lastIndex = 0;
		for (const match of text.matchAll(pattern)) {
			const before = text.slice(0, match.index ?? 0);
			const clauseStart = Math.max(
				before.lastIndexOf("."),
				before.lastIndexOf("。"),
				before.lastIndexOf(";"),
				before.lastIndexOf("；"),
				before.lastIndexOf("\n"),
			);
			const prefix = before.slice(clauseStart + 1);
			if (
				!/(?:不(?:要|得|能|可|应)|禁止|避免|don't|do not|never|must not|should not|cannot|avoid)\s*$/iu.test(prefix)
			) {
				return true;
			}
		}
	}
	return false;
}

function getPersistedPlanSnapshot(metadata?: PlanMetadata): {
	valid: boolean;
	status: PlannerPlanStatus;
	steps: PlannerPlanStep[];
	rootDecisions: PlannerRootDecision[];
} {
	const fallback = {
		valid: false,
		status: "needs_root_decision" as const,
		steps: [] as PlannerPlanStep[],
		rootDecisions: [] as PlannerRootDecision[],
	};
	if (
		!metadata ||
		(metadata.status !== "ready" && metadata.status !== "needs_root_decision") ||
		!Array.isArray(metadata.steps) ||
		!Array.isArray(metadata.rootDecisions) ||
		!Array.isArray(metadata.risks)
	) {
		return fallback;
	}
	try {
		const input = normalizePlan({
			goal: metadata.goal,
			steps: metadata.steps,
			rootDecisions: metadata.rootDecisions,
			risks: metadata.risks,
			evidence: metadata.evidence,
		});
		validatePlanContent(input);
		propagateRootDecisions(input.steps);
		const status = planStatus(input.steps);
		if (status !== metadata.status || JSON.stringify(input.steps) !== JSON.stringify(metadata.steps)) return fallback;
		return { valid: true, status, steps: input.steps, rootDecisions: input.rootDecisions };
	} catch {
		return fallback;
	}
}

function planTitleSlug(title: string): string {
	const slug = Array.from(
		title
			.normalize("NFC")
			.toLowerCase()
			.replace(/[^\p{Letter}\p{Number}]+/gu, "-")
			.replace(/^-+|-+$/g, ""),
	)
		.slice(0, 80)
		.join("")
		.replace(/-+$/g, "");
	const safe = slug || "plan";
	return /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i.test(safe) ? `plan-${safe}` : safe;
}

function renderPlanMarkdown(metadata: PlanMetadata, path: string): string {
	const safeMetadata = JSON.stringify({ ...metadata, path }, null, 2).replace(/-->/g, "--\\u003e");
	const singleLineGoal = metadata.goal.replace(/\s+/g, " ");
	const steps = metadata.steps ?? [];
	const rootDecisions = metadata.rootDecisions ?? [];
	const risks = metadata.risks ?? [];
	return [
		PLAN_METADATA_START.trimEnd(),
		safeMetadata,
		PLAN_METADATA_END,
		`# Plan: ${singleLineGoal}`,
		"",
		`- Updated: ${metadata.updatedAt}`,
		...(metadata.sourceTaskId ? [`- Source task: ${metadata.sourceTaskId}`] : []),
		...(metadata.sourceAgentId ? [`- Source agent: ${metadata.sourceAgentId}`] : []),
		"",
		"## Execution status",
		`- ${metadata.status ?? "needs_root_decision"}`,
		"",
		"## Root decisions / blockers",
		...(rootDecisions.length
			? rootDecisions.flatMap((decision) => [
					`### ${decision.id} (${decision.kind})`,
					`- Issue: ${decision.issue}`,
					`- Why blocked: ${decision.whyBlocked}`,
					`- Root action: ${decision.rootAction}`,
					`- Required input: ${decision.requiredInput}`,
					`- Evidence: ${decision.evidence.length ? decision.evidence.join(" | ") : "None recorded"}`,
					"",
				])
			: ["- None", ""]),
		"## Steps",
		...(steps.length
			? steps.flatMap((step) => [
					`### ${step.id} (${step.readiness})`,
					`- Goal: ${step.goal}`,
					`- Allowed files: ${step.files.join(", ") || "None; blocked until root decision"}`,
					`- Allowed symbols: ${step.symbols.join(", ") || "None"}`,
					`- Instructions: ${step.instructions}`,
					`- Scope: ${step.scope.join("; ") || "None; blocked until root decision"}`,
					`- Constraints: ${step.constraints.join("; ")}`,
					`- Dependencies: ${step.dependencies.join(", ") || "None"}`,
					`- Root decisions: ${step.rootDecisionIds.join(", ") || "None"}`,
					`- Acceptance: ${step.acceptance.length ? step.acceptance.join("; ") : "Not defined; blocked"}`,
					`- Verification: ${step.verification.length ? step.verification.map((item) => `${item.command} → ${item.expected}`).join("; ") : "Not defined; blocked"}`,
					"",
				])
			: ["- None", ""]),
		"## Risks",
		...(risks.length ? risks.map((risk) => `- ${risk}`) : ["- None"]),
		"",
		"## Evidence",
		...(metadata.evidence.length ? metadata.evidence.map((item) => `- ${item}`) : ["- None"]),
		"",
	].join("\n");
}

function parsePlanMetadata(markdown: string): PlanMetadata | undefined {
	if (!markdown.startsWith(PLAN_METADATA_START)) return undefined;
	const start = PLAN_METADATA_START.length;
	const end = markdown.indexOf(PLAN_METADATA_END, start);
	if (end < 0) return undefined;
	let value: unknown;
	try {
		value = JSON.parse(markdown.slice(start, end));
	} catch {
		return undefined;
	}
	if (!value || typeof value !== "object") return undefined;
	const candidate = value as Partial<PlanMetadata>;
	if (
		typeof candidate.title !== "string" ||
		typeof candidate.goal !== "string" ||
		typeof candidate.updatedAt !== "string" ||
		!Array.isArray(candidate.evidence) ||
		!candidate.evidence.every((item) => typeof item === "string")
	) {
		return undefined;
	}
	return candidate as PlanMetadata;
}

function parsePlanTitle(markdown: string): string | undefined {
	const heading = markdown.match(/^# Plan: (.+)$/m);
	return heading?.[1]?.trim() || undefined;
}
