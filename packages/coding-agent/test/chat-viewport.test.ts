import { type Component, Container, CURSOR_MARKER, Text } from "vanora/tui";
import { describe, expect, test } from "vitest";
import { type LayoutBox, renderLayoutFrame } from "../../tui/src/layout.ts";
import { setLocale, t } from "../src/core/i18n/index.ts";
import { createChatViewport, DEFAULT_SIDEBAR_WIDTH } from "../src/modes/interactive/chat-viewport.ts";

function baseViewport(overrides: Partial<Parameters<typeof createChatViewport>[0]> = {}) {
	return createChatViewport({
		document: new Text("message", 0, 0),
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("input", 0, 0),
		footer: new Text("model", 0, 0),
		...overrides,
	});
}

function findBox(box: LayoutBox, component: Component): LayoutBox | undefined {
	if (box.component === component) return box;
	for (const child of box.children) {
		const found = findBox(child, component);
		if (found) return found;
	}
	return undefined;
}

const render = (root: Component, width = 120, height = 24) => renderLayoutFrame(root, width, height, () => {});

describe("chat viewport", () => {
	test("defaults the transcript scrollbar to auto and accepts overrides", () => {
		expect(baseViewport().transcript.scrollbar).toBe("auto");
		expect(baseViewport({ scrollbar: "hidden" }).transcript.scrollbar).toBe("hidden");
	});

	test("does not add a default sidebar title", () => {
		const viewport = baseViewport({ sidebar: new Text("side", 0, 0) });
		expect(render(viewport.root).lines.join("\n")).not.toContain("Sessions");
	});

	test("titles the conversation and input frames from the i18n catalog", () => {
		const english = render(baseViewport().root).lines;
		expect(english[0]).toContain(` ${t("tui.frame.chat")} `);
		expect(english.some((line) => line.includes(` ${t("tui.frame.input")} `))).toBe(true);

		setLocale("zh");
		try {
			const chinese = render(baseViewport().root).lines;
			expect(chinese[0]).toContain(` ${t("tui.frame.chat")} `);
			expect(chinese.some((line) => line.includes(` ${t("tui.frame.input")} `))).toBe(true);
			const text = chinese.join("\n");
			expect(text).not.toContain("Chat");
			expect(text).not.toContain("Input");
		} finally {
			setLocale("en");
		}
	});

	test("gives the right column a wide, readable width", () => {
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ sidebar });
		const layout = render(viewport.root);
		const sidebarBox = findBox(layout.root, sidebar);
		// The frame keeps the configured width; its two border cells are the difference.
		expect(sidebarBox?.parent?.rect.width).toBe(DEFAULT_SIDEBAR_WIDTH - 2);
		expect(sidebarBox?.clip.width).toBe(DEFAULT_SIDEBAR_WIDTH - 2);
		expect(DEFAULT_SIDEBAR_WIDTH).toBeGreaterThan(30);

		const narrowColumn = baseViewport({ sidebar, sidebarWidth: 32 });
		expect(findBox(render(narrowColumn.root).root, sidebar)?.parent?.rect.width).toBe(30);
	});

	test("keeps the caller's sidebar title for the right frame", () => {
		const viewport = baseViewport({
			sidebar: new Text("side", 0, 0),
			sidebarTitle: t("orchestrator.panel.sidebarTitle"),
		});
		expect(render(viewport.root).lines[0]).toContain(t("orchestrator.panel.sidebarTitle"));
	});

	test("keeps warnings off the landing page and shows warnings and errors after submission", () => {
		let empty = true;
		const document = new Text("Warning: No models available.\nError: No API key found for the selected model.", 0, 0);
		const viewport = baseViewport({
			document,
			emptyState: new Text("Logo and input", 0, 0),
			isEmpty: () => empty,
			sidebar: new Text("sessions", 0, 0),
		});
		const home = render(viewport.root).lines.join("\n");
		expect(home).toContain("Logo and input");
		expect(home).not.toContain("Warning:");
		expect(home).not.toContain("Error:");
		expect(home).not.toContain("sessions");

		empty = false;
		const workspace = render(viewport.root);
		expect(workspace.lines.join("\n")).not.toContain("Logo and input");
		expect(workspace.lines.join("\n")).toContain("Warning:");
		expect(workspace.lines.join("\n")).toContain("Error:");
		const messages = findBox(workspace.root, document);
		expect(messages?.clip.x).toBe(1);
		// 120 columns minus the right column and the gap, minus this pane's two border cells.
		expect(messages?.clip.width).toBe(120 - DEFAULT_SIDEBAR_WIDTH - 1 - 2);
	});

	test("places the input below the conversation on the left and keeps the session frame full-height", () => {
		const editor = new Text(`${CURSOR_MARKER}input`, 0, 0);
		const footer = new Text("model", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, footer, sidebar });
		const layout = render(viewport.root);
		const transcriptBox = findBox(layout.root, viewport.transcript);
		const inputBox = findBox(layout.root, editor);
		const footerBox = findBox(layout.root, footer);
		const sidebarBox = findBox(layout.root, sidebar);
		expect(transcriptBox?.rect.x).toBe(1);
		expect(inputBox?.rect.x).toBe(1);
		expect(inputBox?.rect.width).toBe(transcriptBox?.rect.width);
		expect((inputBox?.rect.y ?? 0) > (transcriptBox?.rect.y ?? 0)).toBe(true);
		expect((inputBox?.rect.y ?? 0) >= (transcriptBox?.rect.y ?? 0) + (transcriptBox?.rect.height ?? 0)).toBe(true);
		expect(sidebarBox?.clip.y).toBe(1);
		expect(sidebarBox?.parent?.rect.height).toBe(22);
		expect((inputBox?.rect.x ?? 0) + (inputBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
		expect((footerBox?.rect.x ?? 0) + (footerBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
		const sidebarFrame = sidebarBox?.parent?.parent;
		expect(sidebarFrame?.rect.y).toBe(0);
		expect(sidebarFrame?.rect.height).toBe(24);
		expect(layout.lines[23]).toContain("┘");
		expect(layout.lines.some((line) => line.includes(CURSOR_MARKER))).toBe(true);
	});

	test("lets the input expand only within the left column while the session frame keeps its height", () => {
		const editor = new Text("one\ntwo\nthree\nfour\nfive", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, sidebar });
		const layout = render(viewport.root);
		const inputBox = findBox(layout.root, editor);
		const sidebarBox = findBox(layout.root, sidebar);
		expect(inputBox?.rect.height).toBe(5);
		expect(sidebarBox?.parent?.rect.height).toBe(22);
		expect((inputBox?.rect.x ?? 0) + (inputBox?.rect.width ?? 0)).toBeLessThan(sidebarBox?.rect.x ?? 0);
	});

	test("hides the whole input frame while the read-only view owns the pane", () => {
		let inputVisible = true;
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ sidebar, inputVisible: () => inputVisible });
		const shown = render(viewport.root);
		const inputTitle = ` ${t("tui.frame.input")} `;
		const corners = (lines: readonly string[]) => lines.join("\n").split("┌").length - 1;
		expect(shown.lines.some((line) => line.includes(inputTitle))).toBe(true);
		expect(shown.lines.join("\n")).toContain("input");
		// The conversation and the session panes own the only top borders when the input is shown.
		expect(corners(shown.lines)).toBe(3);

		inputVisible = false;
		const hidden = render(viewport.root);
		const text = hidden.lines.join("\n");
		// No frame title, no border row, and none of the dock content (editor, status, footer).
		expect(text).not.toContain(inputTitle);
		expect(text).not.toContain("input");
		expect(corners(hidden.lines)).toBe(2);
		// The conversation takes the freed rows instead of leaving an empty box behind.
		const conversationShown = findBox(shown.root, viewport.transcript)?.parent;
		const conversationHidden = findBox(hidden.root, viewport.transcript)?.parent;
		expect(conversationShown?.rect.height).toBeLessThan(24);
		expect(conversationHidden?.rect.height).toBe(24);
		expect((conversationHidden?.rect.height ?? 0) > (conversationShown?.rect.height ?? 0)).toBe(true);

		inputVisible = true;
		expect(render(viewport.root).lines.join("\n")).toContain(inputTitle);
	});

	test("gives both left panes the full width when the sidebar is hidden and restores it after resizing", () => {
		let width = 120;
		const editor = new Text("input", 0, 0);
		const sidebar = new Text("sessions", 0, 0);
		const viewport = baseViewport({ editor, sidebar, sidebarVisible: () => width >= 110 });
		expect(findBox(render(viewport.root, width).root, sidebar)).toBeDefined();
		width = 80;
		const narrow = render(viewport.root, width);
		expect(findBox(narrow.root, sidebar)).toBeUndefined();
		expect(findBox(narrow.root, viewport.transcript)?.rect.width).toBe(78);
		expect(findBox(narrow.root, editor)?.rect.width).toBe(78);
		width = 120;
		expect(findBox(render(viewport.root, width).root, sidebar)?.parent?.rect.height).toBe(22);
	});

	test("keeps the conversation border fixed while old messages scroll above the input", () => {
		const document = new Text(Array.from({ length: 40 }, (_, index) => `message-${index}`).join("\n"), 0, 0);
		const viewport = baseViewport({ document, sidebar: new Text("sessions", 0, 0) });
		const first = render(viewport.root);
		expect(first.lines.join("\n")).toContain("message-39");
		expect(first.lines.join("\n")).not.toContain("message-0");
		viewport.transcript.scrollToStart();
		const scrolled = render(viewport.root);
		expect(scrolled.lines.join("\n")).toContain("message-0");
		expect(scrolled.lines.join("\n")).not.toContain("message-39");
		expect(first.lines[0]).toBe(scrolled.lines[0]);
		expect(first.lines[23]).toBe(scrolled.lines[23]);
	});
});
