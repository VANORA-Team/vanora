import { type TSchema, Type } from "typebox";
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

export type FindingsAction = "write" | "list" | "search" | "inspect";

const writeParameters = Type.Object(
	{
		action: Type.Literal("write"),
		topic: Type.String({ minLength: 1, maxLength: 500 }),
		paths: Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 }),
		finding: Type.String({ minLength: 1, maxLength: 16000 }),
		evidence: Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 }),
		supersedes: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
		conflicts: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
	},
	{ additionalProperties: false },
);
const listParameters = Type.Object(
	{
		action: Type.Literal("list"),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
	},
	{ additionalProperties: false },
);
const searchParameters = Type.Object(
	{
		action: Type.Literal("search"),
		query: Type.String({ minLength: 1, maxLength: 1000 }),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
	},
	{ additionalProperties: false },
);
const inspectParameters = Type.Object(
	{ action: Type.Literal("inspect"), path: Type.String({ minLength: 1, maxLength: 500 }) },
	{ additionalProperties: false },
);
const allParameters = Type.Union([writeParameters, listParameters, searchParameters, inspectParameters]);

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

function rejectUnexpectedFields(action: string, params: object, allowedFields: readonly string[]): void {
	const unexpected = Object.keys(params).filter(
		(field) =>
			field !== "action" &&
			!allowedFields.includes(field) &&
			(params as Record<string, unknown>)[field] !== undefined,
	);
	if (unexpected.length > 0) throw new Error(`${action} does not accept field(s): ${unexpected.join(", ")}`);
}

export function createFindingsTool(
	store: ScoutFindingsStore,
	identity: ScoutFindingsIdentity | (() => ScoutFindingsIdentity),
	actions: readonly FindingsAction[] = ["write", "list", "search", "inspect"],
) {
	const actionSchemas: TSchema[] = [];
	if (actions.includes("write")) actionSchemas.push(writeParameters);
	if (actions.includes("list")) actionSchemas.push(listParameters);
	if (actions.includes("search")) actionSchemas.push(searchParameters);
	if (actions.includes("inspect")) actionSchemas.push(inspectParameters);
	if (actionSchemas.length === 0) throw new Error("Findings tools require at least one allowed action");
	const parameters = Type.Union(actionSchemas) as typeof allParameters;
	return defineTool<typeof parameters, unknown>({
		name: "findings",
		label: "Scout findings",
		description: actions.includes("write")
			? "Scout findings are stored as one Markdown file per assignment under .vanora/findings. Use write with topic, paths, finding, and evidence; supersedes and conflicts are optional. Repeated writes and automatically archived report chunks for the same assignment are grouped in that file. Use list for concise file references, search with query, or inspect with path to read the full artifact. Titles produce safe filenames; a same-title collision adds a numeric suffix. Repeated automatic archives with the same archive key are deduplicated."
			: "Read scout findings stored under .vanora/findings. Use list for concise file references, search with query, or inspect with path to read the full artifact. Only scout assignments can write findings.",
		exposure: "model-only",
		parameters,
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			if (!actions.includes(params.action)) {
				throw new Error(`Action ${params.action} is not available; allowed actions: ${actions.join(", ")}.`);
			}
			const caller = typeof identity === "function" ? identity() : identity;
			let result: unknown;
			switch (params.action) {
				case "write": {
					rejectUnexpectedFields(params.action, params, [
						"topic",
						"paths",
						"finding",
						"evidence",
						"supersedes",
						"conflicts",
					]);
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
					rejectUnexpectedFields(
						params.action,
						params,
						params.action === "list" ? ["offset", "limit"] : ["query", "offset", "limit"],
					);
					if (params.action === "search" && !params.query) throw new Error("search requires query");
					const findings = params.action === "search" ? store.search(caller, params.query) : store.list(caller);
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
					rejectUnexpectedFields(params.action, params, ["path"]);
					if (!params.path) throw new Error("inspect requires path");
					result = store.inspect(caller, params.path);
					break;
			}
			return { content: [{ type: "text", text: JSON.stringify(result ?? null) }], details: result };
		},
	});
}
