/** Model-facing access to the background jobs the calling session's commands started. */
import type { AgentTool } from "@vanora/agent";
import { Type } from "typebox";
import type { ExtensionContext, ToolDefinition } from "../extensions/types.ts";
import { type JobSnapshot, killJob, listJobs, readJob } from "../jobs.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

const jobIdSchema = Type.Object({ id: Type.String({ minLength: 1 }) }, { additionalProperties: false });

/**
 * The session a job tool acts for: the one it was created for, else the calling session. Without
 * either, no job is visible, so one session never reads or kills another session's jobs.
 */
function callingSession(sessionId: string | undefined, ctx: ExtensionContext | undefined): string {
	const owner = sessionId ?? ctx?.sessionManager.getSessionId();
	if (!owner) throw new Error("Job tools need the calling session");
	return owner;
}

function jobDefinition(
	name: string,
	label: string,
	description: string,
	sessionId: string | undefined,
): ToolDefinition<any, JobSnapshot> {
	return {
		name,
		label,
		description,
		exposure: "model-only",
		parameters: jobIdSchema,
		async execute(_toolCallId, params: { id: string }, _signal, _onUpdate, ctx) {
			const owner = callingSession(sessionId, ctx);
			const job = name === "job_kill" ? killJob(params.id, owner) : readJob(params.id, owner);
			if (!job) throw new Error(`Unknown job: ${params.id}`);
			return { content: [{ type: "text", text: JSON.stringify(job) }], details: job };
		},
	};
}

/** Read one of the session's jobs; the job keeps running. `sessionId` binds the tool to one session. */
export function createJobOutputTool(sessionId?: string): AgentTool<any, JobSnapshot> {
	return wrapToolDefinition(
		jobDefinition(
			"job_output",
			"Job output",
			"Read one of this session's background jobs: its output and status; the job keeps running.",
			sessionId,
		),
	);
}

/** Kill one of the session's running jobs and return its final state. */
export function createJobKillTool(sessionId?: string): AgentTool<any, JobSnapshot> {
	return wrapToolDefinition(
		jobDefinition(
			"job_kill",
			"Kill job",
			"Stop one of this session's running background jobs and return its final output and status.",
			sessionId,
		),
	);
}

/** List the jobs the session started. */
export function createJobListTool(sessionId?: string): AgentTool<any, { jobs: JobSnapshot[] }> {
	return wrapToolDefinition({
		name: "job_list",
		label: "Jobs",
		description: "List the background jobs this session started, oldest first, with status and exit code.",
		exposure: "model-only",
		parameters: Type.Object({}, { additionalProperties: false }),
		async execute(_toolCallId, _params, _signal, _onUpdate, ctx) {
			const jobs = listJobs(callingSession(sessionId, ctx));
			return { content: [{ type: "text", text: JSON.stringify({ jobs }) }], details: { jobs } };
		},
	});
}
