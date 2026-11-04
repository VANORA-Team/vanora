import { randomUUID } from "node:crypto";
import {
	closeSync,
	lstatSync,
	mkdirSync,
	openSync,
	readdirSync,
	readFileSync,
	unlinkSync,
	writeFileSync,
} from "node:fs";
import { resolve, sep } from "node:path";
import type { SessionManager } from "./session-manager.ts";

const FINDING_METADATA_START = "<!-- vanora-finding:metadata\n";
const FINDING_METADATA_END = "\n-->";

export interface ScoutFinding {
	id: string;
	filePath: string;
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
	/** Trusted project root, normally sessionManager.getCwd(). */
	projectCwd?: string;
	ownerId: string;
	/** Returns the active leaf token (or session ID before the first entry). */
	getBranchId: () => string;
}

type NewScoutFinding = Omit<
	ScoutFinding,
	"id" | "filePath" | "sourceTaskId" | "sourceAgentId" | "createdAt" | "sourceOwnerId" | "sourceBranchId"
>;

/** Project-backed findings that remain available independently of session history. */
export class ScoutFindingsStore {
	private readonly projectCwd: string;
	private readonly ownerId: string;
	private readonly getBranchId: () => string;

	constructor(options: ScoutFindingsStoreOptions) {
		this.projectCwd = resolve(options.projectCwd ?? options.sessionManager.getCwd());
		this.ownerId = options.ownerId;
		this.getBranchId = options.getBranchId;
	}

	append(identity: ScoutFindingsIdentity, input: NewScoutFinding): ScoutFinding {
		this.assertIdentity(identity);
		if (!scoutFindingActions(identity.role).includes("write")) throw new Error("Only scouts may write findings");
		const topic = input.topic.replace(/\s+/g, " ").trim();
		const findingText = input.finding.trim();
		if (!topic || !findingText) throw new Error("A finding topic and body are required");
		if (input.archiveKey) {
			const previous = this.list(identity).find((item) => item.archiveKey === input.archiveKey);
			if (previous) return previous;
		}

		const recordBase = {
			...structuredClone(input),
			topic,
			finding: findingText,
			id: randomUUID(),
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			sourceTaskId: identity.taskId,
			sourceAgentId: identity.agentId,
			createdAt: new Date().toISOString(),
		};
		const findingsDir = this.ensureFindingsDirectory();
		const slug = findingTitleSlug(topic);
		for (let suffix = 1; suffix <= 10_000; suffix++) {
			const filename = `${slug}${suffix === 1 ? "" : `-${suffix}`}.md`;
			const filePath = `.vanora/findings/${filename}`;
			const absolutePath = resolve(findingsDir, filename);
			const finding: ScoutFinding = { ...recordBase, filePath };
			let fd: number | undefined;
			try {
				fd = openSync(absolutePath, "wx", 0o600);
				writeFileSync(fd, renderFindingMarkdown(finding), "utf8");
				return structuredClone(finding);
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code === "EEXIST") continue;
				if (fd !== undefined) {
					try {
						closeSync(fd);
					} catch {
						// Preserve the original write error.
					}
					try {
						unlinkSync(absolutePath);
					} catch {
						// Preserve the original write error.
					}
				}
				throw new Error(`Could not persist finding ${filePath}`, { cause: error });
			} finally {
				if (fd !== undefined) {
					try {
						closeSync(fd);
					} catch {
						// The descriptor may already be closed after a failed write.
					}
				}
			}
		}
		throw new Error(`Could not allocate a unique filename for finding: ${topic}`);
	}

	list(identity: ScoutFindingsIdentity): ScoutFinding[] {
		this.assertIdentity(identity);
		const findingsDir = this.findingsDirectory(false);
		if (!findingsDir) return [];
		const findings: ScoutFinding[] = [];
		for (const filename of readdirSync(findingsDir)) {
			if (!filename.endsWith(".md")) continue;
			const filePath = `.vanora/findings/${filename}`;
			const finding = this.readFindingFile(findingsDir, filename, filePath);
			if (finding) findings.push(finding);
		}
		return findings.sort((a, b) => b.createdAt.localeCompare(a.createdAt) || a.filePath.localeCompare(b.filePath));
	}

	search(identity: ScoutFindingsIdentity, query: string): ScoutFinding[] {
		this.assertIdentity(identity);
		const needle = query.trim().toLowerCase();
		if (!needle) throw new Error("Search query must not be empty");
		return this.list(identity).filter((item) =>
			[item.topic, item.finding, ...item.paths, ...item.evidence].some((text) =>
				text.toLowerCase().includes(needle),
			),
		);
	}

	inspect(identity: ScoutFindingsIdentity, filePath: string): ScoutFinding | undefined {
		this.assertIdentity(identity);
		const match = /^\.vanora\/findings\/([^/]+\.md)$/.exec(filePath);
		if (!match) throw new Error("Finding path must be a file under .vanora/findings");
		const findingsDir = this.findingsDirectory(false);
		if (!findingsDir) return undefined;
		return this.readFindingFile(findingsDir, match[1]!, filePath);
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

	private readFindingFile(findingsDir: string, filename: string, filePath: string): ScoutFinding | undefined {
		const absolutePath = resolve(findingsDir, filename);
		if (!absolutePath.startsWith(`${findingsDir}${sep}`)) return undefined;
		try {
			const stat = lstatSync(absolutePath);
			if (!stat.isFile() || stat.isSymbolicLink()) return undefined;
			return parseFindingMarkdown(readFileSync(absolutePath, "utf8"), filePath);
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
			throw error;
		}
	}

	private findingsDirectory(create: boolean): string | undefined {
		const metadataDir = resolve(this.projectCwd, ".vanora");
		const findingsDir = resolve(metadataDir, "findings");
		if (!metadataDir.startsWith(`${this.projectCwd}${sep}`) || !findingsDir.startsWith(`${metadataDir}${sep}`)) {
			throw new Error("Findings directory escapes project root");
		}
		for (const directory of [metadataDir, findingsDir]) {
			try {
				const stat = lstatSync(directory);
				if (stat.isSymbolicLink() || !stat.isDirectory()) {
					throw new Error(`Findings path must be a real directory: ${directory}`);
				}
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
				if (!create) return undefined;
				mkdirSync(directory);
			}
		}
		return findingsDir;
	}

	private ensureFindingsDirectory(): string {
		return this.findingsDirectory(true)!;
	}
}

function findingTitleSlug(title: string): string {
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
	const safe = slug || "finding";
	return /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i.test(safe) ? `finding-${safe}` : safe;
}

function renderFindingMarkdown(finding: ScoutFinding): string {
	const metadata = { ...finding, finding: undefined };
	const safeMetadata = JSON.stringify(metadata, null, 2).replace(/-->/g, "--\\u003e");
	return [
		FINDING_METADATA_START.trimEnd(),
		safeMetadata,
		FINDING_METADATA_END,
		`# ${finding.topic}`,
		"",
		`- File: ${finding.filePath}`,
		`- Created: ${finding.createdAt}`,
		`- Source task: ${finding.sourceTaskId}`,
		`- Source agent: ${finding.sourceAgentId}`,
		...(finding.sourceAttempt === undefined ? [] : [`- Attempt: ${finding.sourceAttempt}`]),
		...(finding.sourceStatus ? [`- Source status: ${finding.sourceStatus}`] : []),
		...(finding.paths.length ? ["", "## Paths", ...finding.paths.map((path) => `- ${path}`)] : []),
		"",
		"## Finding",
		"",
		finding.finding,
		"",
		"## Evidence",
		...(finding.evidence.length ? finding.evidence.map((item) => `- ${item}`) : ["- None recorded"]),
		"",
	].join("\n");
}

function parseFindingMarkdown(markdown: string, filePath: string): ScoutFinding | undefined {
	const start = markdown.indexOf(FINDING_METADATA_START);
	if (start !== 0) return undefined;
	const metadataStart = start + FINDING_METADATA_START.length;
	const metadataEnd = markdown.indexOf(FINDING_METADATA_END, metadataStart);
	if (metadataEnd < 0) return undefined;
	let value: unknown;
	try {
		value = JSON.parse(markdown.slice(metadataStart, metadataEnd));
	} catch {
		return undefined;
	}
	if (!value || typeof value !== "object") return undefined;
	const item = value as Partial<ScoutFinding>;
	if (
		typeof item.id !== "string" ||
		typeof item.sourceTaskId !== "string" ||
		typeof item.sourceAgentId !== "string" ||
		typeof item.topic !== "string" ||
		!Array.isArray(item.paths) ||
		!item.paths.every((path) => typeof path === "string") ||
		!Array.isArray(item.evidence) ||
		!item.evidence.every((evidence) => typeof evidence === "string") ||
		typeof item.createdAt !== "string" ||
		(item.sourceAttempt !== undefined && (!Number.isInteger(item.sourceAttempt) || item.sourceAttempt < 1)) ||
		(item.chunkIndex !== undefined && (!Number.isInteger(item.chunkIndex) || item.chunkIndex < 0)) ||
		(item.chunkCount !== undefined && (!Number.isInteger(item.chunkCount) || item.chunkCount < 1)) ||
		(item.supersedes !== undefined &&
			(!Array.isArray(item.supersedes) || !item.supersedes.every((id) => typeof id === "string"))) ||
		(item.conflicts !== undefined &&
			(!Array.isArray(item.conflicts) || !item.conflicts.every((id) => typeof id === "string")))
	) {
		return undefined;
	}
	const markdownBody = markdown.slice(metadataEnd + FINDING_METADATA_END.length);
	const findingHeading = markdownBody.indexOf("\n## Finding\n");
	if (findingHeading < 0) return undefined;
	const evidenceHeading = markdownBody.indexOf("\n## Evidence\n", findingHeading);
	if (evidenceHeading < 0) return undefined;
	const finding = markdownBody.slice(findingHeading + "\n## Finding\n".length, evidenceHeading).trim();
	if (!finding) return undefined;
	return {
		...(item as Omit<ScoutFinding, "finding" | "filePath">),
		filePath,
		finding,
	};
}
