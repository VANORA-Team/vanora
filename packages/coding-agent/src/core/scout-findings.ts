import { randomUUID } from "node:crypto";
import type { CustomEntry, SessionManager } from "./session-manager.ts";

export const SCOUT_FINDING_ENTRY = "pi.scout-finding";

export interface ScoutFinding {
	id: string;
	sourceTaskId: string;
	sourceAgentId: string;
	topic: string;
	paths: string[];
	finding: string;
	evidence: string[];
	createdAt: string;
	sourceOwnerId?: string;
	sourceBranchId?: string;
	sourceAttempt?: number;
	sourceStatus?: string;
	reportId?: string;
	chunkIndex?: number;
	chunkCount?: number;
	archiveKey?: string;
	supersedes?: string[];
	conflicts?: string[];
}

export type ScoutRole = "scout" | "planner" | "worker" | "reviewer" | "orchestrator";

export function scoutFindingActions(role: ScoutRole): readonly string[] {
	return role === "scout" ? ["list", "search", "inspect", "write"] : ["list", "search", "inspect"];
}

export interface ScoutFindingsIdentity {
	role: ScoutRole;
	ownerId: string;
	/** Active leaf token, not a stable branch ID. */
	branchId: string;
	agentId: string;
	taskId: string;
}

export interface ScoutFindingsStoreOptions {
	sessionManager: SessionManager;
	ownerId: string;
	/** Returns the active leaf token (or session ID before the first entry). */
	getBranchId: () => string;
}

export class ScoutFindingsStore {
	private readonly sessionManager: SessionManager;
	private readonly ownerId: string;
	private readonly getBranchId: () => string;

	constructor(options: ScoutFindingsStoreOptions) {
		this.sessionManager = options.sessionManager;
		this.ownerId = options.ownerId;
		this.getBranchId = options.getBranchId;
	}

	append(
		identity: ScoutFindingsIdentity,
		input: Omit<
			ScoutFinding,
			"id" | "sourceTaskId" | "sourceAgentId" | "createdAt" | "sourceOwnerId" | "sourceBranchId"
		>,
	): ScoutFinding {
		this.assertIdentity(identity);
		if (!scoutFindingActions(identity.role).includes("write")) throw new Error("Only scouts may write findings");
		if (input.archiveKey) {
			const previous = this.readCurrentBranch().find((item) => item.archiveKey === input.archiveKey);
			if (previous) return previous;
		}
		const finding: ScoutFinding = {
			...input,
			id: randomUUID(),
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			sourceTaskId: identity.taskId,
			sourceAgentId: identity.agentId,
			createdAt: new Date().toISOString(),
		};
		this.sessionManager.appendCustomEntry(SCOUT_FINDING_ENTRY, finding);
		return structuredClone(finding);
	}

	list(identity: ScoutFindingsIdentity): ScoutFinding[] {
		this.assertIdentity(identity);
		return this.readCurrentBranch();
	}

	search(identity: ScoutFindingsIdentity, query: string): ScoutFinding[] {
		this.assertIdentity(identity);
		const needle = query.trim().toLowerCase();
		if (!needle) throw new Error("Search query must not be empty");
		return this.readCurrentBranch().filter((item) =>
			[item.topic, item.finding, ...item.paths, ...item.evidence].some((text) =>
				text.toLowerCase().includes(needle),
			),
		);
	}

	inspect(identity: ScoutFindingsIdentity, id: string): ScoutFinding | undefined {
		this.assertIdentity(identity);
		return this.readCurrentBranch().find((item) => item.id === id);
	}

	private assertIdentity(identity: ScoutFindingsIdentity): void {
		if (identity.ownerId !== this.ownerId) {
			throw new Error("Findings owner does not match the root session");
		}
		if (!identity.branchId || identity.branchId !== this.getBranchId()) {
			throw new Error("Findings branch does not match the current root branch");
		}
		if (!identity.agentId || !identity.taskId) throw new Error("Agent and task identities are required");
	}

	private readCurrentBranch(): ScoutFinding[] {
		const findings: ScoutFinding[] = [];
		for (const entry of this.sessionManager.getBranch()) {
			if (entry.type !== "custom" || entry.customType !== SCOUT_FINDING_ENTRY) continue;
			const finding = parseFinding(entry as CustomEntry<unknown>);
			if (finding) findings.push(finding);
		}
		return findings;
	}
}

function parseFinding(entry: CustomEntry<unknown>): ScoutFinding | undefined {
	const value = entry.data;
	if (!value || typeof value !== "object") return undefined;
	const item = value as Partial<ScoutFinding>;
	if (
		typeof item.id !== "string" ||
		typeof item.sourceTaskId !== "string" ||
		typeof item.sourceAgentId !== "string" ||
		typeof item.topic !== "string" ||
		!Array.isArray(item.paths) ||
		!item.paths.every((path) => typeof path === "string") ||
		typeof item.finding !== "string" ||
		!Array.isArray(item.evidence) ||
		!item.evidence.every((evidence) => typeof evidence === "string") ||
		typeof item.createdAt !== "string" ||
		(item.supersedes !== undefined &&
			(!Array.isArray(item.supersedes) || !item.supersedes.every((id) => typeof id === "string"))) ||
		(item.conflicts !== undefined &&
			(!Array.isArray(item.conflicts) || !item.conflicts.every((id) => typeof id === "string"))) ||
		(item.sourceAttempt !== undefined && (!Number.isInteger(item.sourceAttempt) || item.sourceAttempt < 1)) ||
		(item.chunkIndex !== undefined && (!Number.isInteger(item.chunkIndex) || item.chunkIndex < 0)) ||
		(item.chunkCount !== undefined && (!Number.isInteger(item.chunkCount) || item.chunkCount < 1))
	) {
		return undefined;
	}
	return structuredClone(item as ScoutFinding);
}
