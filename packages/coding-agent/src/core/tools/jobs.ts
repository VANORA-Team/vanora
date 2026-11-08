/** Model-facing access to the background jobs a shell command started. */
import type { AgentTool } from "@vanora/agent";
import { Type } from "typebox";
import type { ToolDefinition } from "../extensions/types.ts";
import { type JobSnapshot, killJob, listJobs, readJob } from "../jobs.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

const jobIdSchema = Type.Object({ id: Type.String({ minLength: 1 }) }, { additionalProperties: false });

function jobDefinition(name: string, label: string, description: string): ToolDefinition<any, JobSnapshot> {
	return {
		name,
		label,
		description,
		exposure: "model-only",
		parameters: jobIdSchema,
		async execute(_toolCallId, params: { id: string }) {
			const job = name === "job_kill" ? killJob(params.id) : readJob(params.id);
			if (!job) throw new Error(`Unknown job: ${params.id}`);
			return { content: [{ type: "text", text: JSON.stringify(job) }], details: job };
		},
	};
}

/** Read one job's output and status; the job keeps running. */
export function createJobOutputTool(): AgentTool<any, JobSnapshot> {
	return wrapToolDefinition(
		jobDefinition("job_output", "Job output", "Read one background job's output and status; the job keeps running."),
	);
}

/** Kill one running job and return its final state. */
export function createJobKillTool(): AgentTool<any, JobSnapshot> {
	return wrapToolDefinition(
		jobDefinition("job_kill", "Kill job", "Stop one running background job and return its final output and status."),
	);
}

/** List the jobs this process started. */
export function createJobListTool(): AgentTool<any, { jobs: JobSnapshot[] }> {
	return wrapToolDefinition({
		name: "job_list",
		label: "Jobs",
		description: "List the background jobs this process started, oldest first, with status and exit code.",
		exposure: "model-only",
		parameters: Type.Object({}, { additionalProperties: false }),
		async execute() {
			const jobs = listJobs();
			return { content: [{ type: "text", text: JSON.stringify({ jobs }) }], details: { jobs } };
		},
	});
}
