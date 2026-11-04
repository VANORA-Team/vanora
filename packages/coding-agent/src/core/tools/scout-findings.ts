import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import type { ScoutFinding, ScoutFindingsIdentity, ScoutFindingsStore } from "../scout-findings.ts";

interface FindingSummary {
	path: string;
	title: string;
	createdAt: string;
	updatedAt: string;
	sourceStatus?: string;
	sourceAttempt?: number;
}

function summarizeFinding(finding: ScoutFinding): FindingSummary {
	const latestEntry = finding.entries[finding.entries.length - 1];
	return {
		path: finding.filePath,
		title: finding.topic,
		createdAt: finding.createdAt,
		updatedAt: finding.updatedAt,
		...(latestEntry?.sourceStatus === undefined ? {} : { sourceStatus: latestEntry.sourceStatus }),
		...(latestEntry?.sourceAttempt === undefined ? {} : { sourceAttempt: latestEntry.sourceAttempt }),
	};
}

export function createFindingsTool(
	store: ScoutFindingsStore,
	identity: ScoutFindingsIdentity | (() => ScoutFindingsIdentity),
) {
	return defineTool({
		name: "findings",
		label: "Scout findings",
		description:
			"Persist one Markdown file per scout assignment under .vanora/findings. Repeated writes and automatically archived report chunks for the same assignment are grouped in that file; different assignments get separate files. Scouts may write; every role may list, search, and inspect. List and search return concise file references; inspect reads the full artifact. Titles produce safe filenames; a same-title collision adds a numeric suffix. Repeated automatic archives with the same archive key are deduplicated.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				action: StringEnum(["write", "list", "search", "inspect"] as const),
				topic: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
				paths: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
				finding: Type.Optional(Type.String({ minLength: 1, maxLength: 16000 })),
				evidence: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
				supersedes: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
				conflicts: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
				query: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
				path: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
				offset: Type.Optional(Type.Integer({ minimum: 0 })),
				limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			const caller = typeof identity === "function" ? identity() : identity;
			let result: unknown;
			switch (params.action) {
				case "write": {
					if (params.query || params.path || params.offset !== undefined || params.limit !== undefined) {
						throw new Error("write accepts only finding fields");
					}
					if (!params.topic || !params.finding || !params.paths || !params.evidence) {
						throw new Error("write requires topic, paths, finding, and evidence");
					}
					result = summarizeFinding(
						store.append(caller, {
							topic: params.topic,
							paths: params.paths,
							finding: params.finding,
							evidence: params.evidence,
							...(params.supersedes ? { supersedes: params.supersedes } : {}),
							...(params.conflicts ? { conflicts: params.conflicts } : {}),
						}),
					);
					break;
				}
				case "list":
				case "search": {
					if (
						params.topic ||
						params.paths ||
						params.finding ||
						params.evidence ||
						params.path ||
						params.supersedes ||
						params.conflicts
					) {
						throw new Error(`${params.action} does not accept write or inspect fields`);
					}
					if (params.action === "search" && !params.query) throw new Error("search requires query");
					if (params.action === "list" && params.query) throw new Error("list does not accept query");
					const findings = params.action === "search" ? store.search(caller, params.query!) : store.list(caller);
					const offset = params.offset ?? 0;
					const limit = params.limit ?? 20;
					const page = findings.slice(offset, offset + limit);
					result = {
						total: findings.length,
						offset,
						limit,
						nextOffset: offset + page.length < findings.length ? offset + page.length : null,
						items: page.map(summarizeFinding),
					};
					break;
				}
				case "inspect":
					if (!params.path) throw new Error("inspect requires path");
					if (
						params.topic ||
						params.paths ||
						params.finding ||
						params.evidence ||
						params.query ||
						params.offset !== undefined ||
						params.limit !== undefined ||
						params.supersedes ||
						params.conflicts
					) {
						throw new Error("inspect accepts only path");
					}
					result = store.inspect(caller, params.path);
					break;
			}
			return { content: [{ type: "text", text: JSON.stringify(result ?? null) }], details: result };
		},
	});
}
