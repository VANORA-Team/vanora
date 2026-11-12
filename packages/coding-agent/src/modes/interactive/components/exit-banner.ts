import chalk from "chalk";
import { vanoraCodeWordmarkLines } from "./vanora-logo.ts";

export interface ExitBannerOptions {
	columns: number;
	sessionId: string;
	title?: string;
	resumeCommand: string;
	color: boolean;
}

const SESSION_LABEL = "Session";
const CONTINUE_LABEL = "Continue";
const LABEL_GAP = "  ";

export function formatExitBanner(options: ExitBannerOptions): string {
	// Height is unbounded on purpose: the banner is printed into scrollback after the TUI has
	// stopped, so terminal height must not downgrade the art the way the welcome screen does.
	const logo = vanoraCodeWordmarkLines({
		width: Math.max(1, options.columns - 4),
		rows: Number.POSITIVE_INFINITY,
		color: options.color,
	}).map((line) => line.trimEnd());
	const dim = (text: string): string => (options.color ? chalk.dim(text) : text);
	const sessionLine = options.title
		? `${dim(SESSION_LABEL)}${LABEL_GAP}${options.sessionId}${LABEL_GAP}${options.title}`
		: `${dim(SESSION_LABEL)}${LABEL_GAP}${options.sessionId}`;
	const continueLine = `${dim(CONTINUE_LABEL)}${LABEL_GAP}${options.resumeCommand}`;
	return ["", ...logo, "", sessionLine, continueLine, ""].join("\n");
}
