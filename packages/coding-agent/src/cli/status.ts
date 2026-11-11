/** `vanora status`: aggregate the reports running sessions persist, check their writers are alive, and exit with the worst code. */
import { getAgentDir } from "../config.ts";
import { evaluateStatus, formatStatus, isProcessAlive, readStatusFiles } from "../core/status.ts";

export function runStatusCommand(args: readonly string[]): never {
	const now = Date.now();
	const status = evaluateStatus(readStatusFiles(getAgentDir()), { now, isAlive: isProcessAlive });
	process.stdout.write(formatStatus(status, args.includes("--json") ? "json" : "text", now));
	process.exit(status.exitCode);
}
