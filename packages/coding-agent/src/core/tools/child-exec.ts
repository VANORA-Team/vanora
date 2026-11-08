/** The model-facing read-only command tool: argv only, no shell, worktree changes reverted. */
import { Type } from "typebox";
import { runChildExec } from "../child-exec.ts";
import { defineTool } from "../extensions/types.ts";

export function createChildExecTool(cwd: string) {
	return defineTool({
		name: "child_exec",
		label: "Child exec",
		description:
			"Run one command for a read-only subtask. Commands are passed as an argv array and run without a shell, so pipes and redirection do not work. Anything the command writes to the worktree is reverted and reported. Repository-changing git subcommands are refused; `git log`, `git show`, `git diff` and `git fetch` are allowed.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				argv: Type.Array(Type.String({ minLength: 1, maxLength: 4096 }), { minItems: 1, maxItems: 200 }),
				timeoutMs: Type.Optional(Type.Integer({ minimum: 1, maximum: 300_000 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params) {
			const result = runChildExec({
				argv: params.argv,
				cwd,
				...(params.timeoutMs ? { timeoutMs: params.timeoutMs } : {}),
			});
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
