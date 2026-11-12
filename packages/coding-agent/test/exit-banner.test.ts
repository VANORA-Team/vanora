import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import chalk from "chalk";
import { resetCapabilitiesCache, setCapabilities, stripTerminalSequences, visibleWidth } from "vanora/tui";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SessionManager } from "../src/core/session-manager.ts";
import { formatExitBanner } from "../src/modes/interactive/components/exit-banner.ts";
import { vanoraCodeWordmarkLines } from "../src/modes/interactive/components/vanora-logo.ts";
import { formatResumeCommand } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

const SESSION_ID = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9d3";
const RESUME_COMMAND = `vanora --session ${SESSION_ID}`;

const tempDirs: string[] = [];
const originalStdoutIsTTY = Object.getOwnPropertyDescriptor(process.stdout, "isTTY");
const originalChalkLevel = chalk.level;

beforeEach(() => {
	setCapabilities({ images: null, trueColor: true, hyperlinks: false });
	initTheme("dark", false);
});

afterEach(() => {
	vi.unstubAllEnvs();
	resetCapabilitiesCache();
	chalk.level = originalChalkLevel;
	if (originalStdoutIsTTY) {
		Object.defineProperty(process.stdout, "isTTY", originalStdoutIsTTY);
	} else {
		Reflect.deleteProperty(process.stdout, "isTTY");
	}

	for (const dir of tempDirs.splice(0)) {
		rmSync(dir, { recursive: true, force: true });
	}
});

function setStdoutIsTTY(value: boolean): void {
	Object.defineProperty(process.stdout, "isTTY", { configurable: true, value });
}

function createTempFile(): string {
	const dir = mkdtempSync(join(tmpdir(), "vanora-exit-banner-"));
	tempDirs.push(dir);
	const file = join(dir, "session.jsonl");
	writeFileSync(file, "\n");
	return file;
}

function createSessionManager(options: {
	persisted?: boolean;
	sessionFile?: string;
	sessionId?: string;
	sessionDir?: string;
	usesDefaultSessionDir?: boolean;
}): SessionManager {
	return {
		isPersisted: () => options.persisted ?? true,
		getSessionFile: () => options.sessionFile,
		getSessionId: () => options.sessionId ?? SESSION_ID,
		getSessionDir: () => options.sessionDir ?? "/tmp/vanora-sessions",
		usesDefaultSessionDir: () => options.usesDefaultSessionDir ?? true,
	} as unknown as SessionManager;
}

function formatBanner(options: { columns: number; title?: string; resumeCommand?: string; color?: boolean }): string {
	return formatExitBanner({
		columns: options.columns,
		sessionId: SESSION_ID,
		title: options.title,
		resumeCommand: options.resumeCommand ?? RESUME_COMMAND,
		color: options.color ?? false,
	});
}

const fullWidthLogo = (): string[] =>
	vanoraCodeWordmarkLines({ width: 116, rows: Number.POSITIVE_INFINITY, color: false }).map((line) => line.trimEnd());

describe("formatExitBanner", () => {
	it("prints the full logo and the session details at 120 columns", () => {
		const lines = formatBanner({ columns: 120 }).split("\n");

		expect(lines).toHaveLength(13);
		expect(lines[0]).toBe("");
		expect(lines.slice(1, 9)).toEqual(fullWidthLogo());
		expect(lines[9]).toBe("");
		expect(lines[10]).toBe(`Session  ${SESSION_ID}`);
		expect(lines[11]).toBe(`Continue  ${RESUME_COMMAND}`);
		expect(lines[12]).toBe("");
	});

	it("prints no trailing spaces and keeps the logo glyph metrics", () => {
		const lines = formatBanner({ columns: 120 }).split("\n");

		for (const line of lines) expect(line).toBe(line.trimEnd());
		expect(lines.slice(1, 9).map((line) => visibleWidth(line))).toEqual([81, 81, 76, 80, 80, 76, 81, 81]);
		expect(lines.slice(1, 9)).toEqual(fullWidthLogo());
	});

	it("falls back to a single text line at 40 columns", () => {
		const lines = formatBanner({ columns: 40 }).split("\n");

		expect(lines).toHaveLength(6);
		expect(lines[1]).toBe("Vanora Code");
		expect(lines[2]).toBe("");
		expect(lines[3]).toBe(`Session  ${SESSION_ID}`);
		expect(lines[4]).toBe(`Continue  ${RESUME_COMMAND}`);
	});

	it("uses the two-line logo at 60 columns", () => {
		const lines = formatBanner({ columns: 60 }).split("\n");

		expect(lines).toHaveLength(22);
		const logo = lines.slice(1, 18);
		expect(logo).toHaveLength(17);
		expect(logo).toEqual(
			vanoraCodeWordmarkLines({ width: 56, rows: Number.POSITIVE_INFINITY, color: false }).map((line) =>
				line.trimEnd(),
			),
		);
		expect(lines[9]).toBe("");
		expect(lines[18]).toBe("");
		expect(lines[19]).toBe(`Session  ${SESSION_ID}`);
		expect(lines[20]).toBe(`Continue  ${RESUME_COMMAND}`);
	});

	it("appends the session title to the Session line only", () => {
		const lines = formatBanner({ columns: 120, title: "fix exit banner" }).split("\n");

		expect(lines[10]).toBe(`Session  ${SESSION_ID}  fix exit banner`);
		expect(lines[11]).toBe(`Continue  ${RESUME_COMMAND}`);
	});

	it("does not leave a trailing gap when there is no title", () => {
		const lines = formatBanner({ columns: 120 }).split("\n");

		expect(lines[10]).toBe(`Session  ${SESSION_ID}`);
		expect(lines[10]?.endsWith(" ")).toBe(false);
	});

	it("dims the labels and colors the logo when color is enabled", () => {
		chalk.level = 1;
		const colorBanner = formatBanner({ columns: 120, color: true });
		const expected = [
			"",
			...vanoraCodeWordmarkLines({ width: 116, rows: Number.POSITIVE_INFINITY, color: true }).map((line) =>
				line.trimEnd(),
			),
			"",
			`${chalk.dim("Session")}  ${SESSION_ID}`,
			`${chalk.dim("Continue")}  ${RESUME_COMMAND}`,
			"",
		].join("\n");

		expect(colorBanner).toBe(expected);
		expect(stripTerminalSequences(colorBanner)).toBe(formatBanner({ columns: 120 }));
	});

	it("switches the logo at the columns - 4 boundary", () => {
		const wideLines = formatBanner({ columns: 85 }).split("\n");
		const wideLogo = vanoraCodeWordmarkLines({
			width: 81,
			rows: Number.POSITIVE_INFINITY,
			color: false,
		}).map((line) => line.trimEnd());

		expect(wideLines).toHaveLength(13);
		expect(wideLines[1]).toBe(wideLogo[0]);

		const narrowLines = formatBanner({ columns: 84 }).split("\n");
		const narrowLogo = vanoraCodeWordmarkLines({
			width: 80,
			rows: Number.POSITIVE_INFINITY,
			color: false,
		}).map((line) => line.trimEnd());

		expect(narrowLines).toHaveLength(22);
		expect(narrowLines[1]).toBe(narrowLogo[0]);
	});

	it("uses formatResumeCommand for the Continue line with a default session dir", () => {
		setStdoutIsTTY(true);
		const sessionFile = createTempFile();
		const sessionManager = createSessionManager({ sessionFile });
		const resumeCommand = formatResumeCommand(sessionManager);

		expect(resumeCommand).toBe(RESUME_COMMAND);
		const lines = formatBanner({ columns: 120, resumeCommand: resumeCommand! }).split("\n");
		expect(lines[11]?.endsWith(`--session ${SESSION_ID}`)).toBe(true);
		expect(lines[11]).toBe(`Continue  ${RESUME_COMMAND}`);
	});

	it("quotes a non-default session dir containing spaces in the Continue line", () => {
		setStdoutIsTTY(true);
		const sessionFile = createTempFile();
		const sessionManager = createSessionManager({
			sessionFile,
			sessionDir: "/tmp/custom vanora sessions",
			usesDefaultSessionDir: false,
		});
		const resumeCommand = formatResumeCommand(sessionManager);

		expect(resumeCommand).toMatch(/--session-dir '[^']* [^']*' --session 0197f6e4-/);
		const lines = formatBanner({ columns: 120, resumeCommand: resumeCommand! }).split("\n");
		expect(lines[11]).toMatch(/--session-dir '[^']* [^']*' --session 0197f6e4-/);
	});
});
