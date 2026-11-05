/**
 * Single source of truth for the trivial-vs-substantial planning boundary.
 *
 * A direct (non-planner-linked) worker assignment may declare only a trivial footprint. Anything
 * larger needs a planner, or an explicit `skipPlanningReason` on the task group. The predicate is
 * pure and positional: directory-vs-file is inferred from the declared path, never from disk.
 *
 * Non-signals: `symbols`, `instructions`, `constraints`, and `acceptance` are deliberately ignored.
 * Only the size, shape, and sensitivity of the declared footprint decide.
 */

export const PLANNING_POLICY = {
	maxTrivialFiles: 2,
	maxTrivialScopeItems: 5,
	maxTrivialModuleRoots: 1,
} as const;

export const SENSITIVE_PATH_PATTERNS: readonly RegExp[] = [
	/\/src\/index\.ts$/,
	/\/schemas?\//,
	/-schema\.ts$/,
	/session-manager\.ts$/,
];

export interface PlanningFootprint {
	files: string[];
	scope: unknown[];
	dependencies: string[];
}

export interface PlanningDecision {
	required: boolean;
	reasons: string[];
}

function normalizePath(filePath: string): string {
	const trimmed = filePath.replace(/^\.\//, "");
	return trimmed.replace(/\/+$/, "");
}

// A single path segment is a repo-root file, not a directory: root-level paths map to `<root>`.
function outerRootOf(normalized: string): string {
	const segments = normalized.split("/").filter((segment) => segment.length > 0);
	if (segments.length <= 1) return "<root>";
	return segments[0];
}

function packageMatch(filePath: string): { name: string; rest: string[] } | null {
	const match = /(?:^|\/)packages\/([^/]+)(?:\/|$)/.exec(filePath);
	if (!match) return null;
	const name = match[1];
	if (!name) return null;
	const after = filePath.slice(match.index + match[0].length);
	const rest = after === "" ? [] : after.split("/").filter((segment) => segment.length > 0);
	return { name, rest };
}

export function packageRootOf(filePath: string): string {
	const normalized = normalizePath(filePath);
	const pkg = packageMatch(normalized);
	if (pkg) return `packages/${pkg.name}`;
	return outerRootOf(normalized);
}

export function moduleRootOf(filePath: string): string {
	const normalized = normalizePath(filePath);
	const pkg = packageMatch(normalized);
	if (pkg) {
		const base = `packages/${pkg.name}`;
		const [first, second] = pkg.rest;
		if (first === undefined) return base;
		if (first !== "src") {
			if (pkg.rest.length === 1) return base;
			return `${base}/${first}`;
		}
		if (second === undefined) return `${base}/src`;
		if (pkg.rest.length === 2) return `${base}/src`;
		return `${base}/src/${second}`;
	}
	return outerRootOf(normalized);
}

export function requiresPlan(footprint: PlanningFootprint): PlanningDecision {
	const reasons: string[] = [];
	const { files, scope, dependencies } = footprint;

	if (files.length > PLANNING_POLICY.maxTrivialFiles) {
		reasons.push(`${files.length} declared files (limit ${PLANNING_POLICY.maxTrivialFiles})`);
	}

	const moduleRoots = [...new Set(files.map((file) => moduleRootOf(file)))].sort();
	if (moduleRoots.length > PLANNING_POLICY.maxTrivialModuleRoots) {
		reasons.push(
			`${moduleRoots.length} declared module roots (limit ${PLANNING_POLICY.maxTrivialModuleRoots}): ${moduleRoots.join(", ")}`,
		);
	}

	const unbounded = files.find((file) => file.includes("*") || file.endsWith("/"));
	if (unbounded !== undefined) {
		reasons.push(`unbounded path ${unbounded}`);
	}

	if (dependencies.length > 0) {
		reasons.push(`${dependencies.length} packet dependencies`);
	}

	const sensitive = files.find((file) => SENSITIVE_PATH_PATTERNS.some((pattern) => pattern.test(file)));
	if (sensitive !== undefined) {
		reasons.push(`touches sensitive path ${sensitive}`);
	}

	if (scope.length > PLANNING_POLICY.maxTrivialScopeItems) {
		reasons.push(`${scope.length} scope items (limit ${PLANNING_POLICY.maxTrivialScopeItems})`);
	}

	return { required: reasons.length > 0, reasons };
}

export function planningGateError(reasons: string[]): string {
	return `Direct worker assignment requires a plan: ${reasons.join("; ")}. Create the task group with plannerPath and pass planStepId, or record skipPlanningReason on the task group when planning is unnecessary.`;
}
