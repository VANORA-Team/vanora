/** Background shell jobs owned by this process, addressed by id across tool calls. */
import { randomUUID } from "node:crypto";
import { processHealth } from "./health.ts";

/** A running job is killed after this long, keeping what it printed. */
export const JOB_LIMIT_MS = 30 * 60_000;
/** A foreground command that outlives this long hands back a job id and keeps running. */
export const FOREGROUND_LIMIT_MS = 5_000;
const OUTPUT_LIMIT_CHARS = 64 * 1024;
/** The custom message a finished background job's result arrives as in its session. */
export const JOB_RESULT = "vanora.job.result";
const JOB_LIST_LIMIT = 50;

export interface JobSnapshot {
	id: string;
	command: string;
	cwd: string;
	sessionId?: string;
	status: "running" | "exited" | "killed" | "timed_out";
	exitCode: number | null;
	startedAt: string;
	finishedAt?: string;
	output: string;
	outputTruncated: boolean;
	/** When a tool read this job's output; undefined while nobody has read it. */
	readAt?: string;
}

export interface JobCompletion {
	sessionId: string;
	job: JobSnapshot;
}

interface Job extends JobSnapshot {
	kill: () => void;
	timer?: NodeJS.Timeout;
	delivered: boolean;
}

const jobs = new Map<string, Job>();
const jobsHealth = processHealth.claim("jobs");
const sessionDeliveries = new Map<string, (job: JobSnapshot) => void>();
/** Owners that take over delivery for a session, such as the scheduler for its child agents. */
const jobRoutes = new Map<string, (job: JobSnapshot) => void>();

/** Register how a session receives the results of its finished background jobs. */
export function setJobSessionDelivery(sessionId: string, deliver: ((job: JobSnapshot) => void) | undefined): void {
	if (deliver) sessionDeliveries.set(sessionId, deliver);
	else sessionDeliveries.delete(sessionId);
}

/**
 * Route a session's finished background jobs to its owner instead of the session's own delivery.
 * A route outlives the session object, so a reopened session stays routed.
 */
export function routeJobResults(sessionId: string, deliver: ((job: JobSnapshot) => void) | undefined): void {
	if (deliver) jobRoutes.set(sessionId, deliver);
	else jobRoutes.delete(sessionId);
}

/** The text a finished background job is reported with. */
export function jobResultText(job: JobSnapshot): string {
	const status = job.status === "exited" ? `exit ${job.exitCode ?? "unknown"}` : job.status;
	return `Background job ${job.id} finished (${status}): ${job.command}\n\n${job.output.slice(-4000)}`;
}

function snapshot(job: Job): JobSnapshot {
	const { kill: _kill, timer: _timer, delivered: _delivered, ...rest } = job;
	return { ...rest };
}

function trim(): void {
	while (jobs.size > JOB_LIST_LIMIT) {
		const oldest = jobs.values().next().value as Job | undefined;
		if (!oldest || oldest.status === "running") return;
		jobs.delete(oldest.id);
	}
}

export interface JobStart {
	command: string;
	cwd: string;
	sessionId?: string;
	/** Stops the underlying process; called by `job_kill` and on timeout. */
	kill: () => void;
	/** Deliver the result to its session when it finishes in the background. */
	background: boolean;
}

/** Register a job and return the handle its runner reports through. */
export function startJob(start: JobStart): {
	id: string;
	update: (chunk: string) => void;
	finish: (status: JobSnapshot["status"], exitCode: number | null) => void;
} {
	const job: Job = {
		id: randomUUID(),
		command: start.command,
		cwd: start.cwd,
		...(start.sessionId ? { sessionId: start.sessionId } : {}),
		status: "running",
		exitCode: null,
		startedAt: new Date().toISOString(),
		output: "",
		outputTruncated: false,
		kill: start.kill,
		delivered: !start.background,
	};
	job.timer = setTimeout(() => {
		if (job.status !== "running") return;
		finish("timed_out", null);
		start.kill();
	}, JOB_LIMIT_MS);
	job.timer.unref?.();
	jobs.set(job.id, job);
	jobsHealth.set("ready");
	trim();

	const finish = (status: JobSnapshot["status"], exitCode: number | null): void => {
		if (job.status !== "running") return;
		job.status = status;
		job.exitCode = exitCode;
		job.finishedAt = new Date().toISOString();
		clearTimeout(job.timer);
		const deliver = job.sessionId
			? (jobRoutes.get(job.sessionId) ?? sessionDeliveries.get(job.sessionId))
			: undefined;
		if (!job.delivered && deliver) {
			job.delivered = true;
			deliver(snapshot(job));
		}
	};
	return {
		id: job.id,
		update: (chunk) => {
			if (job.output.length >= OUTPUT_LIMIT_CHARS) {
				job.outputTruncated = true;
				return;
			}
			job.output += chunk;
			if (job.output.length > OUTPUT_LIMIT_CHARS) {
				job.output = job.output.slice(0, OUTPUT_LIMIT_CHARS);
				job.outputTruncated = true;
			}
		},
		finish,
	};
}

/** One of this session's jobs by id, recording that a tool read it; another session's job is unknown. */
export function readJob(id: string, sessionId: string): JobSnapshot | undefined {
	const job = jobs.get(id);
	if (!job || job.sessionId !== sessionId) return undefined;
	job.readAt = new Date().toISOString();
	return snapshot(job);
}

/** One job by id without marking it read. */
export function getJob(id: string): JobSnapshot | undefined {
	const job = jobs.get(id);
	return job ? snapshot(job) : undefined;
}

/** The jobs one session started, oldest first. */
export function listJobs(sessionId: string): JobSnapshot[] {
	return [...jobs.values()].filter((job) => job.sessionId === sessionId).map(snapshot);
}

/** Record that a running job's result was delivered another way, so finishing it steers nobody. */
export function markJobDelivered(id: string): void {
	const job = jobs.get(id);
	if (job && job.status === "running") job.delivered = true;
}

/** Kill one of this session's jobs; its final snapshot, or undefined when the session has no such job. */
export function killJob(id: string, sessionId: string): JobSnapshot | undefined {
	const job = jobs.get(id);
	if (!job || job.sessionId !== sessionId) return undefined;
	if (job.status === "running") {
		job.kill();
		job.status = "killed";
		job.finishedAt = new Date().toISOString();
		clearTimeout(job.timer);
	}
	return snapshot(job);
}
