import {
	CombinedAutocompleteProvider,
	type Component,
	CURSOR_MARKER,
	Editor,
	resetCapabilitiesCache,
	setCapabilities,
	stripTerminalSequences,
	TuiAltScreen,
	visibleWidth,
} from "vanora/tui";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { isImageLine } from "../../tui/src/terminal-image.ts";
import { VirtualTerminal } from "../../tui/test/virtual-terminal.ts";
import { PromptInput } from "../src/modes/interactive/components/prompt-input.ts";
import {
	VANORA_CODE_NAME,
	vanoraCodeWordmarkHeight,
	vanoraCodeWordmarkLines,
	vanoraCodeWordmarkWidth,
} from "../src/modes/interactive/components/vanora-logo.ts";
import { WelcomeScreen } from "../src/modes/interactive/components/welcome-screen.ts";
import { getEditorTheme, initTheme } from "../src/modes/interactive/theme/theme.ts";

function welcome(rows: number, editorRows = 1): WelcomeScreen {
	const editor: Component = {
		invalidate: () => {},
		render: (width) =>
			Array.from({ length: editorRows }, (_, index) => `${index === 0 ? CURSOR_MARKER : ""}${" ".repeat(width)}`),
	};
	return new WelcomeScreen(
		new PromptInput(
			editor,
			() => "",
			() => undefined,
		),
		() => rows,
		"0.0.1",
	);
}

beforeEach(() => {
	setCapabilities({ images: null, trueColor: true, hyperlinks: false });
	initTheme("dark", false);
});

afterEach(() => {
	vi.unstubAllEnvs();
	resetCapabilitiesCache();
});

describe("welcome screen", () => {
	test("centers the entire logo and framed input group, with the version at the terminal bottom right", () => {
		const lines = welcome(40).render(120).map(stripTerminalSequences);
		expect(lines).toHaveLength(40);
		expect(lines[39]).toBe(`${" ".repeat(114)}v0.0.1`);
		const occupied = lines
			.slice(0, -1)
			.map((line, index) => (line.trim() ? index : -1))
			.filter((index) => index >= 0);
		const first = occupied[0]!;
		const last = occupied[occupied.length - 1]!;
		expect(Math.abs(first - (38 - last))).toBeLessThanOrEqual(1);
		const top = lines[lines.findIndex((line) => line.includes("Model:")) - 3]!;
		expect(top.indexOf("┌")).toBe(22);
		expect(top.indexOf("┐")).toBe(97);
		expect(lines.join("\n")).not.toContain("Your AI coding assistant");
	});

	test("keeps the model on the left and the send hint at the input's bottom right", () => {
		const lines = welcome(40).render(120).map(stripTerminalSequences);
		const metadata = lines.find((line) => line.includes("Model:"))!;
		expect(metadata.indexOf("Model:")).toBe(23);
		expect(metadata.indexOf("Enter to send") + "Enter to send".length).toBe(97);
		expect(metadata.endsWith("│")).toBe(true);
		expect(lines.filter((line) => line.includes("Enter to send"))).toHaveLength(1);
	});

	test.each([null, "kitty"] as const)(
		"positions the cursor correctly when the centered input is clicked (%s)",
		async (images) => {
			setCapabilities({ images, trueColor: true, hyperlinks: false });
			const terminal = new VirtualTerminal(120, 40);
			const ui = new TuiAltScreen(terminal);
			const editor = new Editor(ui, getEditorTheme(), { bordered: false });
			editor.setText("hello");
			const input = new PromptInput(
				editor,
				() => editor.getText(),
				() => undefined,
			);
			ui.setLayoutRoot(new WelcomeScreen(input, () => terminal.rows, "0.0.1"));
			ui.setFocus(editor);
			ui.start();
			try {
				await terminal.waitForRender();
				const lines = terminal.getViewport();
				const row = lines.findIndex((line) => line.includes("hello"));
				const column = lines[row]!.indexOf("hello") + 2;
				terminal.sendInput(`\x1b[<0;${column + 1};${row + 1}M`);
				terminal.sendInput(`\x1b[<0;${column + 1};${row + 1}m`);
				terminal.sendInput("X");
				await terminal.waitForRender();
				expect(editor.getText()).toBe("heXllo");
				expect(ui.getFocusedComponent()).toBe(editor);
				expect(terminal.getViewport()[39]).toMatch(/v0\.0\.1$/);
			} finally {
				ui.stop();
			}
		},
	);

	test("previews slash commands directly in the landing-page input without submitting them", async () => {
		const terminal = new VirtualTerminal(120, 40);
		const ui = new TuiAltScreen(terminal);
		const editor = new Editor(ui, getEditorTheme(), { bordered: false });
		editor.setAutocompleteProvider(
			new CombinedAutocompleteProvider(
				[
					{ name: "resume", description: "Resume a session" },
					{ name: "settings", description: "Open settings menu" },
				],
				process.cwd(),
			),
		);
		const onSubmit = vi.fn();
		editor.onSubmit = onSubmit;
		const input = new PromptInput(
			editor,
			() => editor.getText(),
			() => undefined,
		);
		ui.setLayoutRoot(new WelcomeScreen(input, () => terminal.rows, "0.0.1"));
		ui.setFocus(editor);
		ui.start();
		try {
			terminal.sendInput("/");
			await vi.waitFor(() => {
				const screen = terminal.getViewport().join("\n");
				expect(screen).toContain("Resume a session");
				expect(screen).toContain("Open settings menu");
			});
			for (const character of "resume") terminal.sendInput(character);
			await vi.waitFor(() => {
				const lines = terminal.getViewport();
				expect(lines.join("\n")).toContain("Resume a session");
				expect(lines.join("\n")).not.toContain("Open settings menu");
				expect(lines.find((line) => line.includes("/resume"))).toMatch(/^\s+│\/resume/);
				expect(lines[39]).toMatch(/v0\.0\.1$/);
			});
			expect(onSubmit).not.toHaveBeenCalled();
			expect(ui.getFocusedComponent()).toBe(editor);
		} finally {
			ui.stop();
		}
	});

	test.each([120, 80, 40])(
		"wraps the full command description inside the homepage input at width %i",
		async (width) => {
			const terminal = new VirtualTerminal(width, 40);
			const ui = new TuiAltScreen(terminal);
			const editor = new Editor(ui, getEditorTheme(), { bordered: false });
			const description =
				"Select a provider and a model from the available catalog, then confirm your selection without losing any command details.";
			editor.setAutocompleteProvider(
				new CombinedAutocompleteProvider([{ name: "model", description }], process.cwd()),
			);
			const input = new PromptInput(
				editor,
				() => editor.getText(),
				() => undefined,
			);
			ui.setLayoutRoot(new WelcomeScreen(input, () => terminal.rows, "0.0.1"));
			ui.setFocus(editor);
			ui.start();
			try {
				terminal.sendInput("/");
				await vi.waitFor(() => {
					const lines = terminal.getViewport();
					const content = lines
						.filter((line) => line.trimStart().startsWith("│"))
						.map((line) => line.slice(line.indexOf("│") + 1, line.lastIndexOf("│")))
						.join("")
						.replace(/\s+/g, "");
					expect(content).toContain(description.replace(/\s+/g, ""));
					expect(lines.findIndex((line) => line.includes("Select a provider"))).toBeLessThan(
						lines.findIndex((line) => line.includes("details.")),
					);
					expect(lines.join("\n")).not.toContain("…");
					expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
					expect(lines.some((line) => line.includes("Model: Not selected"))).toBe(true);
				});
			} finally {
				ui.stop();
			}
		},
	);

	test.each([
		[120, 7],
		[80, 14],
	])("fits the hand-composed lettering at width %i without losing the input", (width, logoRows) => {
		const lines = welcome(32).render(width).map(stripTerminalSequences);
		expect(lines.filter((line) => /[█▄]/.test(line))).toHaveLength(logoRows);
		expect(lines.join("\n")).toMatch(/[╔╗╚╝║═]/);
		expect(lines.join("\n")).toContain("Model: Not selected");
	});

	test.each(["kitty", "iterm2"] as const)("uses only characters even when %s images are supported", (images) => {
		setCapabilities({ images, trueColor: true, hyperlinks: false });
		const lines = welcome(40).render(120);
		expect(lines.some(isImageLine)).toBe(false);
		expect(lines.join("\n")).toContain("║");
	});

	test("uses text when space is short and retains the cursor, frame, and corner version after resizing", () => {
		for (const [width, height] of [
			[120, 40],
			[80, 24],
			[32, 10],
			[120, 40],
		]) {
			const lines = welcome(height, 2).render(width);
			expect(lines).toHaveLength(height);
			expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
			expect(lines.some((line) => line.includes(CURSOR_MARKER))).toBe(true);
			expect(stripTerminalSequences(lines[height - 1]!)).toMatch(/v0\.0\.1$/);
			if (height === 10) expect(lines.join("\n")).toContain("Vanora Code");
		}
	});
});

describe("wordmark", () => {
	test("composes uppercase VANORA CODE with inline double-line details, not shifted contours", () => {
		const lines = vanoraCodeWordmarkLines({ width: 140, rows: 20, color: false });
		expect(vanoraCodeWordmarkHeight()).toBe(8);
		expect(vanoraCodeWordmarkWidth()).toBe(81);
		expect(lines).toHaveLength(8);
		expect(lines.every((line) => visibleWidth(line) === 81)).toBe(true);
		expect(lines.join("\n")).toMatch(/[╔╗╚╝║═]/);
		expect(lines.join("\n")).not.toMatch(/[┌┐└┘│─]/);
		for (const column of [0, 8, 16, 24, 32, 40, 50, 58, 66, 74]) {
			expect(lines[0]!.slice(column, column + 7)).toContain("█");
		}
		// The fine-line detail sits directly beside the stroke in the same seven-column glyph.
		expect(lines[0]!.slice(0, 7)).toBe("█╗   █╗");
		expect(lines[1]!.slice(0, 7)).toBe("█║   █║");
		expect(lines.map((line) => line.slice(8, 15))).toEqual([
			" ████╗ ",
			"█╔═══█╗",
			"█║   █║",
			"█║   █║",
			"██████║",
			"█╔═══█║",
			"█║   █║",
			"╚╝   ╚╝",
		]);
		expect(lines[7]).not.toMatch(/[█▄]/);
	});

	test("retains mixed-case product text when there is no room for the logo", () => {
		expect(VANORA_CODE_NAME).toBe("Vanora Code");
		expect(vanoraCodeWordmarkLines({ width: 32, rows: 20, color: false })).toEqual(["Vanora Code"]);
	});

	test("uses an unclipped one-line, two-line, or text variant according to the available rectangle", () => {
		for (const [width, rows] of [
			[140, 20],
			[80, 20],
			[47, 17],
			[81, 8],
			[80, 17],
			[47, 16],
			[30, 10],
			[80, 3],
		]) {
			const lines = vanoraCodeWordmarkLines({ width, rows, color: false });
			expect(lines.length).toBeLessThanOrEqual(rows);
			expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
		}
	});

	test("honors NO_COLOR without changing the hand-composed glyphs", () => {
		vi.stubEnv("NO_COLOR", "1");
		const lines = vanoraCodeWordmarkLines({ width: 140, rows: 20 });
		expect(lines.join("\n")).not.toContain("\x1b");
		expect(lines).toEqual(vanoraCodeWordmarkLines({ width: 140, rows: 20, color: false }));
	});

	test("adjusts colors for a light background without changing the glyph geometry", () => {
		const dark = vanoraCodeWordmarkLines({ width: 140, rows: 20, color: true });
		initTheme("light", false);
		const light = vanoraCodeWordmarkLines({ width: 140, rows: 20, color: true });
		expect(light.map(stripTerminalSequences)).toEqual(dark.map(stripTerminalSequences));
		expect(light).not.toEqual(dark);
	});
});
