import { beforeEach, describe, expect, test, vi } from "vitest";
import type { SessionInfo } from "../src/core/session-manager.ts";
import { SessionSidebarComponent } from "../src/modes/interactive/components/session-sidebar.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

function session(partial: Partial<SessionInfo> & { path: string }): SessionInfo {
	const now = new Date();
	return {
		id: partial.path,
		cwd: "/tmp",
		created: now,
		modified: now,
		messageCount: 1,
		firstMessage: "",
		allMessagesText: "",
		...partial,
	};
}

function fakeLoader(sessions: SessionInfo[]) {
	return async () => sessions;
}

describe("session sidebar", () => {
	beforeEach(() => {
		initTheme("dark", false);
	});

	test("lists sessions and highlights the current one", async () => {
		const sidebar = new SessionSidebarComponent(
			fakeLoader([
				session({ path: "/tmp/a.jsonl", name: "会话 A", messageCount: 3 }),
				session({ path: "/tmp/b.jsonl", name: "会话 B", messageCount: 1 }),
			]),
			"/tmp/b.jsonl",
		);
		await sidebar.refresh();

		const lines = sidebar.render(30).join("\n");
		expect(lines).toContain("会话 A");
		expect(lines).toContain("会话 B");
		// The current session uses the accent marker.
		expect(lines).toContain("›");
	});

	test("keeps empty or populated content visible during background refreshes without loading text", async () => {
		const pending: Array<(sessions: SessionInfo[]) => void> = [];
		const sidebar = new SessionSidebarComponent(() => new Promise<SessionInfo[]>((resolve) => pending.push(resolve)));
		const onUpdate = vi.fn();
		sidebar.onUpdate = onUpdate;
		const initial = sidebar.refresh();
		expect(sidebar.render(60).join("\n")).toContain("No sessions");
		expect(sidebar.render(60).join("\n")).not.toContain("Loading");

		pending.shift()!([session({ path: "/tmp/a.jsonl", name: "Existing session" })]);
		await initial;
		expect(onUpdate).toHaveBeenCalled();
		const before = sidebar.render(60);
		const refresh = sidebar.refresh();
		expect(sidebar.render(60)).toEqual(before);
		expect(sidebar.render(60).join("\n")).not.toContain("Loading");

		onUpdate.mockClear();
		pending.shift()!([]);
		await refresh;
		expect(sidebar.render(60).join("\n")).toContain("No sessions");
		expect(onUpdate).toHaveBeenCalled();
	});

	test("navigates with the keyboard and selects a session", async () => {
		const sidebar = new SessionSidebarComponent(
			fakeLoader([session({ path: "/tmp/a.jsonl", name: "A" }), session({ path: "/tmp/b.jsonl", name: "B" })]),
		);
		await sidebar.refresh();
		sidebar.focused = true;

		const selected: string[] = [];
		sidebar.onSelect = (path) => selected.push(path);

		sidebar.handleInput("\x1b[B"); // down
		sidebar.handleInput("\r"); // enter
		expect(selected).toEqual(["/tmp/b.jsonl"]);
	});

	test("new session is triggered by the new-session row and closes on escape", async () => {
		const sidebar = new SessionSidebarComponent(fakeLoader([]));
		await sidebar.refresh();

		let newCalled = false;
		let closeCalled = false;
		sidebar.onNew = () => {
			newCalled = true;
		};
		sidebar.onClose = () => {
			closeCalled = true;
		};

		sidebar.handleMouse({
			type: "click",
			button: "left",
			x: 1,
			y: 0,
			screenX: 1,
			screenY: 0,
			width: 30,
			height: 30,
			shift: false,
			alt: false,
			ctrl: false,
		});
		expect(newCalled).toBe(true);

		sidebar.handleInput("\x1b"); // escape
		expect(closeCalled).toBe(true);
	});
});
