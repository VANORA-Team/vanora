/** The model-facing read-only command tool: argv only, no shell, worktree changes reverted. */
import { Type } from "typebox";
import { type ChildExecViolation, isChildExecJob, runChildExecJobbed } from "../child-exec.ts";
import { defineTool } from "../extensions/types.ts";

export function createChildExecTool(
	cwd: string,
	options: { onViolation?: (violation: ChildExecViolation) => void } = {},
) {
	return defineTool({
		name: "child_exec",
		label: "Child exec",
		description:
			"Run one command for a read-only subtask. Commands are passed as an argv array and run without a shell, so pipes and redirection do not work. Anything the command writes to the worktree is reverted (changed tracked files restored, new files deleted, already-modified files put back) and recorded as a violation on the subtask. Irreversible git subcommands (push, reset, clean, apply, commit, checkout, switch, merge, rebase, stash, pull, am, cherry-pick, revert) are refused, also behind wrappers such as `env` or `sh -c`; `git log`, `git show`, `git diff`, `git status` and `git fetch` are allowed. A command still running after five seconds keeps running as a background job and reports its job id; read its result later with `job_output`.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				argv: Type.Array(Type.String({ minLength: 1, maxLength: 4096 }), { minItems: 1, maxItems: 200 }),
				timeoutMs: Type.Optional(Type.Integer({ minimum: 1, maximum: 300_000 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, _signal, _onUpdate, ctx) {
			const outcome = await runChildExecJobbed({
				argv: params.argv,
				cwd,
				...(ctx?.sessionManager ? { sessionId: ctx.sessionManager.getSessionId() } : {}),
				...(params.timeoutMs ? { timeoutMs: params.timeoutMs } : {}),
				...(options.onViolation ? { onViolation: options.onViolation } : {}),
			});
			if (isChildExecJob(outcome)) {
				return {
					content: [
						{
							type: "text",
							text: `Job ${outcome.jobId} started and still running: ${outcome.command}\n\nRead its result with job_output; it is delivered here on its own when it finishes.`,
						},
					],
					details: outcome,
				};
			}
			const result = outcome;
			const text = result.refused
				? `refused: ${result.refused}`
				: `${result.output}${result.changed.length ? `\n\n[reverted: ${result.changed.join(", ")}]` : ""}`;
			return {
				content: [{ type: "text", text }],
				details: result,
				...(result.refused || result.exitCode !== 0 ? { isError: true } : {}),
			};
		},
	});
}
