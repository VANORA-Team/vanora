/** `vanora status`: read the report a running process persisted and mirror its exit code. */
import { getAgentDir } from "../config.ts";
import { formatStatus, readStatusFile } from "../core/status.ts";

export function runStatusCommand(args: readonly string[]): never {
	const report = readStatusFile(getAgentDir());
	if (!report) {
		process.stderr.write("No status report; the agent is not running or has not written one yet.\n");
		process.exit(3);
	}
	process.stdout.write(formatStatus(report, args.includes("--json") ? "json" : "text"));
	process.exit(report.exitCode);
}
