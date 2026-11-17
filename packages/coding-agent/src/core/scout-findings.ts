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
import { resolve, sep } from "node:path";
import type { AgentRoleOrOrchestrator } from "./agent-roles.ts";
import type { SessionManager } from "./session-manager.ts";

const FINDING_METADATA_START = "<!-- vanora-finding:metadata\n";
const FINDING_METADATA_END = "\n-->";

export interface ScoutFindingEntry {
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

/** One Markdown artifact per scout assignment; all its writes and archived chunks live in entries. */
export interface ScoutFinding {
	id: string;
	filePath: string;
	sourceTaskId: string;
	sourceAgentId: string;
	topic: string;
	createdAt: string;
	updatedAt: string;
	entries: ScoutFindingEntry[];
	sourceOwnerId?: string;
	sourceBranchId?: string;
}

export type ScoutRole = AgentRoleOrOrchestrator;

export function scoutFindingActions(_role: ScoutRole): readonly string[] {
	return ["list", "search", "inspect", "write"];
}

export interface ScoutFindingsIdentity {
	role: ScoutRole;
	ownerId: string;
	/** Active leaf token, not a stable branch ID. */
	branchId: string;
	agentId: string;
	assignmentId: string;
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
	ScoutFindingEntry,
	| "id"
	| "topic"
	| "paths"
	| "evidence"
	| "sourceTaskId"
	| "sourceAgentId"
	| "sourceOwnerId"
	| "sourceBranchId"
	| "createdAt"
> & { topic?: string; paths?: string[]; evidence?: string[] };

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
		const findingText = input.finding.trim();
		const topic = (input.topic?.trim() || findingText.slice(0, 80)).replace(/\s+/g, " ").trim();
		if (!topic || !findingText) throw new Error("A finding body is required");

		const existingFindings = this.list(identity);
		if (input.archiveKey) {
			const previous = existingFindings.find((item) =>
				item.entries.some((entry) => entry.archiveKey === input.archiveKey),
			);
			if (previous) return previous;
		}

		const createdAt = new Date().toISOString();
		const entry: ScoutFindingEntry = {
			...structuredClone(input),
			topic,
			paths: input.paths ?? [],
			finding: findingText,
			evidence: input.evidence ?? [],
			id: randomUUID(),
			sourceOwnerId: identity.ownerId,
			sourceBranchId: identity.branchId,
			sourceTaskId: identity.assignmentId,
			sourceAgentId: identity.agentId,
			createdAt,
		};
		const existing = existingFindings.find((item) => item.sourceTaskId === identity.assignmentId);
		if (existing) {
			const updated: ScoutFinding = {
				...existing,
				updatedAt: createdAt,
				entries: [...existing.entries, entry],
			};
			this.replaceFindingFile(updated);
			return structuredClone(updated);
		}

		const findingsDir = this.ensureFindingsDirectory();
		const slug = findingTitleSlug(topic);
		for (let suffix = 1; suffix <= 10_000; suffix++) {
			const filename = `${slug}${suffix === 1 ? "" : `-${suffix}`}.md`;
			const filePath = `.vanora/findings/${filename}`;
			const finding: ScoutFinding = {
				id: randomUUID(),
				filePath,
				sourceTaskId: identity.assignmentId,
				sourceAgentId: identity.agentId,
				topic,
				createdAt,
				updatedAt: createdAt,
				entries: [entry],
				sourceOwnerId: identity.ownerId,
				sourceBranchId: identity.branchId,
			};
			try {
				this.createFindingFile(findingsDir, filename, finding);
				return structuredClone(finding);
			} catch (error) {
				if ((error as NodeJS.ErrnoException).code === "EEXIST") continue;
				throw new Error(`Could not persist finding ${filePath}`, { cause: error });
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
		return findings.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt) || a.filePath.localeCompare(b.filePath));
	}

	search(identity: ScoutFindingsIdentity, query: string): ScoutFinding[] {
		this.assertIdentity(identity);
		const needle = query.trim().toLowerCase();
		if (!needle) throw new Error("Search query must not be empty");
		return this.list(identity).filter((item) =>
			[
				item.topic,
				...item.entries.flatMap((entry) => [entry.topic, entry.finding, ...entry.paths, ...entry.evidence]),
			].some((text) => text.toLowerCase().includes(needle)),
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
		if (!identity.agentId || !identity.assignmentId) throw new Error("Agent and assignment identities are required");
	}

	private createFindingFile(findingsDir: string, filename: string, finding: ScoutFinding): void {
		const absolutePath = resolve(findingsDir, filename);
		let fd: number | undefined;
		try {
			fd = openSync(absolutePath, "wx", 0o600);
			writeFileSync(fd, renderFindingMarkdown(finding), "utf8");
		} catch (error) {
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
			throw error;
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

	private replaceFindingFile(finding: ScoutFinding): void {
		const match = /^\.vanora\/findings\/([^/]+\.md)$/.exec(finding.filePath);
		if (!match) throw new Error("Finding path must be a file under .vanora/findings");
		const findingsDir = this.findingsDirectory(false);
		if (!findingsDir) throw new Error("Findings directory disappeared before update");
		const filename = match[1]!;
		const absolutePath = resolve(findingsDir, filename);
		if (!absolutePath.startsWith(`${findingsDir}${sep}`)) throw new Error("Finding path escapes findings directory");
		const stat = lstatSync(absolutePath);
		if (!stat.isFile() || stat.isSymbolicLink())
			throw new Error(`Finding path must be a regular file: ${absolutePath}`);
		const temporaryPath = resolve(findingsDir, `.${filename}.${randomUUID()}.tmp`);
		let fd: number | undefined;
		try {
			fd = openSync(temporaryPath, "wx", 0o600);
			writeFileSync(fd, renderFindingMarkdown(finding), "utf8");
			closeSync(fd);
			fd = undefined;
			renameSync(temporaryPath, absolutePath);
		} catch (error) {
			if (fd !== undefined) {
				try {
					closeSync(fd);
				} catch {
					// Preserve the original update error.
				}
			}
			try {
				unlinkSync(temporaryPath);
			} catch {
				// Preserve the original update error.
			}
			throw new Error(`Could not update finding ${finding.filePath}`, { cause: error });
		}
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
	const safeMetadata = JSON.stringify(finding, null, 2).replace(/-->/g, "--\\u003e");
	return [
		FINDING_METADATA_START.trimEnd(),
		safeMetadata,
		FINDING_METADATA_END,
		`# ${finding.topic}`,
		"",
		`- File: ${finding.filePath}`,
		`- Created: ${finding.createdAt}`,
		`- Updated: ${finding.updatedAt}`,
		`- Source task: ${finding.sourceTaskId}`,
		`- Source agent: ${finding.sourceAgentId}`,
		...finding.entries.flatMap((entry, index) => [
			"",
			`## Finding ${index + 1}: ${entry.topic}`,
			`- Recorded: ${entry.createdAt}`,
			...(entry.sourceAttempt === undefined ? [] : [`- Attempt: ${entry.sourceAttempt}`]),
			...(entry.sourceStatus ? [`- Source status: ${entry.sourceStatus}`] : []),
			...(entry.chunkIndex === undefined ? [] : [`- Chunk: ${entry.chunkIndex + 1}/${entry.chunkCount ?? "?"}`]),
			...(entry.paths.length ? ["", "### Paths", ...entry.paths.map((path) => `- ${path}`)] : []),
			"",
			"### Observation",
			"",
			entry.finding,
			"",
			"### Evidence",
			...(entry.evidence.length ? entry.evidence.map((item) => `- ${item}`) : ["- None recorded"]),
		]),
		"",
	].join("\n");
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return !!value && typeof value === "object" && !Array.isArray(value);
}

function isStringArray(value: unknown): value is string[] {
	return Array.isArray(value) && value.every((item) => typeof item === "string");
}

function parseFindingEntry(
	value: unknown,
	fallback: { sourceTaskId: string; sourceAgentId: string; sourceOwnerId?: string; sourceBranchId?: string },
): ScoutFindingEntry | undefined {
	if (!isRecord(value)) return undefined;
	const item = value as Partial<ScoutFindingEntry>;
	const sourceTaskId = typeof item.sourceTaskId === "string" ? item.sourceTaskId : fallback.sourceTaskId;
	const sourceAgentId = typeof item.sourceAgentId === "string" ? item.sourceAgentId : fallback.sourceAgentId;
	if (
		typeof item.id !== "string" ||
		!sourceTaskId ||
		!sourceAgentId ||
		typeof item.topic !== "string" ||
		typeof item.finding !== "string" ||
		!isStringArray(item.paths) ||
		!isStringArray(item.evidence) ||
		typeof item.createdAt !== "string" ||
		(item.sourceOwnerId !== undefined && typeof item.sourceOwnerId !== "string") ||
		(item.sourceBranchId !== undefined && typeof item.sourceBranchId !== "string") ||
		(item.sourceAttempt !== undefined && (!Number.isInteger(item.sourceAttempt) || item.sourceAttempt < 1)) ||
		(item.sourceStatus !== undefined && typeof item.sourceStatus !== "string") ||
		(item.reportId !== undefined && typeof item.reportId !== "string") ||
		(item.chunkIndex !== undefined && (!Number.isInteger(item.chunkIndex) || item.chunkIndex < 0)) ||
		(item.chunkCount !== undefined && (!Number.isInteger(item.chunkCount) || item.chunkCount < 1)) ||
		(item.archiveKey !== undefined && typeof item.archiveKey !== "string") ||
		(item.supersedes !== undefined && !isStringArray(item.supersedes)) ||
		(item.conflicts !== undefined && !isStringArray(item.conflicts))
	) {
		return undefined;
	}
	return {
		id: item.id,
		sourceTaskId,
		sourceAgentId,
		topic: item.topic,
		paths: item.paths,
		finding: item.finding,
		evidence: item.evidence,
		createdAt: item.createdAt,
		...(typeof item.sourceOwnerId === "string"
			? { sourceOwnerId: item.sourceOwnerId }
			: fallback.sourceOwnerId
				? { sourceOwnerId: fallback.sourceOwnerId }
				: {}),
		...(typeof item.sourceBranchId === "string"
			? { sourceBranchId: item.sourceBranchId }
			: fallback.sourceBranchId
				? { sourceBranchId: fallback.sourceBranchId }
				: {}),
		...(item.sourceAttempt === undefined ? {} : { sourceAttempt: item.sourceAttempt }),
		...(item.sourceStatus === undefined ? {} : { sourceStatus: item.sourceStatus }),
		...(item.reportId === undefined ? {} : { reportId: item.reportId }),
		...(item.chunkIndex === undefined ? {} : { chunkIndex: item.chunkIndex }),
		...(item.chunkCount === undefined ? {} : { chunkCount: item.chunkCount }),
		...(item.archiveKey === undefined ? {} : { archiveKey: item.archiveKey }),
		...(item.supersedes === undefined ? {} : { supersedes: item.supersedes }),
		...(item.conflicts === undefined ? {} : { conflicts: item.conflicts }),
	};
}

function parseFindingMarkdown(markdown: string, filePath: string): ScoutFinding | undefined {
	if (!markdown.startsWith(FINDING_METADATA_START)) return undefined;
	const metadataStart = FINDING_METADATA_START.length;
	const metadataEnd = markdown.indexOf(FINDING_METADATA_END, metadataStart);
	if (metadataEnd < 0) return undefined;
	let value: unknown;
	try {
		value = JSON.parse(markdown.slice(metadataStart, metadataEnd));
	} catch {
		return undefined;
	}
	if (!isRecord(value)) return undefined;
	if (Array.isArray(value.entries)) return parseFindingDocument(value, filePath);
	return parseLegacyFinding(value, markdown, filePath);
}

function parseFindingDocument(value: Record<string, unknown>, filePath: string): ScoutFinding | undefined {
	if (
		typeof value.id !== "string" ||
		typeof value.sourceTaskId !== "string" ||
		typeof value.sourceAgentId !== "string" ||
		typeof value.topic !== "string" ||
		typeof value.createdAt !== "string" ||
		(value.updatedAt !== undefined && typeof value.updatedAt !== "string") ||
		(value.sourceOwnerId !== undefined && typeof value.sourceOwnerId !== "string") ||
		(value.sourceBranchId !== undefined && typeof value.sourceBranchId !== "string")
	) {
		return undefined;
	}
	const fallback = {
		sourceTaskId: value.sourceTaskId,
		sourceAgentId: value.sourceAgentId,
		...(typeof value.sourceOwnerId === "string" ? { sourceOwnerId: value.sourceOwnerId } : {}),
		...(typeof value.sourceBranchId === "string" ? { sourceBranchId: value.sourceBranchId } : {}),
	};
	const entries = (value.entries as unknown[]).map((entry) => parseFindingEntry(entry, fallback));
	if (entries.some((entry) => !entry)) return undefined;
	return {
		id: value.id,
		filePath,
		sourceTaskId: value.sourceTaskId,
		sourceAgentId: value.sourceAgentId,
		topic: value.topic,
		createdAt: value.createdAt,
		updatedAt: typeof value.updatedAt === "string" ? value.updatedAt : value.createdAt,
		entries: entries as ScoutFindingEntry[],
		...(typeof value.sourceOwnerId === "string" ? { sourceOwnerId: value.sourceOwnerId } : {}),
		...(typeof value.sourceBranchId === "string" ? { sourceBranchId: value.sourceBranchId } : {}),
	};
}

function parseLegacyFinding(
	value: Record<string, unknown>,
	markdown: string,
	filePath: string,
): ScoutFinding | undefined {
	if (
		typeof value.id !== "string" ||
		typeof value.sourceTaskId !== "string" ||
		typeof value.sourceAgentId !== "string" ||
		typeof value.topic !== "string" ||
		!isStringArray(value.paths) ||
		!isStringArray(value.evidence) ||
		typeof value.createdAt !== "string"
	) {
		return undefined;
	}
	const body = markdown.slice(markdown.indexOf(FINDING_METADATA_END) + FINDING_METADATA_END.length);
	const findingHeading = body.indexOf("\n## Finding\n");
	if (findingHeading < 0) return undefined;
	const evidenceHeading = body.indexOf("\n## Evidence\n", findingHeading);
	if (evidenceHeading < 0) return undefined;
	const findingText = body.slice(findingHeading + "\n## Finding\n".length, evidenceHeading).trim();
	if (!findingText) return undefined;
	const entry = parseFindingEntry(
		{ ...value, finding: findingText },
		{
			sourceTaskId: value.sourceTaskId,
			sourceAgentId: value.sourceAgentId,
			...(typeof value.sourceOwnerId === "string" ? { sourceOwnerId: value.sourceOwnerId } : {}),
			...(typeof value.sourceBranchId === "string" ? { sourceBranchId: value.sourceBranchId } : {}),
		},
	);
	if (!entry) return undefined;
	return {
		id: value.id,
		filePath,
		sourceTaskId: value.sourceTaskId,
		sourceAgentId: value.sourceAgentId,
		topic: value.topic,
		createdAt: value.createdAt,
		updatedAt: value.createdAt,
		entries: [entry],
		...(typeof value.sourceOwnerId === "string" ? { sourceOwnerId: value.sourceOwnerId } : {}),
		...(typeof value.sourceBranchId === "string" ? { sourceBranchId: value.sourceBranchId } : {}),
	};
}
